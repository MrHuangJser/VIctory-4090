use super::*;
use windows::Win32::Graphics::Direct3D::Dxc::*;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{GUID, HRESULT as WinHr, PCWSTR};

/// Serializes tests that share global `STATS` and `HwRtManager`.
static GPU_TEST_LOCK: Mutex<()> = Mutex::new(());

fn hardware_test_host() -> Option<&'static crate::host::Host> {
    hardware_rt_host().inspect_err(|reason| eprintln!("skipping hardware DXR test: {reason}")).ok()
}

#[test]
fn software_classification_keeps_physical_and_virtual_hardware() {
    use windows::Win32::Graphics::Dxgi::{DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE};
    let desc = |vendor, device, flags| DXGI_ADAPTER_DESC1 {
        VendorId: vendor, DeviceId: device, Flags: flags, ..Default::default()
    };
    assert!(software_adapter(&desc(0x1414, 0x8c, 0)));
    assert!(software_adapter(&desc(0, 0, DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)));
    assert!(!software_adapter(&desc(0x1414, 0x8e, 0)));
    assert!(!software_adapter(&desc(0x10de, 0x2684, 0)));
    assert!(!software_adapter(&desc(0x1002, 0, 0)));
}

#[test]
fn software_device_never_initialises_the_hwrt_manager() {
    use windows::Win32::Graphics::Dxgi::DXGI_ADAPTER_FLAG_SOFTWARE;
    let Some(desc) = host().and_then(|h| h.adapter_desc()) else {
        eprintln!("skipping HWRT device classification: no DXGI adapter");
        return;
    };
    if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0
        || (desc.VendorId, desc.DeviceId) == (0x1414, 0x8c)
    {
        eprintln!("checking software DXGI adapter: no HWRT manager or empty TLAS");
        assert!(manager().is_none(), "software device entered the hardware RT path");
    } else {
        eprintln!("skipping software-device assertion on a hardware adapter");
    }
}

fn dxc_compile_and_disasm(source: &str, entry: &str, profile: &str) -> (Vec<u8>, String) {
    type Create = unsafe extern "system" fn(
        *const GUID,
        *const GUID,
        *mut *mut std::ffi::c_void,
    ) -> WinHr;
    unsafe {
        let module = LoadLibraryW(windows::core::w!("dxcompiler.dll"))
            .expect("load dxcompiler.dll");
        let sym = GetProcAddress(module, windows::core::s!("DxcCreateInstance"))
            .expect("DxcCreateInstance");
        let create: Create = std::mem::transmute(sym);
        let mut raw = std::ptr::null_mut();
        create(&CLSID_DxcCompiler, &IDxcCompiler3::IID, &mut raw)
            .ok()
            .expect("create IDxcCompiler3");
        let compiler = IDxcCompiler3::from_raw(raw);

        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let owned = [
            wide("-T"),
            wide(profile),
            wide("-E"),
            wide(entry),
            wide("-O3"),
        ];
        let args: Vec<PCWSTR> = owned.iter().map(|a| PCWSTR(a.as_ptr())).collect();
        let buf = DxcBuffer {
            Ptr: source.as_ptr().cast(),
            Size: source.len(),
            Encoding: DXC_CP_UTF8.0,
        };
        let res: IDxcResult = compiler
            .Compile(&buf, Some(&args), None)
            .expect("DXC Compile");
        let status = res.GetStatus().expect("GetStatus");
        if status.is_err() {
            let err_txt = res
                .GetErrorBuffer()
                .map(|b| {
                    String::from_utf8_lossy(std::slice::from_raw_parts(
                        b.GetBufferPointer().cast::<u8>(),
                        b.GetBufferSize(),
                    ))
                    .into_owned()
                })
                .unwrap_or_default();
            panic!("DXC compile failed ({status:?}): {err_txt}");
        }
        let blob = res.GetResult().expect("GetResult");
        let bytes = std::slice::from_raw_parts(
            blob.GetBufferPointer().cast::<u8>(),
            blob.GetBufferSize(),
        )
        .to_vec();

        let dbuf = DxcBuffer {
            Ptr: bytes.as_ptr().cast(),
            Size: bytes.len(),
            Encoding: 0,
        };
        let dres: IDxcResult = compiler.Disassemble(&dbuf).expect("DXC Disassemble");
        let dblob = dres.GetResult().expect("Disassemble GetResult");
        let disasm = String::from_utf8_lossy(std::slice::from_raw_parts(
            dblob.GetBufferPointer().cast::<u8>(),
            dblob.GetBufferSize(),
        ))
        .into_owned();
        (bytes, disasm)
    }
}

fn make_buffer(
    device: &ID3D12Device,
    heap_type: D3D12_HEAP_TYPE,
    bytes: u64,
    flags: D3D12_RESOURCE_FLAGS,
    state: D3D12_RESOURCE_STATES,
) -> ID3D12Resource {
    let mut res: Option<ID3D12Resource> = None;
    unsafe {
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: heap_type,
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
    res.expect("buffer")
}

#[test]
fn dxr11_hardware_probe_and_dump() {
    let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(host) = hardware_test_host() else { return };

    const HLSL: &str = r#"
#define RS "RootFlags(CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED), SRV(t0, space=1), UAV(u0, space=1), RootConstants(num32BitConstants=4, b0, space=0)"
cbuffer Params : register(b0, space0) { uint ray_flags; uint mask; uint commit_nonopaque; uint abort_after_first; };
RaytracingAccelerationStructure g_tlas : register(t0, space1);
RWByteAddressBuffer g_out : register(u0, space1);

[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
RayDesc ray;
ray.Origin = float3(0.25, 0.25, -2.0);
ray.TMin = 0.001;
ray.Direction = float3(0.0, 0.0, 1.0);
ray.TMax = 100.0;
RayQuery<RAY_FLAG_NONE> q;
q.TraceRayInline(g_tlas, ray_flags, mask, ray);
while (q.Proceed()) {
    if (q.CandidateType() == CANDIDATE_NON_OPAQUE_TRIANGLE && commit_nonopaque != 0) {
        q.CommitNonOpaqueTriangleHit();
    }
}
g_out.Store4(0, uint4(q.CommittedStatus(), asuint(q.CommittedRayT()), asuint(q.CommittedTriangleBarycentrics().x), asuint(q.CommittedTriangleBarycentrics().y)));
g_out.Store4(16, uint4(q.CommittedTriangleFrontFace() ? 1u : 0u, q.CommittedInstanceID(), q.CommittedInstanceIndex(), q.CommittedInstanceContributionToHitGroupIndex()));
}
"#;
    let (dxil, _) = dxc_compile_and_disasm(HLSL, "main", "cs_6_6");
    let mgr = manager().expect("HwRtManager init");
    assert_ne!(mgr.empty_tlas.gpu_va, 0);

    // End-to-end test through HwRtManager:
    // 1. Build BLAS at fake console VA 0x1000_0000 from title-RAM vertex buffer.
    // 2. Copy (COMPACT) BLAS to fake console VA 0x2000_0000.
    // 3. Build TLAS at fake console VA 0x3000_0000 with 2 instances:
    //    - instance 0 pointing to MISSING console BLAS VA 0xDEAD_BEEF (must be safely masked off!)
    //    - instance 1 pointing to COPIED console BLAS VA 0x2000_0000 (InstanceID=0x777, Contrib=0x33)
    // 4. Trace ray via RayQuery against `tlas_gpu_va(0x3000_0000)` and assert exact hit!
    let verts: Box<[f32; 9]> = Box::new([0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
    let vb_va = verts.as_ptr() as u64;
    let insts: Box<[D3D12_RAYTRACING_INSTANCE_DESC; 2]> = Box::new([
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0x999 | (0xFF << 24),
            _bitfield2: 0x11,
            AccelerationStructure: 0xDEAD_BEEF_0000,
        },
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0x777 | (0xFF << 24),
            _bitfield2: 0x33,
            AccelerationStructure: 0x2000_0000,
        },
    ]);
    let inst_va = insts.as_ptr() as u64;
    let postbuild_box: Box<[u64; 2]> = Box::new([0, 0]);
    let pb_va = postbuild_box.as_ptr() as u64;

    let list = host.new_list().expect("new_list");
    let mut draw_state = crate::draw::State::default();

    // 1. Build BLAS + request CURRENT_SIZE postbuild info
    mgr.execute_build(
        &list,
        &mut draw_state,
        &OwnedBuild {
            dest_va: 0x1000_0000,
            source_va: 0,
            is_tlas: false,
            is_rehydrate: false,
            flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
            num_descs: 1,
            instance_descs_va: 0,
            geometries: vec![OwnedGeometry::Triangles {
                flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
                transform3x4: 0,
                index_format: 0,
                vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
                index_count: 0,
                vertex_count: 3,
                index_buffer: 0,
                vertex_buffer: vb_va,
                vertex_stride: 12,
            }],
            postbuild: vec![(pb_va, 3)],
        },
    );
    // 2. Compact/copy BLAS 0x1000_0000 -> 0x2000_0000
    mgr.execute_copy(&list, 0x2000_0000, 0x1000_0000, 1);
    // 3. Build TLAS at 0x3000_0000 (runs GPU remap_instances shader + DXR TLAS build!)
    mgr.execute_build(
        &list,
        &mut draw_state,
        &OwnedBuild {
            dest_va: 0x3000_0000,
            source_va: 0,
            is_tlas: true,
            is_rehydrate: false,
            flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
            num_descs: 2,
            instance_descs_va: inst_va,
            geometries: Vec::new(),
            postbuild: Vec::new(),
        },
    );

    let host_tlas_va = tlas_gpu_va(&list, 0x3000_0000);
    assert_ne!(host_tlas_va, mgr.empty_tlas.gpu_va);

    let out_uav = make_buffer(
        &host.device,
        D3D12_HEAP_TYPE_DEFAULT,
        256,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    );
    let readback = make_buffer(
        &host.device,
        D3D12_HEAP_TYPE_READBACK,
        256,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );

    unsafe {
        let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &dxil).unwrap();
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
            .unwrap();
        list.keep(&root);
        list.keep(&pso);
        list.keep(&out_uav);
        list.keep(&readback);
        let params: [u32; 4] = [0, 0xFF, 1, 0];
        list.list.SetComputeRootSignature(&root);
        list.list.SetPipelineState(&pso);
        list.list.SetComputeRootShaderResourceView(0, host_tlas_va);
        list.list.SetComputeRootUnorderedAccessView(1, out_uav.GetGPUVirtualAddress());
        list.list.SetComputeRoot32BitConstants(2, 4, params.as_ptr().cast(), 0);
        list.list.Dispatch(1, 1, 1);
        list.list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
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
        list.list.CopyBufferRegion(&readback, 0, &out_uav, 0, 32);
    }

    unsafe { list.list.Close().expect("Close") };
    host.execute(&[&list]);
    let _ = (&verts, &insts);

    unsafe {
        let mut rb_ptr = std::ptr::null_mut();
        readback.Map(0, None, Some(&mut rb_ptr)).unwrap();
        let out = std::slice::from_raw_parts(rb_ptr.cast::<u32>(), 8).to_vec();
        readback.Unmap(0, None);
        assert_eq!(out[0], 1, "expected COMMITTED_TRIANGLE_HIT");
        assert!((f32::from_bits(out[1]) - 2.0).abs() < 1e-4, "t={}", f32::from_bits(out[1]));
        assert_eq!(out[5], 0x777, "InstanceID from remapped copied BLAS");
        assert_eq!(out[6], 1, "InstanceIndex (slot 1; slot 0 was missing BLAS)");
        assert_eq!(out[7], 0x33, "InstanceContributionToHitGroupIndex");
        assert!(postbuild_box[0] > 0, "CURRENT_SIZE postbuild info must be copied back to title RAM");
    }
}

#[test]
fn dxr11_blas_refit_and_concurrent_batch() {
    let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(host) = hardware_test_host() else { return };

    const HLSL: &str = r#"
#define RS "SRV(t0, space=1), UAV(u0, space=1)"
RaytracingAccelerationStructure g_tlas : register(t0, space1);
RWByteAddressBuffer g_out : register(u0, space1);

[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
RayDesc ray;
ray.Origin = float3(0.25, 0.25, -2.0);
ray.TMin = 0.001;
ray.Direction = float3(0.0, 0.0, 1.0);
ray.TMax = 100.0;
RayQuery<RAY_FLAG_NONE> q;
q.TraceRayInline(g_tlas, 0, 0xFF, ray);
while (q.Proceed()) {}
g_out.Store4(0, uint4(q.CommittedStatus(), asuint(q.CommittedRayT()), q.CommittedInstanceID(), q.CommittedInstanceIndex()));
}
"#;
    let (dxil, _) = dxc_compile_and_disasm(HLSL, "main", "cs_6_6");
    let mgr = manager().expect("HwRtManager init");

    // Two dynamic triangles initially at z = 0.0 (tri A) and z = 5.0 (tri B).
    let mut verts_a: Box<[f32; 9]> = Box::new([0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
    let mut verts_b: Box<[f32; 9]> = Box::new([0.0, 0.0, 5.0, 1.0, 0.0, 5.0, 0.0, 1.0, 5.0]);
    let vb_a = verts_a.as_ptr() as u64;
    let vb_b = verts_b.as_ptr() as u64;
    let insts: Box<[D3D12_RAYTRACING_INSTANCE_DESC; 2]> = Box::new([
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0xAAA | (0xFF << 24),
            _bitfield2: 0,
            AccelerationStructure: 0x4100_0000,
        },
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0xBBB | (0xFF << 24),
            _bitfield2: 0,
            AccelerationStructure: 0x4200_0000,
        },
    ]);
    let inst_va = insts.as_ptr() as u64;

    let build_flags = (D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0
        | D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_BUILD.0)
        as u32;
    let update_flags = build_flags
        | D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0 as u32;

    let make_tri = |vb: u64| OwnedGeometry::Triangles {
        flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
        transform3x4: 0,
        index_format: 0,
        vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
        index_count: 0,
        vertex_count: 3,
        index_buffer: 0,
        vertex_buffer: vb,
        vertex_stride: 12,
    };

    let out_uav = make_buffer(
        &host.device,
        D3D12_HEAP_TYPE_DEFAULT,
        256,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    );
    let readback = make_buffer(
        &host.device,
        D3D12_HEAP_TYPE_READBACK,
        256,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );
    let (root, pso) = unsafe {
        let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &dxil).unwrap();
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
            .unwrap();
        (root, pso)
    };

    let trace_once = |tlas_va: u64| -> [u32; 4] {
        let list = host.new_list().expect("new_list");
        let host_tlas_va = tlas_gpu_va(&list, tlas_va);
        assert_ne!(host_tlas_va, mgr.empty_tlas.gpu_va);
        unsafe {
            list.keep(&root);
            list.keep(&pso);
            list.keep(&out_uav);
            list.keep(&readback);
            list.list.SetComputeRootSignature(&root);
            list.list.SetPipelineState(&pso);
            list.list.SetComputeRootShaderResourceView(0, host_tlas_va);
            list.list.SetComputeRootUnorderedAccessView(1, out_uav.GetGPUVirtualAddress());
            list.list.Dispatch(1, 1, 1);
            list.list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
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
            list.list.CopyBufferRegion(&readback, 0, &out_uav, 0, 16);
            list.list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: std::mem::transmute_copy(&out_uav),
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: D3D12_RESOURCE_STATE_COPY_SOURCE,
                        StateAfter: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    }),
                },
            }]);
            list.list.Close().expect("Close");
        }
        host.execute(&[&list]);
        unsafe {
            let mut rb_ptr = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut rb_ptr)).unwrap();
            let words = std::slice::from_raw_parts(rb_ptr.cast::<u32>(), 4);
            let res = [words[0], words[1], words[2], words[3]];
            readback.Unmap(0, None);
            res
        }
    };

    // Pass 1: Concurrent batched initial build of both BLASes + TLAS.
    let waves_before = STATS[11].load(Ordering::Relaxed);
    {
        let list = host.new_list().expect("new_list");
        let mut draw_state = crate::draw::State::default();
        mgr.execute_blas_batch(
            &list,
            &[
                OwnedBuild {
                    dest_va: 0x4100_0000,
                    source_va: 0,
                    is_tlas: false,
                    is_rehydrate: false,
                    flags: build_flags,
                    num_descs: 1,
                    instance_descs_va: 0,
                    geometries: vec![make_tri(vb_a)],
                    postbuild: Vec::new(),
                },
                OwnedBuild {
                    dest_va: 0x4200_0000,
                    source_va: 0,
                    is_tlas: false,
                    is_rehydrate: false,
                    flags: build_flags,
                    num_descs: 1,
                    instance_descs_va: 0,
                    geometries: vec![make_tri(vb_b)],
                    postbuild: Vec::new(),
                },
            ],
        );
        mgr.execute_build(
            &list,
            &mut draw_state,
            &OwnedBuild {
                dest_va: 0x4300_0000,
                source_va: 0,
                is_tlas: true,
                is_rehydrate: false,
                flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0
                    as u32,
                num_descs: 2,
                instance_descs_va: inst_va,
                geometries: Vec::new(),
                postbuild: Vec::new(),
            },
        );
        unsafe { list.list.Close().expect("Close") };
        host.execute(&[&list]);
    }
    assert_eq!(
        STATS[11].load(Ordering::Relaxed) - waves_before,
        1,
        "2 independent BLAS builds must run in 1 concurrent wave"
    );
    let hit1 = trace_once(0x4300_0000);
    assert_eq!(hit1[0], 1, "initial hit");
    assert!((f32::from_bits(hit1[1]) - 2.0).abs() < 1e-4, "t1={}", f32::from_bits(hit1[1]));
    assert_eq!(hit1[2], 0xAAA);

    // Pass 2: Move tri A behind tri B (z = 10.0) and move tri B to z = 0.5,
    // then perform in-place concurrent DXR 1.1 PERFORM_UPDATE refits!
    for z in [2usize, 5, 8] {
        verts_a[z] = 10.0;
        verts_b[z] = 0.5;
    }
    let ver_before = mgr.as_map_version.load(Ordering::Relaxed);
    let refits_before = STATS[1].load(Ordering::Relaxed);
    let waves_before = STATS[11].load(Ordering::Relaxed);
    {
        let list = host.new_list().expect("new_list");
        let mut draw_state = crate::draw::State::default();
        mgr.execute_blas_batch(
            &list,
            &[
                OwnedBuild {
                    dest_va: 0x4100_0000,
                    source_va: 0x4100_0000,
                    is_tlas: false,
                    is_rehydrate: false,
                    flags: update_flags,
                    num_descs: 1,
                    instance_descs_va: 0,
                    geometries: vec![make_tri(vb_a)],
                    postbuild: Vec::new(),
                },
                OwnedBuild {
                    dest_va: 0x4200_0000,
                    source_va: 0x4200_0000,
                    is_tlas: false,
                    is_rehydrate: false,
                    flags: update_flags,
                    num_descs: 1,
                    instance_descs_va: 0,
                    geometries: vec![make_tri(vb_b)],
                    postbuild: Vec::new(),
                },
            ],
        );
        mgr.execute_build(
            &list,
            &mut draw_state,
            &OwnedBuild {
                dest_va: 0x4300_0000,
                source_va: 0,
                is_tlas: true,
                is_rehydrate: false,
                flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0
                    as u32,
                num_descs: 2,
                instance_descs_va: inst_va,
                geometries: Vec::new(),
                postbuild: Vec::new(),
            },
        );
        unsafe { list.list.Close().expect("Close") };
        host.execute(&[&list]);
    }
    assert_eq!(
        STATS[1].load(Ordering::Relaxed) - refits_before,
        2,
        "both BLASes must execute genuine DXR 1.1 PERFORM_UPDATE refits"
    );
    assert_eq!(
        STATS[11].load(Ordering::Relaxed) - waves_before,
        1,
        "2 independent BLAS refits must run in 1 concurrent wave"
    );
    assert_eq!(
        mgr.as_map_version.load(Ordering::Relaxed),
        ver_before,
        "in-place refits must not bump as_map_version"
    );
    let hit2 = trace_once(0x4300_0000);
    assert_eq!(hit2[0], 1, "post-refit hit");
    assert!(
        (f32::from_bits(hit2[1]) - 2.5).abs() < 1e-4,
        "expected refitted tri B at z=0.5 (t=2.5), got t={}",
        f32::from_bits(hit2[1])
    );
    assert_eq!(hit2[2], 0xBBB, "refitted tri B must now be closest hit");
    let _ = (&verts_a, &verts_b, &insts);
}

#[test]
fn submission_ordered_publish_and_precise_tlas_graveyard_pruning() {
    let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(host) = hardware_test_host() else { return };
    let mgr = manager().expect("HwRtManager init");
    let (va_a, va_b, va_tlas) = (0x5100_0000u64, 0x5200_0000u64, 0x5300_0000u64);

    // 1. Recording-time allocation does not leak an unsubmitted BLAS into `submitted_blas_map`,
    //    and holding an `AsLease` blocks concurrent in-place reuse.
    let lease_a1 = mgr
        .alloc_or_reuse_blas(va_a, 4096, true, 0, 256, Vec::new(), 1, false)
        .expect("alloc blas A1");
    let a1 = lease_a1.0.clone();
    assert!(!a1.submitted.load(Ordering::Acquire));
    assert!(!mgr.submitted_blas_map.read().unwrap_or_else(|e| e.into_inner()).contains_key(&va_a));

    // While `lease_a1` is held, a concurrent worker on the same console VA
    // must allocate a separate buffer rather than racing in place.
    let lease_concurrent = mgr
        .alloc_or_reuse_blas(va_a, 4096, true, 0, 256, Vec::new(), 1, false)
        .expect("alloc concurrent");
    assert_ne!(lease_concurrent.gpu_va, a1.gpu_va);
    drop(lease_concurrent);
    drop(lease_a1);

    // Publish A1 and B1 in submission order.
    let lease_b1 = mgr
        .alloc_or_reuse_blas(va_b, 4096, true, 0, 256, Vec::new(), 1, false)
        .expect("alloc blas B1");
    let b1 = lease_b1.0.clone();
    drop(lease_b1);
    mgr.publish_blas_batch(vec![(va_a, a1.clone()), (va_b, b1.clone())]);
    assert!(a1.submitted.load(Ordering::Acquire));
    assert_eq!(
        mgr.submitted_blas_map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&va_a)
            .map(|e| e.gpu_va),
        Some(a1.gpu_va)
    );

    // 2. A later frame allocates a replacement A2 at recording time (exceeding
    //    the 64 KiB `BLAS_POOL_MIN_ITEM` bucket so it cannot reuse A1 in place):
    //    `submitted_blas_map` must still serve the already-built A1 until A2 submits!
    let lease_a2 = mgr
        .alloc_or_reuse_blas(va_a, 128 << 10, true, 0, 256, Vec::new(), 1, false)
        .expect("alloc blas A2");
    let a2 = lease_a2.0.clone();
    drop(lease_a2);
    assert_ne!(a2.gpu_va, a1.gpu_va);
    assert_eq!(
        mgr.submitted_blas_map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&va_a)
            .map(|e| e.gpu_va),
        Some(a1.gpu_va),
        "unsubmitted replacement must not replace submitted_blas_map prematurely"
    );

    // 3. Build a real TLAS referencing ONLY `va_a` (not `va_b`), execute it on
    //    the GPU, and verify fence-driven `harvest` populates `referenced` with
    //    only `a1.gpu_va` and prunes unrelated `b1` from `graveyard`.
    let verts: Box<[f32; 9]> = Box::new([0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
    let vb_va = verts.as_ptr() as u64;
    let insts: Box<[D3D12_RAYTRACING_INSTANCE_DESC; 1]> = Box::new([
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0x111 | (0xFF << 24),
            _bitfield2: 0,
            AccelerationStructure: va_a,
        },
    ]);
    let inst_va = insts.as_ptr() as u64;
    let make_tri = |dest_va: u64| OwnedBuild {
        dest_va,
        source_va: 0,
        is_tlas: false,
        is_rehydrate: false,
        flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
        num_descs: 1,
        instance_descs_va: 0,
        geometries: vec![OwnedGeometry::Triangles {
            flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
            transform3x4: 0,
            index_format: 0,
            vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
            index_count: 0,
            vertex_count: 3,
            index_buffer: 0,
            vertex_buffer: vb_va,
            vertex_stride: 12,
        }],
        postbuild: Vec::new(),
    };
    {
        let list = host.new_list().expect("new_list");
        let mut draw_state = crate::draw::State::default();
        mgr.execute_blas_batch(&list, &[make_tri(va_a), make_tri(va_b)]);
        mgr.execute_build(
            &list,
            &mut draw_state,
            &OwnedBuild {
                dest_va: va_tlas,
                source_va: 0,
                is_tlas: true,
                is_rehydrate: false,
                flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
                num_descs: 1,
                instance_descs_va: inst_va,
                geometries: Vec::new(),
                postbuild: Vec::new(),
            },
        );
        // SAFETY: closing our newly recorded test list.
        unsafe { list.list.Close().expect("Close") };
        host.execute(&[&list]);
    }
    let real_a = mgr
        .submitted_blas_map
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&va_a)
        .expect("real A submitted")
        .clone();
    let real_b = mgr
        .submitted_blas_map
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&va_b)
        .expect("real B submitted")
        .clone();
    let tlas = mgr
        .tlas_map
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&va_tlas)
        .expect("TLAS created")
        .clone();

    // Provisionally insert both `real_a` and unrelated `real_b` into `tlas` before harvest.
    mgr.hold_for_tlases(vec![real_a.clone(), real_b.clone()]);
    assert!(tlas.hold.lock().unwrap_or_else(|e| e.into_inner()).graveyard.contains_key(&real_a.gpu_va));
    assert!(tlas.hold.lock().unwrap_or_else(|e| e.into_inner()).graveyard.contains_key(&real_b.gpu_va));

    // Fence-driven harvest reads the completed copy immediately (no 400 ms wait!)
    // and prunes unrelated `real_b` while keeping referenced `real_a`.
    let _ = mgr.harvest(now_ms());
    {
        let hold = tlas.hold.lock().unwrap_or_else(|e| e.into_inner());
        let refs = hold.referenced.as_ref().expect("referenced set populated after fence");
        assert!(refs.contains(&real_a.gpu_va), "referenced set must include BLAS A");
        assert!(!refs.contains(&real_b.gpu_va), "referenced set must exclude unrelated BLAS B");
        assert!(hold.graveyard.contains_key(&real_a.gpu_va), "graveyard must keep referenced BLAS A");
        assert!(!hold.graveyard.contains_key(&real_b.gpu_va), "graveyard must prune unrelated BLAS B");
    }

    // Subsequent eviction of another unrelated BLAS must not enter `tlas.hold.graveyard` at all.
    let lease_b2 = mgr
        .alloc_or_reuse_blas(va_b, 8192, false, 0, 0, Vec::new(), 1, true)
        .expect("alloc blas B2");
    let b2 = lease_b2.0.clone();
    drop(lease_b2);
    mgr.hold_for_tlases(vec![b2.clone()]);
    assert!(
        !tlas.hold.lock().unwrap_or_else(|e| e.into_inner()).graveyard.contains_key(&b2.gpu_va),
        "slow TLAS with known referenced set must never retain unrelated BLASes"
    );

    // Clean up test entries from the shared manager.
    mgr.as_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_a);
    mgr.as_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_b);
    mgr.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_a);
    mgr.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_b);
    mgr.tlas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_tlas);
    let _ = (&verts, &insts);
}

#[test]
fn pc_build_flags_tunes_tlas_static_and_dynamic_blas_consistently() {
    const ALLOW_UPDATE: i32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0;
    const PREFER_FAST_TRACE: i32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0;
    const PREFER_FAST_BUILD: i32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_BUILD.0;
    const PERFORM_UPDATE: i32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0;

    // TLAS gets PREFER_FAST_TRACE and clears PREFER_FAST_BUILD.
    let tlas = pc_build_flags_with(0x8, false, true, true).0;
    assert_ne!(tlas & PREFER_FAST_TRACE, 0);
    assert_eq!(tlas & PREFER_FAST_BUILD, 0);

    // Static BLAS gets PREFER_FAST_TRACE.
    let static_blas = pc_build_flags_with(0, false, false, true).0;
    assert_ne!(static_blas & PREFER_FAST_TRACE, 0);
    assert_eq!(static_blas & PREFER_FAST_BUILD, 0);

    // Dynamic updatable BLAS gets PREFER_FAST_BUILD on both initial build
    // and PERFORM_UPDATE refit, preserving exact base_flags parity.
    let dyn_init = pc_build_flags_with(ALLOW_UPDATE as u32 | PREFER_FAST_TRACE as u32, false, false, true).0;
    let dyn_refit = pc_build_flags_with((ALLOW_UPDATE | PERFORM_UPDATE | PREFER_FAST_TRACE) as u32, false, false, true).0;
    assert_ne!(dyn_init & PREFER_FAST_BUILD, 0);
    assert_eq!(dyn_init & PREFER_FAST_TRACE, 0);
    assert_eq!(dyn_refit & !PERFORM_UPDATE, dyn_init);

    // Untuned mode preserves console flags while clearing mutual exclusion.
    let raw = pc_build_flags_with((PREFER_FAST_TRACE | PREFER_FAST_BUILD) as u32, false, false, false).0;
    assert_eq!(raw, PREFER_FAST_TRACE);
}

#[test]
fn dynamic_fast_trace_blas_flags_consistent_across_all_five_sites() {
    const ALLOW_UPDATE: i32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0;
    const PREFER_FAST_TRACE: i32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0;
    const PREFER_FAST_BUILD: i32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_BUILD.0;
    const PERFORM_UPDATE: i32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0;

    // Test both `tune = true` and `tune = false` with `dynamic_fast_trace = true`.
    for tune in [false, true] {
        // 1. Initial dynamic BLAS build (title passes ALLOW_UPDATE | PREFER_FAST_BUILD):
        let init_flags = pc_build_flags_with_opts(
            (ALLOW_UPDATE | PREFER_FAST_BUILD) as u32,
            false,
            false,
            tune,
            true,
        );
        assert_eq!(init_flags.0 & (PREFER_FAST_TRACE | PREFER_FAST_BUILD), PREFER_FAST_TRACE);
        assert_ne!(init_flags.0 & ALLOW_UPDATE, 0);
        let init_base = blas_base_flags(init_flags, false);

        // 2. Subsequent PERFORM_UPDATE refit (with or without explicit ALLOW_UPDATE):
        for title_upd in [
            (ALLOW_UPDATE | PERFORM_UPDATE | PREFER_FAST_BUILD) as u32,
            (PERFORM_UPDATE | PREFER_FAST_BUILD) as u32,
            (ALLOW_UPDATE | PERFORM_UPDATE | PREFER_FAST_TRACE | PREFER_FAST_BUILD) as u32,
        ] {
            let upd_flags = pc_build_flags_with_opts(title_upd, false, false, tune, true);
            assert_eq!(upd_flags.0 & (PREFER_FAST_TRACE | PREFER_FAST_BUILD), PREFER_FAST_TRACE);
            assert_ne!(upd_flags.0 & ALLOW_UPDATE, 0);
            assert_ne!(upd_flags.0 & PERFORM_UPDATE, 0);

            // 3. Fallback rebuild & 4. Cache matching base_flags parity:
            let cur_base = blas_base_flags(upd_flags, true);
            assert_eq!(cur_base, init_base);
            assert!(blas_refit_flags_match(cur_base, init_base));
            let refit_exec = init_base | PERFORM_UPDATE;
            assert_eq!(refit_exec & (PREFER_FAST_TRACE | PREFER_FAST_BUILD), PREFER_FAST_TRACE);
            assert_eq!(refit_exec, upd_flags.0);
        }

        // 5. Title PrebuildInfo query (`GetRaytracingAccelerationStructurePrebuildInfo`):
        let prebuild_init = pc_build_flags_with_opts(
            (ALLOW_UPDATE | PREFER_FAST_BUILD) as u32,
            false,
            false,
            tune,
            true,
        );
        let prebuild_upd = pc_build_flags_with_opts(
            (PERFORM_UPDATE | PREFER_FAST_BUILD) as u32,
            false,
            false,
            tune,
            true,
        );
        assert_eq!(prebuild_init.0, init_base);
        assert_eq!(prebuild_upd.0 & !PERFORM_UPDATE, init_base);
        assert_eq!(prebuild_upd.0 & PREFER_FAST_BUILD, 0);

        // Existing incompatible dynamic BLAS built with PREFER_FAST_BUILD (default mode)
        // MUST fail refit flag matching so `flush_blas_batch` falls back to full rebuild.
        let legacy_fast_build = pc_build_flags_with_opts(
            (ALLOW_UPDATE | PREFER_FAST_BUILD) as u32,
            false,
            false,
            true,
            false,
        );
        let legacy_base = blas_base_flags(legacy_fast_build, false);
        assert_ne!(legacy_base, init_base);
        assert!(
            !blas_refit_flags_match(init_base, legacy_base),
            "incompatible PREFER_FAST_BUILD existing BLAS must trigger fallback rebuild"
        );

        // Static BLAS and TLAS behavior remains strictly governed by `tune`.
        let static_blas = pc_build_flags_with_opts(0, false, false, tune, true).0;
        let tlas = pc_build_flags_with_opts(0x8, false, true, tune, true).0;
        assert_eq!(static_blas & ALLOW_UPDATE, 0);
        if tune {
            assert_eq!(static_blas & (PREFER_FAST_TRACE | PREFER_FAST_BUILD), PREFER_FAST_TRACE);
            assert_eq!(tlas & (PREFER_FAST_TRACE | PREFER_FAST_BUILD), PREFER_FAST_TRACE);
        } else {
            assert_eq!(tlas & PREFER_FAST_BUILD, PREFER_FAST_BUILD);
            assert_eq!(tlas & PREFER_FAST_TRACE, 0);
        }
    }
}

#[test]
fn stale_tlas_sweep_evicts_tlas_from_map_instead_of_leaving_dangling_entry() {
    let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(host) = hardware_test_host() else { return };
    let mgr = manager().expect("HwRtManager init");
    let (va_b, va_tlas) = (0x6100_0000u64, 0x6200_0000u64);

    let verts: Box<[f32; 9]> = Box::new([0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
    let insts: Box<[D3D12_RAYTRACING_INSTANCE_DESC; 1]> = Box::new([
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0x111 | (0xFF << 24),
            _bitfield2: 0,
            AccelerationStructure: va_b,
        },
    ]);
    let blas_build = OwnedBuild {
        dest_va: va_b,
        source_va: 0,
        is_tlas: false,
        is_rehydrate: false,
        flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
        num_descs: 1,
        instance_descs_va: 0,
        geometries: vec![OwnedGeometry::Triangles {
            flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
            transform3x4: 0,
            index_format: 0,
            vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
            index_count: 0,
            vertex_count: 3,
            index_buffer: 0,
            vertex_buffer: verts.as_ptr() as u64,
            vertex_stride: 12,
        }],
        postbuild: Vec::new(),
    };
    {
        let list = host.new_list().expect("new_list");
        let mut draw_state = crate::draw::State::default();
        mgr.execute_blas_batch(&list, &[blas_build]);
        mgr.execute_build(
            &list,
            &mut draw_state,
            &OwnedBuild {
                dest_va: va_tlas,
                source_va: 0,
                is_tlas: true,
                is_rehydrate: false,
                flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
                num_descs: 1,
                instance_descs_va: insts.as_ptr() as u64,
                geometries: Vec::new(),
                postbuild: Vec::new(),
            },
        );
        // SAFETY: closing our newly recorded test list.
        unsafe { list.list.Close().expect("Close") };
        host.execute(&[&list]);
    }
    let b1 = mgr
        .submitted_blas_map
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&va_b)
        .expect("initial BLAS submitted")
        .clone();
    let tlas = mgr
        .tlas_map
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&va_tlas)
        .expect("TLAS created")
        .clone();
    let weak_tlas = Arc::downgrade(&tlas);
    drop(tlas);
    let _ = mgr.harvest(now_ms());

    // Replace `va_b` so `b1` enters the TLAS graveyard.
    let lease_b2 = mgr
        .alloc_or_reuse_blas(va_b, 8192, true, 0, 256, Vec::new(), 1, false)
        .expect("alloc replacement BLAS");
    let b2 = lease_b2.0.clone();
    drop(lease_b2);
    mgr.publish_blas_batch(vec![(va_b, b2)]);

    let prev_last_sweep_ms = {
        let mut lv = mgr.live.lock().unwrap_or_else(|e| e.into_inner());
        let prev = lv.last_sweep_ms;
        lv.last_sweep_ms = 0;
        prev
    };
    let t0 = now_ms();

    // Below STALE_TLAS_MS (60 s), the TLAS remains in `tlas_map` with its graveyard intact.
    mgr.sweep(t0 + 15_000);
    assert!(
        mgr.tlas_map.read().unwrap_or_else(|e| e.into_inner()).contains_key(&va_tlas),
        "TLAS must remain in tlas_map before 60 s STALE_TLAS_MS"
    );
    {
        let t_live = weak_tlas.upgrade().expect("TLAS must remain alive");
        assert!(
            t_live
                .hold
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .graveyard
                .contains_key(&b1.gpu_va),
            "TLAS graveyard must keep referenced BLAS before STALE_TLAS_MS"
        );
    }

    // Past STALE_TLAS_MS, `sweep` must evict the stale TLAS from `tlas_map`
    // rather than emptying its graveyard while leaving a dangling TLAS VA.
    mgr.live.lock().unwrap_or_else(|e| e.into_inner()).last_sweep_ms = 0;
    mgr.sweep(t0 + STALE_TLAS_MS + 1_000);
    mgr.live.lock().unwrap_or_else(|e| e.into_inner()).last_sweep_ms = prev_last_sweep_ms;

    assert!(
        !mgr.tlas_map.read().unwrap_or_else(|e| e.into_inner()).contains_key(&va_tlas),
        "stale TLAS must be evicted from tlas_map instead of remaining dangling"
    );
    {
        let t_retired = weak_tlas
            .upgrade()
            .expect("retired stale TLAS stays alive in retire queue until GPU bury");
        assert!(
            t_retired
                .hold
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .graveyard
                .contains_key(&b1.gpu_va),
            "retired stale TLAS must keep its graveyard attached until buried"
        );
    }

    mgr.as_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_b);
    mgr.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_b);
    mgr.tlas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_tlas);
    let _ = (&verts, &insts);
}

#[test]
fn recording_time_replaced_tlas_retains_referenced_blas_in_graveyard() {
    let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(host) = hardware_test_host() else { return };
    let mgr = manager().expect("HwRtManager init");
    let (va_a, va_b, va_tlas) = (0x7100_0000u64, 0x7200_0000u64, 0x7300_0000u64);

    let verts: Box<[f32; 9]> = Box::new([0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
    let vb_va = verts.as_ptr() as u64;
    let inst_a: Box<[D3D12_RAYTRACING_INSTANCE_DESC; 1]> = Box::new([
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0x111 | (0xFF << 24),
            _bitfield2: 0,
            AccelerationStructure: va_a,
        },
    ]);
    let inst_b: Vec<D3D12_RAYTRACING_INSTANCE_DESC> = vec![
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0x222 | (0xFF << 24),
            _bitfield2: 0,
            AccelerationStructure: va_b,
        };
        32_768
    ];
    let make_tri = |dest_va: u64| OwnedBuild {
        dest_va,
        source_va: 0,
        is_tlas: false,
        is_rehydrate: false,
        flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
        num_descs: 1,
        instance_descs_va: 0,
        geometries: vec![OwnedGeometry::Triangles {
            flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
            transform3x4: 0,
            index_format: 0,
            vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
            index_count: 0,
            vertex_count: 3,
            index_buffer: 0,
            vertex_buffer: vb_va,
            vertex_stride: 12,
        }],
        postbuild: Vec::new(),
    };

    // Frame 1: build `t1` referencing only `va_a` (`a1`) and harvest its `g_seen`.
    {
        let list1 = host.new_list().expect("new_list 1");
        let mut draw_state1 = crate::draw::State::default();
        mgr.execute_blas_batch(&list1, &[make_tri(va_a), make_tri(va_b)]);
        mgr.execute_build(
            &list1,
            &mut draw_state1,
            &OwnedBuild {
                dest_va: va_tlas,
                source_va: 0,
                is_tlas: true,
                is_rehydrate: false,
                flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
                num_descs: 1,
                instance_descs_va: inst_a.as_ptr() as u64,
                geometries: Vec::new(),
                postbuild: Vec::new(),
            },
        );
        // SAFETY: closing our newly recorded test list.
        unsafe { list1.list.Close().expect("Close list1") };
        host.execute(&[&list1]);
    }
    let a1 = mgr
        .submitted_blas_map
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&va_a)
        .expect("BLAS A1 submitted")
        .clone();
    let weak_t1 = {
        let t1 = mgr
            .tlas_map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&va_tlas)
            .expect("TLAS 1 created")
            .clone();
        Arc::downgrade(&t1)
    };
    let _ = mgr.harvest(now_ms());

    // Frame 2 (recording time only): build a larger replacement `t2` at `va_tlas` referencing only `va_b`.
    // `t1` is removed from `tlas_map` immediately while `list2` is still recording.
    let list2 = host.new_list().expect("new_list 2");
    let mut draw_state2 = crate::draw::State::default();
    mgr.execute_build(
        &list2,
        &mut draw_state2,
        &OwnedBuild {
            dest_va: va_tlas,
            source_va: 0,
            is_tlas: true,
            is_rehydrate: false,
            flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
            num_descs: inst_b.len() as u32,
            instance_descs_va: inst_b.as_ptr() as u64,
            geometries: Vec::new(),
            postbuild: Vec::new(),
        },
    );
    {
        let t2 = mgr
            .tlas_map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&va_tlas)
            .expect("TLAS 2 in tlas_map")
            .clone();
        let t1_alive = weak_t1.upgrade().expect("t1 still alive in deferred list2");
        assert!(!Arc::ptr_eq(&t2, &t1_alive), "recording-time build must displace t1 in tlas_map");
    }

    // Displace `a1` before `list2` executes: replaced `t1` must still receive `a1` in its graveyard.
    let lease_a2 = mgr
        .alloc_or_reuse_blas(va_a, 8192, true, 0, 256, Vec::new(), 1, false)
        .expect("alloc BLAS A2");
    let a2 = lease_a2.0.clone();
    drop(lease_a2);
    mgr.publish_blas_batch(vec![(va_a, a2)]);

    {
        let t1_alive = weak_t1.upgrade().expect("t1 held by deferred list2");
        assert!(
            t1_alive
                .hold
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .graveyard
                .contains_key(&a1.gpu_va),
            "recording-time replaced TLAS must retain referenced BLAS in graveyard while still alive"
        );
    }

    // SAFETY: closing our newly recorded test list.
    unsafe { list2.list.Close().expect("Close list2") };
    host.execute(&[&list2]);

    mgr.as_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_a);
    mgr.as_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_b);
    mgr.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_a);
    mgr.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_b);
    mgr.tlas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_tlas);
    mgr.pending_replaced_tlases
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|w| w.strong_count() > 0);
    let _ = (&verts, &inst_a, &inst_b);
}

#[test]
fn dxr11_out_of_order_tlas_and_blas_recording_publishes_in_submission_order() {
    let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(host) = hardware_test_host() else { return };
    let mgr = manager().expect("HwRtManager init");
    let (va_blas, va_tlas) = (0x7400_0000u64, 0x7500_0000u64);

    let verts1: Box<[f32; 9]> = Box::new([0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
    let verts2: Box<[f32; 18]> = Box::new([
        0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0,
        2.0, 0.0, 0.0, 3.0, 0.0, 0.0, 2.0, 1.0, 0.0,
    ]);
    let inst_small: Box<[D3D12_RAYTRACING_INSTANCE_DESC; 1]> = Box::new([
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0x333 | (0xFF << 24),
            _bitfield2: 0,
            AccelerationStructure: va_blas,
        },
    ]);
    let inst_large: Vec<D3D12_RAYTRACING_INSTANCE_DESC> = vec![
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0x444 | (0xFF << 24),
            _bitfield2: 0,
            AccelerationStructure: va_blas,
        };
        32_768
    ];

    // Record `list2` (later in submission order) FIRST in wall-clock time,
    // allocating a larger replacement TLAS and 2-triangle BLAS.
    let list2 = host.new_list().expect("new_list 2");
    let mut draw_state2 = crate::draw::State::default();
    mgr.execute_blas_batch(
        &list2,
        &[OwnedBuild {
            dest_va: va_blas,
            source_va: 0,
            is_tlas: false,
            is_rehydrate: false,
            flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
            num_descs: 1,
            instance_descs_va: 0,
            geometries: vec![OwnedGeometry::Triangles {
                flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
                transform3x4: 0,
                index_format: 0,
                vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
                index_count: 0,
                vertex_count: 6,
                index_buffer: 0,
                vertex_buffer: verts2.as_ptr() as u64,
                vertex_stride: 12,
            }],
            postbuild: Vec::new(),
        }],
    );
    mgr.execute_build(
        &list2,
        &mut draw_state2,
        &OwnedBuild {
            dest_va: va_tlas,
            source_va: 0,
            is_tlas: true,
            is_rehydrate: false,
            flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
            num_descs: inst_large.len() as u32,
            instance_descs_va: inst_large.as_ptr() as u64,
            geometries: Vec::new(),
            postbuild: Vec::new(),
        },
    );
    let blas2 = mgr
        .as_map
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&va_blas)
        .expect("blas2 recorded")
        .clone();
    let tlas2 = mgr
        .tlas_map
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&va_tlas)
        .expect("tlas2 recorded")
        .clone();

    // Now record `list1` (earlier in submission order) AFTER `list2` in wall-clock time,
    // displacing `blas2` in `as_map` and forcing a different TLAS via `shared_copy`.
    tlas2.shared_copy.store(true, Ordering::Release);
    let list1 = host.new_list().expect("new_list 1");
    let mut draw_state1 = crate::draw::State::default();
    mgr.execute_blas_batch(
        &list1,
        &[OwnedBuild {
            dest_va: va_blas,
            source_va: 0,
            is_tlas: false,
            is_rehydrate: false,
            flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
            num_descs: 1,
            instance_descs_va: 0,
            geometries: vec![OwnedGeometry::Triangles {
                flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
                transform3x4: 0,
                index_format: 0,
                vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
                index_count: 0,
                vertex_count: 3,
                index_buffer: 0,
                vertex_buffer: verts1.as_ptr() as u64,
                vertex_stride: 12,
            }],
            postbuild: Vec::new(),
        }],
    );
    mgr.execute_build(
        &list1,
        &mut draw_state1,
        &OwnedBuild {
            dest_va: va_tlas,
            source_va: 0,
            is_tlas: true,
            is_rehydrate: false,
            flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
            num_descs: inst_small.len() as u32,
            instance_descs_va: inst_small.as_ptr() as u64,
            geometries: Vec::new(),
            postbuild: Vec::new(),
        },
    );
    tlas2.shared_copy.store(false, Ordering::Release);

    // Execute in true submission order: `list1` first, then `list2`.
    // SAFETY: closing our newly recorded test lists.
    unsafe {
        list1.list.Close().expect("Close list1");
        list2.list.Close().expect("Close list2");
    }
    host.execute(&[&list1]);
    host.execute(&[&list2]);

    let final_rec_blas = mgr
        .as_map
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&va_blas)
        .expect("final as_map blas")
        .clone();
    let final_sub_blas = mgr
        .submitted_blas_map
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&va_blas)
        .expect("final submitted_blas_map blas")
        .clone();
    let final_tlas = mgr
        .tlas_map
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&va_tlas)
        .expect("final tlas_map tlas")
        .clone();

    assert!(Arc::ptr_eq(&final_rec_blas, &blas2), "as_map must match latest submitted BLAS");
    assert!(Arc::ptr_eq(&final_sub_blas, &blas2), "submitted_blas_map must match latest submitted BLAS");
    assert!(Arc::ptr_eq(&final_tlas, &tlas2), "tlas_map must match latest submitted TLAS");

    mgr.as_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_blas);
    mgr.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_blas);
    mgr.tlas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_tlas);
    mgr.pending_replaced_tlases
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|w| w.strong_count() > 0);
    let _ = (&verts1, &verts2, &inst_small, &inst_large);
}

#[test]
fn dxr11_multi_geometry_blas_preserves_geometry_index_when_earlier_geometry_is_skipped() {
    let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(host) = hardware_test_host() else { return };
    const HLSL: &str = r#"
#define RS "SRV(t0), UAV(u0)"
RaytracingAccelerationStructure g_tlas : register(t0);
RWByteAddressBuffer g_out : register(u0);

[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
RayDesc ray;
ray.Origin = float3(0.25, 0.25, -2.0);
ray.TMin = 0.001;
ray.Direction = float3(0.0, 0.0, 1.0);
ray.TMax = 100.0;
RayQuery<RAY_FLAG_NONE> q;
q.TraceRayInline(g_tlas, 0, 0xFF, ray);
while (q.Proceed()) {}
g_out.Store4(0, uint4(q.CommittedStatus(), q.CommittedGeometryIndex(), q.CommittedPrimitiveIndex(), 0));
}
"#;
    let (dxil, _) = dxc_compile_and_disasm(HLSL, "main", "cs_6_6");
    let mgr = manager().expect("HwRtManager init");
    let (va_blas, va_tlas) = (0x7600_0000u64, 0x7700_0000u64);

    let verts: Box<[f32; 9]> = Box::new([0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
    let insts: Box<[D3D12_RAYTRACING_INSTANCE_DESC; 1]> = Box::new([
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0x555 | (0xFF << 24),
            _bitfield2: 0,
            AccelerationStructure: va_blas,
        },
    ]);

    let out_uav = create_default_buffer(
        &host.device,
        256,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        || "hwrt test uav".into(),
    )
    .expect("out_uav");
    let (readback, rb_ptr) = create_readback(&host.device, 256).expect("readback");
    // SAFETY: valid compiled DXIL compute shader and root signature.
    let (root, pso) = unsafe {
        let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &dxil).unwrap();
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
            .unwrap();
        (root, pso)
    };

    // Geometry 0 is invalid (vertex_buffer=0, vertex_count=0 -> inactive descriptor);
    // Geometry 1 is the real triangle at z=0. CommittedGeometryIndex() MUST stay 1.
    {
        let list = host.new_list().expect("new_list");
        let mut draw_state = crate::draw::State::default();
        mgr.execute_blas_batch(
            &list,
            &[OwnedBuild {
                dest_va: va_blas,
                source_va: 0,
                is_tlas: false,
                is_rehydrate: false,
                flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
                num_descs: 2,
                instance_descs_va: 0,
                geometries: vec![
                    OwnedGeometry::Triangles {
                        flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
                        transform3x4: 0,
                        index_format: 0,
                        vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
                        index_count: 0,
                        vertex_count: 0,
                        index_buffer: 0,
                        vertex_buffer: 0,
                        vertex_stride: 12,
                    },
                    OwnedGeometry::Triangles {
                        flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
                        transform3x4: 0,
                        index_format: 0,
                        vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
                        index_count: 0,
                        vertex_count: 3,
                        index_buffer: 0,
                        vertex_buffer: verts.as_ptr() as u64,
                        vertex_stride: 12,
                    },
                ],
                postbuild: Vec::new(),
            }],
        );
        mgr.execute_build(
            &list,
            &mut draw_state,
            &OwnedBuild {
                dest_va: va_tlas,
                source_va: 0,
                is_tlas: true,
                is_rehydrate: false,
                flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
                num_descs: 1,
                instance_descs_va: insts.as_ptr() as u64,
                geometries: Vec::new(),
                postbuild: Vec::new(),
            },
        );
        let host_tlas_va = tlas_gpu_va(&list, va_tlas);
        assert_ne!(host_tlas_va, mgr.empty_tlas.gpu_va);
        // SAFETY: open list with live PSO, root signature, TLAS, and UAV/readback buffers.
        unsafe {
            list.keep(&root);
            list.keep(&pso);
            list.keep(&out_uav);
            list.keep(&readback);
            list.list.SetComputeRootSignature(&root);
            list.list.SetPipelineState(&pso);
            list.list.SetComputeRootShaderResourceView(0, host_tlas_va);
            list.list.SetComputeRootUnorderedAccessView(1, out_uav.GetGPUVirtualAddress());
            list.list.Dispatch(1, 1, 1);
            list.list.ResourceBarrier(&[transition(
                &out_uav,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.list.CopyBufferRegion(&readback, 0, &out_uav, 0, 16);
            list.list.Close().expect("Close");
        }
        host.execute(&[&list]);
    }

    // SAFETY: `host.execute` waited for GPU completion and `rb_ptr` is persistently mapped.
    let words = unsafe {
        let s = std::slice::from_raw_parts(rb_ptr.cast::<u32>(), 4);
        [s[0], s[1], s[2], s[3]]
    };
    assert_eq!(words[0], 1, "expected COMMITTED_TRIANGLE_HIT");
    assert_eq!(
        words[1], 1,
        "GeometryIndex() must remain 1 when geometry 0 is inactive"
    );
    assert_eq!(words[2], 0, "expected PrimitiveIndex() == 0");

    mgr.as_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_blas);
    mgr.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_blas);
    mgr.tlas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_tlas);
    mgr.table_delta.lock().unwrap_or_else(|e| e.into_inner()).note_evict();
    mgr.as_map_version.fetch_add(1, Ordering::Release);
    let _ = (&verts, &insts);
}

#[test]
fn tlas_table_cap_and_prebuild_bucket_monotonic_hysteresis() {
    // Hysteresis keeps the cached capacity when min_cap <= cached <= 2*min_cap.
    assert_eq!(tlas_table_cap_for(100, 0), 4096);
    assert_eq!(tlas_table_cap_for(100, 8192), 8192);
    assert_eq!(tlas_table_cap_for(100, 16384), 4096);
    assert_eq!(tlas_table_cap_for(3000, 4096), 8192);
    assert_eq!(tlas_table_cap_for(3000, 8192), 8192);
    assert_eq!(tlas_table_cap_for(3000, 16384), 16384);

    // Monotonic bucket rounding always covers `n` (64-step <= 256, 256-step above).
    assert_eq!(tlas_prebuild_bucket(0), 0);
    assert_eq!(tlas_prebuild_bucket(1), 64);
    assert_eq!(tlas_prebuild_bucket(64), 64);
    assert_eq!(tlas_prebuild_bucket(65), 128);
    assert_eq!(tlas_prebuild_bucket(257), 512);
    assert_eq!(tlas_prebuild_bucket(1025), 1280);
    let mut prev = 0;
    for n in [0, 1, 17, 64, 65, 255, 256, 257, 4096, 4097, 65536] {
        let b = tlas_prebuild_bucket(n);
        assert!(b >= n, "bucket({n})={b} must cover n");
        assert!(b >= prev, "bucket must be monotonic");
        prev = b;
    }
}

#[test]
fn cached_blas_table_incremental_updates_and_delta_evict_fallback() {
    let mut tbl = CachedBlasTable::default();
    tbl.rebuild_from_pairs([(0x1000, 0xA000), (0x2000, 0xB000)], 4096);
    assert_eq!(tbl.cap, 4096);
    assert_eq!(tbl.inserted, 2);

    let lookup = |t: &CachedBlasTable, key: u64| -> Option<u64> {
        let mask = (t.cap - 1) as usize;
        let base = (hash_u64(key) as usize) & mask;
        for step in 0..64 {
            let e = t.entries[(base + step) & mask];
            if e[0] == 0 {
                return None;
            }
            if e[0] == key {
                return Some(e[1]);
            }
        }
        None
    };

    assert_eq!(lookup(&tbl, 0x1000), Some(0xA000));
    assert_eq!(lookup(&tbl, 0x2000), Some(0xB000));
    assert_eq!(lookup(&tbl, 0x3000), None);

    // Incremental upsert: update existing 0x1000 + insert new 0x3000.
    assert!(tbl.apply_incremental(&[(0x1000, 0xA111), (0x3000, 0xC000)]));
    assert_eq!(tbl.inserted, 3);
    assert_eq!(lookup(&tbl, 0x1000), Some(0xA111));
    assert_eq!(lookup(&tbl, 0x2000), Some(0xB000));
    assert_eq!(lookup(&tbl, 0x3000), Some(0xC000));

    // TableDelta tracks inserts cleanly and switches to full rebuild on evict.
    let mut delta = TableDelta::default();
    delta.note_insert(0x4000, 0xD000);
    assert_eq!(delta.take(), (false, vec![(0x4000, 0xD000)]));
    delta.note_insert(0x5000, 0xE000);
    delta.note_evict();
    delta.note_insert(0x6000, 0xF000);
    assert_eq!(delta.take(), (true, Vec::new()));

    // Zero-alloc `geom_keys_match` must agree with `geom_keys_from_descs`.
    let descs = [
        D3D12_RAYTRACING_GEOMETRY_DESC {
            Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
            Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE,
            Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                    Transform3x4: 0x100,
                    IndexFormat: DXGI_FORMAT_R16_UINT,
                    VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                    IndexCount: 30,
                    VertexCount: 12,
                    IndexBuffer: 0x200,
                    VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                        StartAddress: 0x300,
                        StrideInBytes: 12,
                    },
                },
            },
        },
        HwRtManager::inactive_aabb_geom(0),
    ];
    let keys = geom_keys_from_descs(&descs);
    assert!(geom_keys_match(&keys, &descs));
    assert!(!geom_keys_match(&keys, &descs[..1]));
    let mut modified = descs;
    modified[0].Anonymous.Triangles.VertexCount = 15;
    assert!(!geom_keys_match(&keys, &modified));
}

#[test]
fn blas_pool_enforces_reuse_lag_fifo_and_byte_cap() {
    let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(host) = crate::host::host() else { return };
    if !supported(&host.device) {
        return;
    }
    let mk = |size: u64, ready_sub: u64| -> PooledBlas {
        let buffer = create_default_buffer(
            &host.device,
            size,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
            || format!("hwrt pool test {size}"),
        )
        .expect("create pool test buffer");
        // SAFETY: live D3D12 resource.
        let gpu_va = unsafe { buffer.GetGPUVirtualAddress() };
        PooledBlas { ready_sub, size, buffer, gpu_va, from_arena: false }
    };

    let mut pool = BlasPool::new();
    let e1 = mk(64 << 10, 100);
    let va1 = e1.gpu_va;
    let e2 = mk(64 << 10, 150);
    let va2 = e2.gpu_va;
    assert!(pool.give(e1, 128 << 10).is_empty());
    assert!(pool.give(e2, 128 << 10).is_empty());

    // Not ready before `finished >= 100`.
    assert!(pool.take(64 << 10, 99).is_none());
    // Ready at `finished == 100`, FIFO pops `e1` first while `e2` stays gated.
    let (_, popped_va, popped_sz, popped_arena) = pool.take(64 << 10, 100).expect("e1 ready at 100");
    assert_eq!(popped_va, va1);
    assert_eq!(popped_sz, 64 << 10);
    assert!(!popped_arena);
    assert!(pool.take(64 << 10, 149).is_none());

    // Byte cap evicts oldest entry (`e2` at ready_sub=150) when exceeding 128 KiB.
    let e3 = mk(128 << 10, 200);
    let evicted = pool.give(e3, 128 << 10);
    assert_eq!(evicted.len(), 1, "exceeding pool cap must evict oldest entry");
    // SAFETY: live evicted resource.
    assert_eq!(unsafe { evicted[0].GetGPUVirtualAddress() }, va2);

    // `trim_ready` drops entries ready at `finished >= 200` down to target 0.
    assert!(pool.trim_ready(199, 0).is_empty());
    let trimmed = pool.trim_ready(200, 0);
    assert_eq!(trimmed.len(), 1);
    assert_eq!(pool.bytes, 0);

    // Larger ready half-step bucket up to 2x size satisfies smaller request.
    let e4 = mk(128 << 10, 210);
    let va4 = e4.gpu_va;
    assert!(pool.give(e4, 256 << 10).is_empty());
    let (_, big_va, big_sz, _) = pool.take(64 << 10, 210).expect("128K bucket satisfies 64K ask");
    assert_eq!((big_va, big_sz), (va4, 128 << 10));
    assert_eq!(pool.bytes, 0);
}

#[test]
fn dxr11_table_ring_hits_incremental_updates_and_batched_postbuild() {
    let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(host) = hardware_test_host() else { return };
    const HLSL: &str = r#"
#define RS "SRV(t0), UAV(u0)"
RaytracingAccelerationStructure g_tlas : register(t0);
RWByteAddressBuffer g_out : register(u0);

[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
RayDesc ray;
ray.Origin = float3(0.25, 0.25, -2.0);
ray.TMin = 0.001;
ray.Direction = float3(0.0, 0.0, 1.0);
ray.TMax = 100.0;
RayQuery<RAY_FLAG_NONE> q;
q.TraceRayInline(g_tlas, 0, 0xFF, ray);
while (q.Proceed()) {}
g_out.Store4(0, uint4(
    q.CommittedStatus(),
    asuint(q.CommittedRayT()),
    q.CommittedInstanceID(),
    0
));
}
"#;
    let (dxil, _) = dxc_compile_and_disasm(HLSL, "main", "cs_6_6");
    let mgr = manager().expect("HwRtManager init");
    // Drain any messages from earlier tests when VICTORY_D3D12_DEBUG=1 is active.
    let _ = host.log_messages();
    let (va_a, va_b, va_c, va_tlas) = (
        0x7800_0000u64,
        0x7900_0000u64,
        0x7A00_0000u64,
        0x7B00_0000u64,
    );
    let verts_a: Box<[f32; 9]> = Box::new([0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
    let verts_c: Box<[f32; 9]> = Box::new([0.0, 0.0, -0.5, 1.0, 0.0, -0.5, 0.0, 1.0, -0.5]);
    let pb_a: Box<[u64; 2]> = Box::new([0u64; 2]);
    let pb_b: Box<[u64; 2]> = Box::new([0u64; 2]);
    let inst_a: Box<[D3D12_RAYTRACING_INSTANCE_DESC; 1]> = Box::new([
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0xAAA | (0xFF << 24),
            _bitfield2: 0,
            AccelerationStructure: va_a,
        },
    ]);
    let inst_ac: Box<[D3D12_RAYTRACING_INSTANCE_DESC; 2]> = Box::new([
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0xAAA | (0xFF << 24),
            _bitfield2: 0,
            AccelerationStructure: va_a,
        },
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0xCCC | (0xFF << 24),
            _bitfield2: 0,
            AccelerationStructure: va_c,
        },
    ]);

    let make_tri = |dest_va: u64, vb_va: u64, postbuild: Vec<(u64, u32)>| OwnedBuild {
        dest_va,
        source_va: 0,
        is_tlas: false,
        is_rehydrate: false,
        flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
        num_descs: 1,
        instance_descs_va: 0,
        geometries: vec![OwnedGeometry::Triangles {
            flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
            transform3x4: 0,
            index_format: 0,
            vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
            index_count: 0,
            vertex_count: 3,
            index_buffer: 0,
            vertex_buffer: vb_va,
            vertex_stride: 12,
        }],
        postbuild,
    };

    let out_uav = create_default_buffer(
        &host.device,
        256,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        || "hwrt ring test uav".into(),
    )
    .expect("out_uav");
    let (readback, rb_ptr) = create_readback(&host.device, 256).expect("readback");
    // SAFETY: valid compiled DXIL compute shader and root signature.
    let (root, pso) = unsafe {
        let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &dxil).unwrap();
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
            .unwrap();
        (root, pso)
    };

    // Pass 1: Build BLAS A + B with batched postbuild (CompactedSize + CurrentSize), then TLAS #1.
    let ups0 = STATS[21].load(Ordering::Relaxed);
    {
        let list = host.new_list().expect("new_list 1");
        let mut draw_state = crate::draw::State::default();
        mgr.execute_blas_batch(
            &list,
            &[
                make_tri(va_a, verts_a.as_ptr() as u64, vec![(pb_a.as_ptr() as u64, 0)]),
                make_tri(va_b, verts_a.as_ptr() as u64, vec![(pb_b.as_ptr() as u64, 3)]),
            ],
        );
        mgr.execute_build(
            &list,
            &mut draw_state,
            &OwnedBuild {
                dest_va: va_tlas,
                source_va: 0,
                is_tlas: true,
                is_rehydrate: false,
                flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0
                    as u32,
                num_descs: 1,
                instance_descs_va: inst_a.as_ptr() as u64,
                geometries: Vec::new(),
                postbuild: Vec::new(),
            },
        );
        // SAFETY: closing newly recorded test list.
        unsafe { list.list.Close().expect("Close 1") };
        host.execute(&[&list]);
    }
    assert!(
        STATS[21].load(Ordering::Relaxed) > ups0,
        "first TLAS after BLAS publish must upload a TableRing slot"
    );
    // Batched postbuild copy-back writes non-zero sizes into title memory.
    // SAFETY: `host.execute` completed the copy-back into `pb_a` and `pb_b`.
    let (compacted_a, current_b) = unsafe {
        (
            std::ptr::read_volatile(pb_a.as_ptr()),
            std::ptr::read_volatile(pb_b.as_ptr()),
        )
    };
    assert!(compacted_a > 0, "batched postbuild CompactedSize must be > 0");
    assert!(current_b > 0, "batched postbuild CurrentSize must be > 0");

    // Pass 2: Rebuild TLAS #2 with NO BLAS map change -> must hit TableRing fast path!
    let hits1 = STATS[20].load(Ordering::Relaxed);
    let ups1 = STATS[21].load(Ordering::Relaxed);
    {
        let list = host.new_list().expect("new_list 2");
        let mut draw_state = crate::draw::State::default();
        mgr.execute_build(
            &list,
            &mut draw_state,
            &OwnedBuild {
                dest_va: va_tlas,
                source_va: 0,
                is_tlas: true,
                is_rehydrate: false,
                flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0
                    as u32,
                num_descs: 1,
                instance_descs_va: inst_a.as_ptr() as u64,
                geometries: Vec::new(),
                postbuild: Vec::new(),
            },
        );
        // SAFETY: closing newly recorded test list.
        unsafe { list.list.Close().expect("Close 2") };
        host.execute(&[&list]);
    }
    assert_eq!(
        STATS[20].load(Ordering::Relaxed) - hits1,
        1,
        "unchanged as_map_version must hit TableRing with zero upload"
    );
    assert_eq!(
        STATS[21].load(Ordering::Relaxed) - ups1,
        0,
        "TableRing fast-path hit must not re-upload"
    );

    // Pass 3: Add BLAS C closer to camera (z=-0.5, t=1.5) via incremental TableDelta
    // upsert, rebuild TLAS #3, and verify inline DXR 1.1 RayQuery hits BLAS C!
    let ups2 = STATS[21].load(Ordering::Relaxed);
    {
        let list = host.new_list().expect("new_list 3");
        let mut draw_state = crate::draw::State::default();
        mgr.execute_blas_batch(&list, &[make_tri(va_c, verts_c.as_ptr() as u64, Vec::new())]);
        mgr.execute_build(
            &list,
            &mut draw_state,
            &OwnedBuild {
                dest_va: va_tlas,
                source_va: 0,
                is_tlas: true,
                is_rehydrate: false,
                flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0
                    as u32,
                num_descs: 2,
                instance_descs_va: inst_ac.as_ptr() as u64,
                geometries: Vec::new(),
                postbuild: Vec::new(),
            },
        );
        let host_tlas_va = tlas_gpu_va(&list, va_tlas);
        assert_ne!(host_tlas_va, mgr.empty_tlas.gpu_va);
        // SAFETY: open list with live PSO, root signature, TLAS, and UAV/readback buffers.
        unsafe {
            list.keep(&root);
            list.keep(&pso);
            list.keep(&out_uav);
            list.keep(&readback);
            list.list.SetComputeRootSignature(&root);
            list.list.SetPipelineState(&pso);
            list.list.SetComputeRootShaderResourceView(0, host_tlas_va);
            list.list.SetComputeRootUnorderedAccessView(1, out_uav.GetGPUVirtualAddress());
            list.list.Dispatch(1, 1, 1);
            list.list.ResourceBarrier(&[transition(
                &out_uav,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.list.CopyBufferRegion(&readback, 0, &out_uav, 0, 16);
            list.list.Close().expect("Close 3");
        }
        host.execute(&[&list]);
    }
    assert_eq!(
        STATS[21].load(Ordering::Relaxed) - ups2,
        1,
        "adding BLAS C must publish one updated TableRing slot"
    );
    // SAFETY: `host.execute` waited for completion; `rb_ptr` is persistently mapped.
    let words = unsafe {
        let s = std::slice::from_raw_parts(rb_ptr.cast::<u32>(), 4);
        [s[0], s[1], s[2], s[3]]
    };
    assert_eq!(words[0], 1, "expected COMMITTED_TRIANGLE_HIT");
    assert!(
        (f32::from_bits(words[1]) - 1.5).abs() < 1e-4,
        "expected hit on BLAS C at t=1.5, got t={}",
        f32::from_bits(words[1])
    );
    assert_eq!(words[2], 0xCCC, "expected InstanceID 0xCCC for BLAS C");
    if crate::switch::on("VICTORY_D3D12_DEBUG") {
        let info_queue = host.device.cast::<ID3D12InfoQueue>().is_ok();
        eprintln!(
            "hwrt D3D12 debug validation: enhanced_barriers={} info_queue={}",
            mgr.enhanced_barriers, info_queue
        );
    }
    if let Some(err) = host.log_messages() {
        panic!("D3D12 debug layer reported an error during HWRT Enhanced Barriers / TableRing test: {err}");
    }

    for va in [va_a, va_b, va_c] {
        mgr.as_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va);
        mgr.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va);
    }
    mgr.tlas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_tlas);
    mgr.table_delta.lock().unwrap_or_else(|e| e.into_inner()).note_evict();
    mgr.as_map_version.fetch_add(1, Ordering::Release);
    let _ = (&verts_a, &verts_c, &pb_a, &pb_b, &inst_a, &inst_ac);
}

#[test]
fn readable_len_safecopy_probe_stops_at_uncommitted_page() {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    const PAGE: usize = 4096;
    // Reserve 3 pages, commit only the first 2 so page 2 is guaranteed uncommitted.
    // SAFETY: OS virtual memory reservation/commit, released before returning.
    let base = unsafe { VirtualAlloc(std::ptr::null(), 3 * PAGE, MEM_RESERVE, PAGE_READWRITE) };
    assert!(!base.is_null());
    // SAFETY: first 2 pages lie inside the reservation.
    let committed = unsafe { VirtualAlloc(base, 2 * PAGE, MEM_COMMIT, PAGE_READWRITE) };
    assert_eq!(committed, base);

    let addr = base as u64;
    assert_eq!(readable_len(addr, PAGE as u64), PAGE as u64);
    assert_eq!(readable_len(addr + 123, (2 * PAGE - 123) as u64), (2 * PAGE - 123) as u64);
    assert_eq!(readable_len(addr + 123, (3 * PAGE) as u64), (2 * PAGE - 123) as u64);
    assert_eq!(readable_len(addr + (2 * PAGE) as u64, PAGE as u64), 0);
    assert!(title_readable(addr, (2 * PAGE) as u64));
    assert!(!title_readable(addr, (2 * PAGE + 1) as u64));

    // SAFETY: releases the reservation allocated above.
    unsafe {
        let _ = VirtualFree(base, 0, MEM_RELEASE);
    }
}

#[test]
fn blas_half_step_buckets_are_64k_aligned_and_poolable() {
    let cases = [
        (1, 64 << 10),
        (64 << 10, 64 << 10),
        ((64 << 10) + 1, 128 << 10),
        (128 << 10, 128 << 10),
        ((128 << 10) + 1, 192 << 10),
        (192 << 10, 192 << 10),
        ((192 << 10) + 1, 256 << 10),
        (300 << 10, 384 << 10),
        (400 << 10, 512 << 10),
        (700 << 10, 768 << 10),
        (12 << 20, 12 << 20),
        (16 << 20, 16 << 20),
    ];
    for (need, want) in cases {
        let got = blas_alloc_size(need);
        assert_eq!(got, want, "need={need}");
        assert_eq!(got % (64 << 10), 0);
        assert!(blas_poolable(got), "got={got}");
    }
    assert!(!blas_poolable(96 << 10));
    assert!(!blas_poolable(20 << 20));
}

#[test]
fn blas_arena_buckets_are_256b_aligned_and_poolable() {
    let cases = [
        (1, 4 << 10),
        (4 << 10, 4 << 10),
        ((4 << 10) + 1, 6 << 10),
        (6 << 10, 6 << 10),
        ((6 << 10) + 1, 8 << 10),
        (10 << 10, 12 << 10),
        (14 << 10, 16 << 10),
        (20 << 10, 24 << 10),
        (30 << 10, 32 << 10),
        (40 << 10, 48 << 10),
        (50 << 10, 64 << 10),
        (90 << 10, 96 << 10),
        (100 << 10, 128 << 10),
        (3 << 20, 3 << 20),
        (4 << 20, 4 << 20),
    ];
    for (need, want) in cases {
        let got = blas_arena_size(need);
        assert_eq!(got, want, "need={need}");
        assert!(got.is_multiple_of(256), "must stay 256-byte DXR aligned");
        assert!(blas_slice_poolable(got), "got={got}");
    }
    assert!(!blas_slice_poolable(5 << 10));
    assert!(!blas_slice_poolable(20 << 20));
}

#[test]
fn blas_arena_packer_suballocates_packs_tails_and_rolls_over() {
    let mut packer = ArenaPacker::<u64>::new(BLAS_ARENA_BYTES);
    let make = |idx: u64| Some((idx + 1, 0x1_0000_0000 + idx * BLAS_ARENA_BYTES));

    // Fill chunk 0 almost completely: 7 x 1 MiB = 7 MiB used, 1 MiB tail left (in 8 MiB chunk).
    for i in 0..7 {
        let (cidx, off, chunk, va, dropped, _) = packer.alloc_with(1 << 20, 0, 1, make).unwrap();
        assert_eq!(cidx, 0);
        assert_eq!(off, i * (1 << 20));
        assert_eq!(chunk, 1);
        assert_eq!(va, 0x1_0000_0000 + i * (1 << 20));
        assert!(dropped.is_empty());
    }
    assert_eq!(packer.chunks_created, 1);
    assert_eq!(packer.live_chunks, 1);

    // 2 MiB does not fit in chunk 0's 1 MiB tail -> opens chunk 1 while keeping chunk 0 live.
    let (cidx, off, chunk, va, _, _) = packer.alloc_with(2 << 20, 0, 1, make).unwrap();
    assert_eq!(cidx, 1);
    assert_eq!(off, 0);
    assert_eq!(chunk, 2);
    assert_eq!(va, 0x1_0000_0000 + BLAS_ARENA_BYTES);
    assert_eq!(packer.chunks_created, 2);
    assert_eq!(packer.live_chunks, 2);

    // Fullest-chunk-first packs subsequent 512 KiB slices into chunk 0's 1 MiB tail.
    let (c_idx_a, _, c_a, va_a, _, _) = packer.alloc_with(512 << 10, 0, 1, make).unwrap();
    let (c_idx_b, _, c_b, va_b, _, _) = packer.alloc_with(512 << 10, 0, 1, make).unwrap();
    assert_eq!((c_idx_a, c_a, va_a), (0, 1, 0x1_0000_0000 + (7 << 20)));
    assert_eq!((c_idx_b, c_b, va_b), (0, 1, 0x1_0000_0000 + (7 << 20) + (512 << 10)));
    assert_eq!(packer.chunks_created, 2);
    assert_eq!(packer.chunks[0].as_ref().unwrap().free_bytes, 0);
}

#[test]
fn blas_arena_coalesces_holes_and_reclaims_empty_chunks() {
    let mut packer = ArenaPacker::<u64>::new(BLAS_ARENA_BYTES);
    let make = |idx: u64| Some((idx + 1, 0x2_0000_0000 + idx * BLAS_ARENA_BYTES));

    // Allocate 4 x 2 MiB filling chunk 0 completely (8 MiB), plus 1 x 2 MiB in chunk 1.
    let mut a = Vec::new();
    for _ in 0..4 {
        let (idx, off, _, _, _, _) = packer.alloc_with(2 << 20, 0, 1, make).unwrap();
        a.push((idx, off));
    }
    let (c1, o1, _, _, _, _) = packer.alloc_with(2 << 20, 0, 1, make).unwrap();
    assert_eq!(c1, 1);
    assert_eq!(packer.live_chunks, 2);

    // Free two adjacent 2 MiB slices in chunk 0 (ready at sub 10).
    packer.free(a[1].0, a[1].1, 2 << 20, 10);
    packer.free(a[2].0, a[2].1, 2 << 20, 10);
    // Before sub 10, the resting slices cannot be reused yet.
    assert_eq!(packer.reclaim_ready(9, 1).1, 0);
    // At sub 10 they coalesce into one 4 MiB free interval in chunk 0 (fuller than chunk 1!).
    let (idx, off, _, _, _, reclaimed) = packer.alloc_with(4 << 20, 10, 1, make).unwrap();
    assert_eq!(reclaimed, 4 << 20);
    assert_eq!((idx, off), (0, 2 << 20), "adjacent 2 MiB holes must coalesce into a 4 MiB slice");
    assert_eq!(packer.live_chunks, 2, "must reuse coalesced hole instead of allocating chunk 2");

    // Free the single slice in chunk 1 and trim with max_spares=0 -> chunk 1 releases.
    packer.free(c1, o1, 2 << 20, 20);
    let (dropped, _) = packer.reclaim_ready(20, 0);
    assert_eq!(dropped, vec![2], "drained chunk 1 must be released back to the host");
    assert_eq!(packer.live_chunks, 1);

    // Churn 200 mixed-size waves without leaking chunks.
    for wave in 0..200u64 {
        let sub = 30 + wave * 2;
        let sz = if wave % 2 == 0 { 128 << 10 } else { 768 << 10 };
        let (ci, co, _, _, _, _) = packer.alloc_with(sz, sub, 0, make).unwrap();
        packer.free(ci, co, sz, sub + 1);
    }
    let (dropped_end, _) = packer.reclaim_ready(1000, 0);
    let _ = dropped_end;
    assert!(packer.live_chunks <= 2, "churn must stay bounded, got {}", packer.live_chunks);
}

#[test]
fn blas_compaction_copy_shrinks_and_traces_correctly() {
    let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(host) = hardware_test_host() else { return };
    if !compact_enabled() {
        return;
    }
    let mgr = manager().expect("HwRtManager init");
    let _ = host.log_messages();

    const HLSL: &str = r#"
RaytracingAccelerationStructure g_tlas : register(t0);
RWByteAddressBuffer g_out : register(u0);

[RootSignature("SRV(t0), UAV(u0)")]
[numthreads(1, 1, 1)]
void main() {
RayDesc r;
r.Origin = float3(0.25, 0.25, -2.0);
r.Direction = float3(0.0, 0.0, 1.0);
r.TMin = 0.001;
r.TMax = 100.0;
RayQuery<RAY_FLAG_FORCE_OPAQUE> q;
q.TraceRayInline(g_tlas, RAY_FLAG_NONE, 0xFF, r);
q.Proceed();
g_out.Store4(0, uint4(
    q.CommittedStatus(),
    asuint(q.CommittedRayT()),
    q.CommittedInstanceID(),
    0
));
}
"#;
    let (dxil, _) = dxc_compile_and_disasm(HLSL, "main", "cs_6_6");
    let out_uav = create_default_buffer(
        &host.device,
        256,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        || "hwrt compact test uav".into(),
    )
    .expect("out_uav");
    let (readback, rb_ptr) = create_readback(&host.device, 256).expect("readback");
    // SAFETY: valid compiled DXIL compute shader and root signature.
    let (root, pso) = unsafe {
        let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &dxil).unwrap();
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
            .unwrap();
        (root, pso)
    };

    // Build a 1,500-triangle BLAS so uncompressed prebuild size exceeds 128 KiB and
    // GPU hardware compaction demonstrably shrinks the structure.
    const TRIS: usize = 1500;
    let mut verts: Vec<[f32; 3]> = Vec::with_capacity(TRIS * 3);
    // Triangle 0 sits right under the test ray at (0.25, 0.25, 0.0) -> t = 2.0.
    verts.push([0.0, 0.0, 0.0]);
    verts.push([1.0, 0.0, 0.0]);
    verts.push([0.0, 1.0, 0.0]);
    for i in 1..TRIS {
        let x = (i % 50) as f32 * 0.2 + 5.0;
        let y = (i / 50) as f32 * 0.2 + 5.0;
        verts.push([x, y, 0.0]);
        verts.push([x + 0.1, y, 0.0]);
        verts.push([x, y + 0.1, 0.0]);
    }
    let pb_dummy: Box<[u64; 2]> = Box::new([0u64; 2]);
    let (va_src, va_dst, va_tlas) = (0x7C00_0000u64, 0x7D00_0000u64, 0x7E00_0000u64);
    let inst_dst: Box<[D3D12_RAYTRACING_INSTANCE_DESC; 1]> = Box::new([
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0x555 | (0xFF << 24),
            _bitfield2: 0,
            AccelerationStructure: va_dst,
        },
    ]);

    // Pass 1: Build source BLAS with ALLOW_COMPACTION + COMPACTED_SIZE postbuild.
    {
        let list = host.new_list().expect("new_list 1");
        let flags = (D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0
            | D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION.0)
            as u32;
        mgr.execute_blas_batch(
            &list,
            &[OwnedBuild {
                dest_va: va_src,
                source_va: 0,
                is_tlas: false,
                is_rehydrate: false,
                flags,
                num_descs: 1,
                instance_descs_va: 0,
                geometries: vec![OwnedGeometry::Triangles {
                    flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
                    transform3x4: 0,
                    index_format: 0,
                    vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
                    index_count: 0,
                    vertex_count: verts.len() as u32,
                    index_buffer: 0,
                    vertex_buffer: verts.as_ptr() as u64,
                    vertex_stride: 12,
                }],
                postbuild: vec![(pb_dummy.as_ptr() as u64, 0)],
            }],
        );
        // SAFETY: closing newly recorded test list.
        unsafe { list.list.Close().expect("Close 1") };
        host.execute(&[&list]);
    }

    let src_entry = mgr
        .as_map
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&va_src)
        .cloned()
        .expect("source BLAS built");
    assert_ne!(src_entry.compact_seq.load(Ordering::Acquire), 0);
    assert_ne!(src_entry.compact_sub.load(Ordering::Acquire), 0);

    // Pass 2: Execute COMPACT copy to `va_dst`, build TLAS referencing `va_dst`, and trace!
    let compact_before = STATS[24].load(Ordering::Relaxed);
    {
        let list = host.new_list().expect("new_list 2");
        let mut draw_state = crate::draw::State::default();
        mgr.execute_copy(
            &list,
            va_dst,
            va_src,
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT.0 as u32,
        );
        mgr.execute_build(
            &list,
            &mut draw_state,
            &OwnedBuild {
                dest_va: va_tlas,
                source_va: 0,
                is_tlas: true,
                is_rehydrate: false,
                flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0
                    as u32,
                num_descs: 1,
                instance_descs_va: inst_dst.as_ptr() as u64,
                geometries: Vec::new(),
                postbuild: Vec::new(),
            },
        );
        let host_tlas_va = tlas_gpu_va(&list, va_tlas);
        assert_ne!(host_tlas_va, mgr.empty_tlas.gpu_va);
        // SAFETY: open list with live PSO, root signature, TLAS, and UAV/readback buffers.
        unsafe {
            list.keep(&root);
            list.keep(&pso);
            list.keep(&out_uav);
            list.keep(&readback);
            list.list.SetComputeRootSignature(&root);
            list.list.SetPipelineState(&pso);
            list.list.SetComputeRootShaderResourceView(0, host_tlas_va);
            list.list.SetComputeRootUnorderedAccessView(1, out_uav.GetGPUVirtualAddress());
            list.list.Dispatch(1, 1, 1);
            list.list.ResourceBarrier(&[transition(
                &out_uav,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.list.CopyBufferRegion(&readback, 0, &out_uav, 0, 16);
            list.list.Close().expect("Close 2");
        }
        host.execute(&[&list]);
    }

    let dst_entry = mgr
        .submitted_blas_map
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&va_dst)
        .cloned()
        .expect("compacted BLAS published");
    assert!(
        STATS[24].load(Ordering::Relaxed) > compact_before,
        "expected hardware compaction count to increment"
    );
    assert_ne!(dst_entry.gpu_va, src_entry.gpu_va, "compacted BLAS must be a distinct buffer");
    assert!(
        dst_entry.size <= src_entry.size,
        "compacted BLAS size {} must not exceed source size {}",
        dst_entry.size,
        src_entry.size
    );
    // SAFETY: `host.execute` waited for completion; `rb_ptr` is persistently mapped.
    let words = unsafe {
        let s = std::slice::from_raw_parts(rb_ptr.cast::<u32>(), 4);
        [s[0], s[1], s[2], s[3]]
    };
    assert_eq!(words[0], 1, "expected COMMITTED_TRIANGLE_HIT on compacted BLAS");
    assert!(
        (f32::from_bits(words[1]) - 2.0).abs() < 1e-4,
        "expected hit at t=2.0, got t={}",
        f32::from_bits(words[1])
    );
    assert_eq!(words[2], 0x555, "expected InstanceID 0x555");
    if let Some(err) = host.log_messages() {
        panic!("D3D12 debug layer reported an error during BLAS compaction test: {err}");
    }

    for va in [va_src, va_dst] {
        mgr.as_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va);
        mgr.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va);
    }
    mgr.tlas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_tlas);
    mgr.table_delta.lock().unwrap_or_else(|e| e.into_inner()).note_evict();
    mgr.as_map_version.fetch_add(1, Ordering::Release);
    let _ = (&verts, &pb_dummy, &inst_dst);
}

#[test]
fn effective_bvh_idle_ms_scales_under_pressure_and_respects_explicit_override() {
    const MIB: u64 = 1 << 20;
    // Unpressured below 1.5 GiB headroom: keeps full 300 s baseline.
    assert_eq!(effective_bvh_idle_ms(300_000, false, false, 900 * MIB), (300_000, 1536 * MIB));
    assert_eq!(effective_bvh_idle_ms(300_000, false, false, 1536 * MIB), (300_000, 1536 * MIB));
    // Unpressured over 1.5 GiB: steps down to 90 s.
    assert_eq!(effective_bvh_idle_ms(300_000, false, false, 1600 * MIB), (90_000, 1536 * MIB));
    // Pressured below 900 MiB: still keeps 300 s.
    assert_eq!(effective_bvh_idle_ms(300_000, false, true, 900 * MIB), (300_000, 900 * MIB));
    // Pressured over 900 MiB: steps down to 45 s so stale chapter BLASes reclaim before OOM.
    assert_eq!(effective_bvh_idle_ms(300_000, false, true, 950 * MIB), (45_000, 900 * MIB));
    // Explicit override (including 0 = never) is always honoured verbatim.
    assert_eq!(effective_bvh_idle_ms(0, true, true, 3000 * MIB), (0, 900 * MIB));
    assert_eq!(effective_bvh_idle_ms(180_000, true, true, 3000 * MIB), (180_000, 900 * MIB));
    assert_eq!(effective_bvh_idle_ms(15_000, true, false, 500 * MIB), (15_000, 1536 * MIB));
    // Large VRAM adapters (>= 18 GiB) also cap unpressured headroom at 1.5 GiB and pressured at 900 MiB.
    const GIB: u64 = 1 << 30;
    assert_eq!(effective_bvh_idle_ms_for_budget(300_000, false, false, 1500 * MIB, Some(21 * GIB)), (300_000, 1536 * MIB));
    assert_eq!(effective_bvh_idle_ms_for_budget(300_000, false, false, 1600 * MIB, Some(21 * GIB)), (90_000, 1536 * MIB));
    assert_eq!(effective_bvh_idle_ms_for_budget(300_000, false, true, 950 * MIB, Some(21 * GIB)), (45_000, 900 * MIB));
}

#[test]
fn blas_pool_trim_ready_preserves_live_arena_slices_and_reclaims_drained_arenas() {
    let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(host) = crate::host::host() else { return };
    if !supported(&host.device) {
        return;
    }
    let arena_a = create_default_buffer(
        &host.device,
        256 << 10,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
        || "hwrt trim arena A".into(),
    )
    .expect("arena A");
    let arena_b = create_default_buffer(
        &host.device,
        256 << 10,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
        || "hwrt trim arena B".into(),
    )
    .expect("arena B");
    // SAFETY: live D3D12 resources.
    let (va_a, va_b) = unsafe { (arena_a.GetGPUVirtualAddress(), arena_b.GetGPUVirtualAddress()) };

    let mut pool = BlasPool::new();
    // Arena A stays externally pinned by `arena_a` (simulating a live sibling BLAS).
    assert!(pool
        .give(
            PooledBlas {
                ready_sub: 10,
                size: 64 << 10,
                buffer: arena_a.clone(),
                gpu_va: va_a,
                from_arena: true,
            },
            1 << 20,
        )
        .is_empty());
    // Arena B has 2 pooled slices and zero external references after `drop(arena_b)`.
    assert!(pool
        .give(
            PooledBlas {
                ready_sub: 10,
                size: 64 << 10,
                buffer: arena_b.clone(),
                gpu_va: va_b,
                from_arena: true,
            },
            1 << 20,
        )
        .is_empty());
    assert!(pool
        .give(
            PooledBlas {
                ready_sub: 10,
                size: 64 << 10,
                buffer: arena_b,
                gpu_va: va_b + (64 << 10),
                from_arena: true,
            },
            1 << 20,
        )
        .is_empty());

    // `trim_ready` must reclaim both slices of drained Arena B while keeping
    // pinned Arena A's slice reusable so no hole is stranded.
    let dropped = pool.trim_ready(10, 0);
    assert_eq!(dropped.len(), 2, "only the completely drained arena's slices should drop");
    assert_eq!(pool.bytes, 64 << 10, "pinned arena's slice must remain pooled for reuse");
    let (_, reused_va, _, reused_arena) = pool.take(64 << 10, 10).expect("arena A slice still pooled");
    assert_eq!(reused_va, va_a);
    assert!(reused_arena);
    drop(arena_a);
}

#[test]
fn hwrt_vram_pressure_uses_91pct_and_1_5gib_reserve_on_high_vram_gpus() {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    // 21.2 GiB RTX 4090 budget: 88% (18.6 GiB used, 2.6 GiB free) is NOT pressured.
    let b4090 = 21 * GIB + 200 * MIB;
    assert!(!hwrt_vram_pressured(Some([b4090, 18 * GIB + 600 * MIB, 0, 0])));
    // 91.5% (19.4 GiB used) IS pressured.
    assert!(hwrt_vram_pressured(Some([b4090, 19 * GIB + 400 * MIB, 0, 0])));
    // 15 GiB (16 GiB GPU): 13.4 GiB used (1.6 GiB free, 89.3%) is NOT pressured; 13.6 GiB (1.4 GiB < 1.5 GiB reserve) IS.
    assert!(!hwrt_vram_pressured(Some([15 * GIB, 13 * GIB + 400 * MIB, 0, 0])));
    assert!(hwrt_vram_pressured(Some([15 * GIB, 13 * GIB + 600 * MIB, 0, 0])));
    // Smaller (10 GiB) GPU uses unified VramZone absolute floor (y_enter = 1280 MiB free,
    // eliminating the old < 14 GiB 85% cliff): 1448 MiB free is Green, 1024 MiB free is pressured.
    assert!(!hwrt_vram_pressured(Some([10 * GIB, 8 * GIB + 600 * MIB, 0, 0])));
    assert!(hwrt_vram_pressured(Some([10 * GIB, 9 * GIB, 0, 0])));
    assert!(!hwrt_vram_pressured(None));
}

#[test]
fn auto_compact_selects_only_immutable_static_blases_without_title_compact_pb() {
    // Static, non-refit, no title COMPACTED_SIZE postbuild, enabled -> auto-compact!
    assert!(should_auto_compact_blas(false, false, false, true));
    // Dynamic (ALLOW_UPDATE), refit, title already requested COMPACTED_SIZE, or disabled -> skip.
    assert!(!should_auto_compact_blas(true, false, false, true));
    assert!(!should_auto_compact_blas(false, true, false, true));
    assert!(!should_auto_compact_blas(false, false, true, true));
    assert!(!should_auto_compact_blas(false, false, false, false));

    // Bug 2B: rebuilding an already-live non-update BLAS at the same `console_va`
    // must NOT re-tag `ALLOW_COMPACT` (stops stationary rebuild <-> compaction churn).
    assert!(should_auto_compact_new_blas(false, false, false, true, false));
    assert!(!should_auto_compact_new_blas(false, false, false, true, true));
}

#[test]
fn compact_gen_matches_rejects_stale_seq_or_sub_generation() {
    let Some(_) = hardware_test_host() else { return };
    let mgr = manager().expect("HwRtManager init");
    let blas = mgr
        .alloc_fresh_blas(0x5556_0000_0000, 64 << 10, false, 0, 0, Vec::new(), 1, false)
        .expect("alloc blas");
    blas.compact_seq.store(10, Ordering::Release);
    blas.compact_sub.store(5, Ordering::Release);
    assert!(compact_gen_matches(&blas, 10, 5));
    // Rebuilt in-place with a new postbuild seq or cleared sub must be rejected.
    blas.compact_seq.store(11, Ordering::Release);
    assert!(!compact_gen_matches(&blas, 10, 5));
    blas.compact_seq.store(10, Ordering::Release);
    blas.compact_sub.store(0, Ordering::Release);
    assert!(!compact_gen_matches(&blas, 10, 5));
}

#[test]
fn auto_compact_alloc_keeps_existing_in_as_map_until_publish() {
    let Some(_) = hardware_test_host() else { return };
    let mgr = manager().expect("HwRtManager init");
    let console_va = 0x5555_0000_0000u64;
    let existing = mgr
        .alloc_fresh_blas(console_va, 64 << 10, false, 0, 0, Vec::new(), 1, false)
        .expect("alloc existing");
    mgr.publish_blas_batch(vec![(console_va, existing.0.clone())]);

    // Auto-compact allocates with `register_as_map = false`: recording-time `as_map`
    // MUST still point to `existing` until submission-time `publish_compacted_blas_batch`.
    let compacted = mgr
        .alloc_fresh_blas_inner(console_va, 32 << 10, false, 0, 0, Vec::new(), 1, true, false)
        .expect("alloc compacted");
    {
        let rec = mgr.as_map.read().unwrap_or_else(|e| e.into_inner());
        let cur = rec.get(&console_va).expect("existing still in as_map");
        assert!(
            Arc::ptr_eq(cur, &existing.0),
            "as_map must keep existing BLAS until compaction executes"
        );
    }
    // Submission-time publish atomically swaps BOTH `as_map` and `submitted_blas_map`.
    mgr.publish_compacted_blas_batch(vec![(console_va, existing.0.clone(), compacted.0.clone())]);
    {
        let rec = mgr.as_map.read().unwrap_or_else(|e| e.into_inner());
        let sub = mgr.submitted_blas_map.read().unwrap_or_else(|e| e.into_inner());
        assert!(Arc::ptr_eq(rec.get(&console_va).unwrap(), &compacted.0));
        assert!(Arc::ptr_eq(sub.get(&console_va).unwrap(), &compacted.0));
    }
}

#[test]
fn scoped_blas_barriers_apply_only_to_small_bounded_batches() {
    assert!(should_use_scoped_blas_barriers(1, 2, true));
    assert!(should_use_scoped_blas_barriers(16, 48, true));
    assert!(should_use_scoped_blas_barriers(32, 96, true));
    // Large static rehydrate batches (> 32 BLASes) or too many buffers (> 96) fall back to global.
    assert!(!should_use_scoped_blas_barriers(33, 40, true));
    assert!(!should_use_scoped_blas_barriers(32, 97, true));
    assert!(!should_use_scoped_blas_barriers(0, 4, true));
    assert!(!should_use_scoped_blas_barriers(4, 0, true));
    assert!(!should_use_scoped_blas_barriers(4, 8, false));
}

#[test]
fn scoped_blas_barriers_track_inputs_up_to_max_batch_and_reject_overflow() {
    assert_eq!(SCOPED_BLAS_MAX_BATCH, 32);
    assert_eq!(SCOPED_BLAS_MAX_BUFS, 96);
    // 17..=32 BLAS batches must be tracked (previously hardcoded <= 16 dropped all VB/IB barriers).
    for batch in [17usize, 24, 32] {
        let track_inputs = batch <= SCOPED_BLAS_MAX_BATCH;
        assert!(track_inputs, "batch={batch} must track VB/IB inputs");
        assert!(should_use_scoped_blas_barriers(batch, SCOPED_BLAS_MAX_BUFS, true));
    }
    assert!(!should_use_scoped_blas_barriers(SCOPED_BLAS_MAX_BATCH + 1, 32, true));
    assert!(!should_use_scoped_blas_barriers(SCOPED_BLAS_MAX_BATCH, SCOPED_BLAS_MAX_BUFS + 1, true));
}

#[test]
fn arena_packer_pick_draining_chunk_excludes_victim_and_reclaims_after_evacuation() {
    let chunk_bytes = BLAS_ARENA_BYTES; // 8 MiB
    let mut packer: ArenaPacker<u64> = ArenaPacker::new(chunk_bytes);
    let mut next_id = 1u64;
    let mut alloc = |p: &mut ArenaPacker<u64>, sz: u64, sub: u64| {
        p.alloc_with(sz, sub, 0, |_| {
            let id = next_id;
            next_id += 1;
            Some((id, id << 24))
        })
        .expect("alloc")
    };

    // Create 3 chunks: chunk 0 has 1 MiB live (7 MiB free), chunks 1 & 2 have 4 MiB live each.
    let (c0_a, o0_a, ..) = alloc(&mut packer, 1 << 20, 0);
    let (c0_b, o0_b, ..) = alloc(&mut packer, 7 << 20, 0);
    let (c1_a, o1_a, ..) = alloc(&mut packer, 4 << 20, 0);
    let (c1_b, o1_b, ..) = alloc(&mut packer, 4 << 20, 0);
    let (c2_a, o2_a, ..) = alloc(&mut packer, 4 << 20, 0);
    let (c2_b, o2_b, ..) = alloc(&mut packer, 4 << 20, 0);
    assert_eq!((c0_a, c0_b, c1_a, c1_b, c2_a, c2_b), (0, 0, 1, 1, 2, 2));

    // Free 7 MiB from chunk 0 and 4 MiB each from chunks 1 & 2 -> chunk 0 is 87.5% free!
    packer.free(c0_b, o0_b, 7 << 20, 1);
    packer.free(c1_b, o1_b, 4 << 20, 1);
    packer.free(c2_b, o2_b, 4 << 20, 1);
    let _ = packer.reclaim_ready(1, 0);
    assert_eq!(packer.live_chunks, 3);

    // Pick victim: must choose chunk 0 (7 MiB free >= 6 MiB threshold, 8 MiB free in chunks 1+2).
    let victim = packer.pick_draining_chunk((chunk_bytes * 3) / 4);
    assert_eq!(victim, Some(0));

    // Evacuate the surviving 1 MiB slice from chunk 0: must NOT land back in chunk 0!
    let (new_c, _new_off, ..) = alloc(&mut packer, 1 << 20, 2);
    assert_ne!(new_c, 0, "draining chunk must be excluded from new allocations");

    // Free old slice in chunk 0 and reclaim -> chunk 0 drains completely and drops!
    packer.free(c0_a, o0_a, 1 << 20, 3);
    let (dropped, _) = packer.reclaim_ready(3, 0);
    assert_eq!(dropped.len(), 1, "drained victim chunk must be released immediately");
    assert_eq!(packer.live_chunks, 2);
    assert!(packer.draining.is_empty());
    let _ = (o1_a, o2_a);
}

/// Deterministic 32-minute open-world HWRT BLAS arena fragmentation simulation
/// modeled on `17072.log` (`live_mb ~880 MB`: ~485 MB static + ~395 MB dynamic
/// `ALLOW_UPDATE`, 60k ephemeral pre-compaction static builds, 69k district
/// idle evictions): compares Wave 22 (2-class `16 MiB` mixed `BLAS_ARENA` +
/// `COMPACT_ARENA`, no defrag) against Wave 23 (3-class `8 MiB` `STAGING` +
/// `UPDATE` + `COMPACT` + sparse-chunk draining evacuation).
#[test]
fn sim_hwrt_32min_open_world_3class_8mb_defrag_vs_2class_16mb() {
    struct LiveSlice {
        arena: u8, // 0=staging/mixed, 1=update, 2=compact
        chunk: usize,
        off: u64,
        size: u64,
        district: usize,
    }

    // Simple deterministic LCG for repeatable BLAS sizes (16 KiB..1 MiB buckets).
    let mut rng = 0x5EED_1707_2026_u64;
    let mut next_size = |lo_kb: u64, hi_kb: u64| -> u64 {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let span = (hi_kb - lo_kb).max(1);
        let kb = lo_kb + ((rng >> 33) % span);
        blas_arena_size(kb << 10)
    };

    // Pre-generate 6 districts of open-world driving + eviction events so both
    // allocators replay the EXACT same workload.
    struct DistrictWork {
        static_builds: Vec<(u64, u64, bool)>, // (pre_size, compact_size, shrinks)
        dynamic_builds: Vec<u64>,
    }
    let districts: Vec<DistrictWork> = (0..6)
        .map(|_| {
            let static_builds = (0..900usize)
                .map(|i| {
                    let pre = next_size(96, 768);
                    let shrinks = !i.is_multiple_of(5); // ~20% non-shrinking static BLASes
                    let cmp = if shrinks {
                        blas_arena_size((pre * 55) / 100)
                    } else {
                        pre
                    };
                    (pre, cmp, shrinks)
                })
                .collect();
            let dynamic_builds = (0..750).map(|_| next_size(64, 512)).collect();
            DistrictWork {
                static_builds,
                dynamic_builds,
            }
        })
        .collect();

    let alloc_from = |p: &mut ArenaPacker<u64>, sz: u64, sub: u64, id_ctr: &mut u64| -> (usize, u64) {
        let (c, o, ..) = p
            .alloc_with(sz, sub, 0, |_| {
                *id_ctr += 1;
                Some((*id_ctr, *id_ctr << 24))
            })
            .expect("arena alloc");
        (c, o)
    };

    // --- Baseline (Wave 22): 2-class 16 MiB (mixed staging+update+non-shrinking static, compact) ---
    let (base_live_mb, base_arena_mb, base_chunks) = {
        let mut blas = ArenaPacker::<u64>::new(16 << 20);
        let mut compact = ArenaPacker::<u64>::new(16 << 20);
        let mut live: Vec<LiveSlice> = Vec::new();
        let mut id = 0u64;
        let mut sub = 1u64;
        for (d, dw) in districts.iter().enumerate() {
            // Interleave ephemeral static builds and dynamic ALLOW_UPDATE builds in `blas`.
            let n = dw.static_builds.len().max(dw.dynamic_builds.len());
            for i in 0..n {
                sub += 1;
                if let Some(&(pre, cmp, shrinks)) = dw.static_builds.get(i) {
                    let (c, o) = alloc_from(&mut blas, pre, sub, &mut id);
                    if shrinks {
                        // Freed 2 frames later after compaction into `compact`.
                        let (cc, co) = alloc_from(&mut compact, cmp, sub + 2, &mut id);
                        blas.free(c, o, pre, sub + 2);
                        live.push(LiveSlice { arena: 2, chunk: cc, off: co, size: cmp, district: d });
                    } else {
                        // Non-shrinking static stayed pinned in `blas` forever!
                        live.push(LiveSlice { arena: 0, chunk: c, off: o, size: pre, district: d });
                    }
                }
                if let Some(&dsz) = dw.dynamic_builds.get(i) {
                    let (c, o) = alloc_from(&mut blas, dsz, sub, &mut id);
                    live.push(LiveSlice { arena: 0, chunk: c, off: o, size: dsz, district: d });
                }
            }
            // Driving away from district `d - 2`: evict ~80% of old district's BLASes (keeping 20% distant landmarks).
            if d >= 2 {
                let evict_d = d - 2;
                let mut k = 0usize;
                live.retain(|s| {
                    if s.district == evict_d {
                        k += 1;
                        if !k.is_multiple_of(5) {
                            if s.arena == 2 {
                                compact.free(s.chunk, s.off, s.size, sub + 1);
                            } else {
                                blas.free(s.chunk, s.off, s.size, sub + 1);
                            }
                            return false;
                        }
                    }
                    true
                });
                sub += 4;
                let _ = blas.reclaim_ready(sub, 0);
                let _ = compact.reclaim_ready(sub, 0);
            }
        }
        sub += 10;
        let _ = blas.reclaim_ready(sub, 0);
        let _ = compact.reclaim_ready(sub, 0);
        let live_bytes: u64 = live.iter().map(|s| s.size).sum();
        let chunks = blas.live_chunks + compact.live_chunks;
        (live_bytes >> 20, (chunks * (16 << 20)) >> 20, chunks)
    };

    // --- Wave 23: 3-class 8 MiB (pure ephemeral staging + update + compact) + sparse-chunk evacuation ---
    let (opt_live_mb, opt_arena_mb, opt_chunks) = {
        let mut staging = ArenaPacker::<u64>::new(BLAS_ARENA_BYTES);
        let mut update = ArenaPacker::<u64>::new(BLAS_ARENA_BYTES);
        let mut compact = ArenaPacker::<u64>::new(BLAS_ARENA_BYTES);
        let mut live: Vec<LiveSlice> = Vec::new();
        let mut id = 0u64;
        let mut sub = 1u64;
        let min_sparse = BLAS_ARENA_BYTES / 2;
        for (d, dw) in districts.iter().enumerate() {
            let n = dw.static_builds.len().max(dw.dynamic_builds.len());
            for i in 0..n {
                sub += 1;
                if let Some(&(pre, cmp, shrinks)) = dw.static_builds.get(i) {
                    let (c, o) = alloc_from(&mut staging, pre, sub, &mut id);
                    // Both shrinking (COMPACT) and non-shrinking (CLONE) promote out of `staging` into `compact`!
                    let target_sz = if shrinks { cmp } else { pre };
                    let (cc, co) = alloc_from(&mut compact, target_sz, sub + 2, &mut id);
                    staging.free(c, o, pre, sub + 2);
                    live.push(LiveSlice { arena: 2, chunk: cc, off: co, size: target_sz, district: d });
                }
                if let Some(&dsz) = dw.dynamic_builds.get(i) {
                    let (c, o) = alloc_from(&mut update, dsz, sub, &mut id);
                    live.push(LiveSlice { arena: 1, chunk: c, off: o, size: dsz, district: d });
                }
            }
            if d >= 2 {
                let evict_d = d - 2;
                let mut k = 0usize;
                live.retain(|s| {
                    if s.district == evict_d {
                        k += 1;
                        if !k.is_multiple_of(5) {
                            if s.arena == 2 {
                                compact.free(s.chunk, s.off, s.size, sub + 1);
                            } else {
                                update.free(s.chunk, s.off, s.size, sub + 1);
                            }
                            return false;
                        }
                    }
                    true
                });
                sub += 4;
                let _ = staging.reclaim_ready(sub, 0);
                let _ = update.reclaim_ready(sub, 0);
                let _ = compact.reclaim_ready(sub, 0);
                // Run incremental sparse-chunk evacuation on `compact` and `update` (up to 48 steps).
                for _ in 0..48 {
                    let mut did_any = false;
                    if let Some(vc) = compact.pick_draining_chunk(min_sparse) {
                        for s in live.iter_mut().filter(|s| s.arena == 2 && s.chunk == vc) {
                            let (nc, no) = alloc_from(&mut compact, s.size, sub, &mut id);
                            compact.free(s.chunk, s.off, s.size, sub + 1);
                            s.chunk = nc;
                            s.off = no;
                        }
                        sub += 2;
                        let _ = compact.reclaim_ready(sub, 0);
                        did_any = true;
                    }
                    if let Some(vu) = update.pick_draining_chunk(min_sparse) {
                        for s in live.iter_mut().filter(|s| s.arena == 1 && s.chunk == vu) {
                            let (nc, no) = alloc_from(&mut update, s.size, sub, &mut id);
                            update.free(s.chunk, s.off, s.size, sub + 1);
                            s.chunk = nc;
                            s.off = no;
                        }
                        sub += 2;
                        let _ = update.reclaim_ready(sub, 0);
                        did_any = true;
                    }
                    if !did_any {
                        break;
                    }
                }
            }
        }
        sub += 10;
        let _ = staging.reclaim_ready(sub, 0);
        let _ = update.reclaim_ready(sub, 0);
        let _ = compact.reclaim_ready(sub, 0);
        let live_bytes: u64 = live.iter().map(|s| s.size).sum();
        let chunks = staging.live_chunks + update.live_chunks + compact.live_chunks;
        assert_eq!(
            staging.live_chunks, 0,
            "pure ephemeral staging arena must drain completely after promotions"
        );
        (live_bytes >> 20, (chunks * BLAS_ARENA_BYTES) >> 20, chunks)
    };

    assert_eq!(base_live_mb, opt_live_mb, "identical live BVH payload");
    let base_hole_mb = base_arena_mb.saturating_sub(base_live_mb);
    let opt_hole_mb = opt_arena_mb.saturating_sub(opt_live_mb);
    let base_frag_pct = (base_hole_mb as f64 / base_arena_mb.max(1) as f64) * 100.0;
    let opt_frag_pct = (opt_hole_mb as f64 / opt_arena_mb.max(1) as f64) * 100.0;
    let saved_mb = base_arena_mb.saturating_sub(opt_arena_mb);
    eprintln!(
        "[SIM-HWRT] live={opt_live_mb} MiB | Wave22(2-class 16MiB): {base_arena_mb} MiB ({base_chunks}ch, hole={base_hole_mb} MiB, frag={base_frag_pct:.1}%) -> Wave23(3-class 8MiB+defrag): {opt_arena_mb} MiB ({opt_chunks}ch, hole={opt_hole_mb} MiB, frag={opt_frag_pct:.1}%) | SAVED={saved_mb} MiB"
    );
    assert!(
        opt_arena_mb + 128 < base_arena_mb,
        "Wave 23 3-class 8 MiB + defrag must save >128 MiB vs Wave 22 (saved {saved_mb} MiB)"
    );
    assert!(
        opt_frag_pct < 12.0,
        "Wave 23 arena fragmentation must stay below 12% (got {opt_frag_pct:.1}%)"
    );
}

/// Live-GPU verification (no `dxcompiler.dll` needed): builds two real DXR 1.1
/// BLASes in `Staging`, clones both into the same `COMPACT_ARENA` chunk via
/// `COPY_MODE_CLONE`, emits a deduplicated `COPY_AS -> SYNC_AS_READ` Enhanced
/// Buffer Barrier, closes and executes with zero D3D12 Debug Layer errors.
#[cfg(windows)]
#[test]
fn hwrt_clone_and_defrag_enhanced_barrier_closes_cleanly_under_debug_layer() {
    let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(host) = hardware_test_host() else { return };
    let mgr = manager().expect("HwRtManager init");
    let verts: [[f32; 3]; 3] = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
    let geom = D3D12_RAYTRACING_GEOMETRY_DESC {
        Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
        Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE,
        Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
            Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                Transform3x4: 0,
                IndexFormat: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
                VertexFormat: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32G32B32_FLOAT,
                IndexCount: 0,
                VertexCount: 3,
                IndexBuffer: 0,
                VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                    StartAddress: 0,
                    StrideInBytes: 12,
                },
            },
        },
    };
    let vb = {
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: 256,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut r: Option<ID3D12Resource> = None;
        // SAFETY: valid upload buffer creation and memcpy of 3 vertices.
        unsafe {
            host.device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_GENERIC_READ, None, &mut r)
                .expect("vb");
            let r = r.unwrap();
            let mut ptr = std::ptr::null_mut();
            r.Map(0, None, Some(&mut ptr)).expect("map vb");
            std::ptr::copy_nonoverlapping(verts.as_ptr().cast::<u8>(), ptr.cast::<u8>(), size_of_val(&verts));
            r.Unmap(0, None);
            r
        }
    };
    let mut g = geom;
    // SAFETY: live upload buffer and triangle geometry desc.
    unsafe { g.Anonymous.Triangles.VertexBuffer.StartAddress = vb.GetGPUVirtualAddress() };
    let build_flags = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE
        | D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION;
    let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
        Flags: build_flags,
        NumDescs: 1,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
            pGeometryDescs: &g,
        },
    };
    let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: valid DXR prebuild query.
    unsafe { mgr.device5.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
    let need = info.ResultDataMaxSizeInBytes.max(256).next_multiple_of(256);

    let src1 = mgr
        .alloc_fresh_blas_inner(0xBEEF_1001, need, false, build_flags.0, 0, Vec::new(), 1, false, false)
        .expect("src1");
    let src2 = mgr
        .alloc_fresh_blas_inner(0xBEEF_1002, need, false, build_flags.0, 0, Vec::new(), 1, false, false)
        .expect("src2");
    let dst1 = mgr
        .alloc_fresh_blas_inner(0xBEEF_1001, need, false, D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0, 0, Vec::new(), 1, true, false)
        .expect("dst1");
    let dst2 = mgr
        .alloc_fresh_blas_inner(0xBEEF_1002, need, false, D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0, 0, Vec::new(), 1, true, false)
        .expect("dst2");
    assert_eq!(dst1.buffer.as_raw(), dst2.buffer.as_raw(), "both destinations should share one COMPACT_ARENA chunk");

    let list = host.new_list().expect("list");
    let scratch = mgr.ensure_scratch(&list, info.ScratchDataSizeInBytes.max(256)).expect("scratch");
    let list4: ID3D12GraphicsCommandList4 = list.list.cast().expect("list4");
    list.keep(&vb);
    list.keep(&src1.buffer);
    list.keep(&src2.buffer);
    list.keep(&dst1.buffer);
    list.keep(&dst2.buffer);
    // SAFETY: open list4, valid AS/scratch/VB resources kept alive on `list`.
    unsafe {
        let scratch_va = scratch.GetGPUVirtualAddress();
        for src in [&src1, &src2] {
            list4.BuildRaytracingAccelerationStructure(
                &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                    DestAccelerationStructureData: src.gpu_va,
                    Inputs: inputs,
                    SourceAccelerationStructureData: 0,
                    ScratchAccelerationStructureData: scratch_va,
                },
                None,
            );
            let uav = D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, ..Default::default() };
            list4.ResourceBarrier(&[uav]);
        }
        list4.CopyRaytracingAccelerationStructure(
            dst1.gpu_va,
            src1.gpu_va,
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_CLONE,
        );
        list4.CopyRaytracingAccelerationStructure(
            dst2.gpu_va,
            src2.gpu_va,
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_CLONE,
        );
    }
    let mut new_bufs = Vec::new();
    for b in [&dst1.buffer, &dst2.buffer] {
        if !new_bufs.iter().any(|x: &ID3D12Resource| x.as_raw() == b.as_raw()) {
            new_bufs.push(b.clone());
        }
    }
    assert_eq!(new_bufs.len(), 1, "must deduplicate shared arena buffer barrier");
    if let Some(list7) = mgr.enhanced_list7(&list) {
        // SAFETY: deduplicated live buffer barrier.
        unsafe {
            let barriers: Vec<_> = new_bufs
                .iter()
                .map(|buf| {
                    buf_barrier(
                        buf,
                        D3D12_BARRIER_SYNC_COPY_RAYTRACING_ACCELERATION_STRUCTURE,
                        SYNC_AS_READ,
                        D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE,
                        D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ,
                    )
                })
                .collect();
            emit_buffer_barriers(&list7, &barriers);
        }
    }
    list.close();
    host.execute(&[&list]);
    assert_eq!(host.log_messages(), None, "D3D12 Debug Layer error on CLONE + deduplicated Enhanced Barrier");
}

#[test]
fn blackwell_adapter_detector_and_compaction_gate() {
    assert!(is_blackwell_adapter(0x10DE, "NVIDIA GeForce RTX 5090"));
    assert!(is_blackwell_adapter(0x10DE, "NVIDIA GeForce RTX 5090D"));
    assert!(is_blackwell_adapter(0x10DE, "NVIDIA GeForce RTX 5070Ti"));
    assert!(is_blackwell_adapter(0x10DE, "NVIDIA RTX PRO 6000 Blackwell"));
    assert!(!is_blackwell_adapter(0x10DE, "NVIDIA GeForce RTX 4090 D"));
    assert!(!is_blackwell_adapter(0x10DE, "NVIDIA GeForce RTX 4090"));
    assert!(!is_blackwell_adapter(0x10DE, "NVIDIA RTX 5000 Ada Generation"));
    assert!(!is_blackwell_adapter(0x10DE, "NVIDIA Quadro RTX 5000"));
    assert!(!is_blackwell_adapter(0x1002, "AMD Radeon RX 5090"));

    assert!(compact_enabled_for(None, false));
    assert!(!compact_enabled_for(None, true));
    assert!(compact_enabled_for(Some("1"), true));
    assert!(!compact_enabled_for(Some("0"), false));
}

#[test]
fn outside_guard_rejects_addresses_outside_backing_buffer() {
    let mut out = Outside::default();
    assert!(out.look(0x1000, 0x200, (0x1000, 0x2000)));
    assert!(out.look(0x1e00, 0x200, (0x1000, 0x2000)));
    assert_eq!(out.count, 0);

    assert!(!out.look(0x0f00, 0x200, (0x1000, 0x2000)));
    assert!(!out.look(0x1f00, 0x200, (0x1000, 0x2000)));
    assert!(!out.look(0x2000, 0x100, (0x1000, 0x2000)));
    assert!(!out.look(u64::MAX - 0x10, 0x100, (0x1000, u64::MAX)));
    assert_eq!(out.count, 4);
    assert_eq!(out.first, 0x0f00);
}

#[test]
fn awaited_matches_publish_only_in_same_live_submission() {
    let mut vas = vec![0x1000, 0x2000];
    // Partial publish in same submission patches and keeps remaining VA.
    assert_eq!(awaited_matches_publish(10, 10, true, &mut vas, &[0x1000]), (true, true));
    assert_eq!(vas, vec![0x2000]);
    // Final publish patches and removes completed entry.
    assert_eq!(awaited_matches_publish(10, 10, true, &mut vas, &[0x2000]), (true, false));
    assert!(vas.is_empty());

    // Different submission or dead list expires immediately without patching.
    let mut stale = vec![0x3000];
    assert_eq!(awaited_matches_publish(10, 11, true, &mut stale, &[0x3000]), (false, false));
    let mut dead = vec![0x4000];
    assert_eq!(awaited_matches_publish(10, 10, false, &mut dead, &[0x4000]), (false, false));
}
