use super::*;
use crate::object::slot;

/// Every slot the device fills sits where the console's `ID3D12Device11`
/// puts the method it answers, named here by that
/// method's name. The two deserialize slots are generic functions,
/// whose address need not be unique, so they are called instead: both
/// fail and leave no pipeline.
#[test]
fn device_slots_are_where_the_console_puts_them() {
    let at = |offset: usize| FUNCTIONS.0[offset / 8];
    #[rustfmt::skip]
    let slots = [
        (0x0, query_interface as *const (), "QueryInterface"),
        (0x8, object::add_ref as *const (), "AddRef"),
        (0x38, node_count as *const (), "GetNodeCount"),
        (0x40, queue::create as *const (), "CreateCommandQueue"),
        (0x48, list::create_allocator as *const (), "CreateCommandAllocator"),
        (0x50, pipeline::create_graphics as *const (), "CreateGraphicsPipelineState"),
        (0x58, pipeline::create_compute as *const (), "CreateComputePipelineState"),
        (0x60, list::create_list as *const (), "CreateCommandList"),
        (0x68, check_feature_support as *const (), "CheckFeatureSupport"),
        (0x70, descriptor::create_heap as *const (), "CreateDescriptorHeap"),
        (0x78, descriptor::increment_size as *const (), "GetDescriptorHandleIncrementSize"),
        (0x80, root::create as *const (), "CreateRootSignature"),
        (0x88, descriptor::create_cbv as *const (), "CreateConstantBufferView"),
        (0x90, descriptor::create_srv as *const (), "CreateShaderResourceView"),
        (0x98, descriptor::create_uav as *const (), "CreateUnorderedAccessView"),
        (0xa0, descriptor::create_rtv as *const (), "CreateRenderTargetView"),
        (0xa8, descriptor::create_dsv as *const (), "CreateDepthStencilView"),
        (0xb0, descriptor::create_sampler as *const (), "CreateSampler"),
        (0xb8, descriptor::copy as *const (), "CopyDescriptors"),
        (0xc0, descriptor::copy_simple as *const (), "CopyDescriptorsSimple"),
        (0xc8, resource::allocation_info as *const (), "GetResourceAllocationInfo"),
        (0xd0, resource::custom_heap_properties as *const (), "GetCustomHeapProperties"),
        (0xd8, resource::create_committed as *const (), "CreateCommittedResource"),
        (0xe0, resource::create_heap as *const (), "CreateHeap"),
        (0xe8, resource::create_placed as *const (), "CreatePlacedResource"),
        (0x120, fence::create as *const (), "CreateFence"),
        (0x128, removed_reason as *const (), "GetDeviceRemovedReason"),
        (0x130, resource::copyable_footprints as *const (), "GetCopyableFootprints"),
        (0x138, query::create as *const (), "CreateQueryHeap"),
        (0x148, signature::create as *const (), "CreateCommandSignature"),
        (0x180, queue::create_x as *const (), "CreateCommandQueueX"),
        (0x1e8, descriptor::create_sampler_x as *const (), "CreateSamplerX"),
        (0x1f0, pipeline::create_compute_x as *const (), "CreateComputePipelineStateX"),
        (0x228, object::ignore as *const (), "SetDebugErrorFilterX"),
        (0x230, descriptor::create_placed_srv as *const (), "CreatePlacedRawShaderResourceViewX"),
        (0x238, descriptor::create_placed_uav as *const (), "CreatePlacedRawUnorderedAccessViewX"),
        (0x248, list::create_list_x as *const (), "CreateCommandListX"),
        (0x250, resource::register_page_pool as *const (), "RegisterPagePoolX"),
        (0x258, resource::unregister_page_pool as *const (), "UnregisterPagePoolX"),
        (0x260, resource::create_committed as *const (), "CreateCommittedResourceX"),
        (0x270, frame::set_interval as *const (), "SetFrameIntervalX"),
        (0x278, frame::schedule as *const (), "ScheduleFrameEventX"),
        (0x280, frame::wait as *const (), "WaitFrameEventX"),
        (0x288, frame::statistics as *const (), "GetFrameStatisticsX"),
        (0x2b0, pipeline::create_stream as *const (), "CreatePipelineState"),
        (0x360, resource::allocation_info2 as *const (), "GetResourceAllocationInfo2"),
        (0x3f8, resource::create_committed3 as *const (), "CreateCommittedResource3"),
        (0x428, resource::create_at_address as *const (), "CreatePlacedResourceX1"),
    ];
    for (offset, method, name) in slots {
        assert_eq!(at(offset), method, "{name} at {offset:#x}");
    }
    type Deserialize = extern "system" fn(This, *const u8, *const Iid, *mut This) -> HRESULT;
    for (offset, name, refused) in [
        (0x1c8, "DeserializeGraphicsPipelineStateX", E_NOTIMPL),
        // Refused as unloaded while `VICTORY_DESERIALIZE_COMPUTE` is off (the default).
        (0x218, "DeserializeComputePipelineStateX", E_NOTIMPL),
    ] {
        // SAFETY: both slots take (device, description, iid, out).
        let f: Deserialize = unsafe { std::mem::transmute(at(offset)) };
        let mut out = std::ptr::dangling::<Object>();
        assert_eq!(
            f(std::ptr::null(), std::ptr::null(), &IID, &mut out),
            refused,
            "{name}"
        );
        assert!(out.is_null(), "{name} leaves no pipeline");
    }
}

fn create_as(iid: &Iid) -> (HRESULT, This) {
    let version = CHECKED_VERSION;
    let mut device = std::ptr::null();
    let hr = create(std::ptr::null(), &version, iid, &mut device);
    (hr, device)
}

#[test]
fn creation_hands_out_the_device() {
    let (hr, device) = create_as(&IID);
    assert_eq!(hr, S_OK);
    assert_eq!(device, super::device());
    // The title tests byte 0x18 before inlining a device call.
    // SAFETY: the device is 0x58 bytes.
    assert_ne!(unsafe { device.cast::<u8>().add(0x18).read() }, 0);
    assert_eq!(create_as(&[0; 16]).0, E_NOINTERFACE);
    assert_eq!(
        slot::<extern "system" fn(This) -> u32>(device, 0x38)(device),
        1
    );
    let missing = slot::<extern "system" fn() -> HRESULT>(device, 0xf0);
    assert_eq!(missing(), E_NOTIMPL);
}

#[test]
fn newer_device_levels_are_the_same_device() {
    // ID3D12Device11, as the title asks for it.
    let (hr, device) = create_as(&LEVEL_IIDS[DEVICE11]);
    assert_eq!((hr, device), (S_OK, super::device()));
    let mut same = std::ptr::null();
    assert_eq!(query_interface(device, &LEVEL_IIDS[4], &mut same), S_OK);
    assert_eq!(same, device);
    // ID3D12Device9 and 10, which Device11 derives from.
    for level in [8, 9] {
        let mut same = std::ptr::null();
        assert_eq!(query_interface(device, &LEVEL_IIDS[level], &mut same), S_OK);
        assert_eq!(same, device);
    }
    // A Device8 method we have not written fails without crashing.
    let missing = slot::<extern "system" fn() -> HRESULT>(device, 0x3a0);
    assert_eq!(missing(), E_NOTIMPL);
}

/// A title whose runtime stub is the title's build or newer (such as
/// 26100.9661) gets the newer layouts whatever interface it creates the
/// device as; an older or unknown stub only as `ID3D12Device11`.
#[test]
fn the_layouts_follow_the_runtime_build() {
    let stub_build = (26100 << 32) | 9661;
    assert!(layout_is_newer(&IID, stub_build));
    assert!(layout_is_newer(&LEVEL_IIDS[3], NEWER_LAYOUT_BUILD));
    assert!(!layout_is_newer(&IID, NEWER_LAYOUT_BUILD - 1));
    assert!(!layout_is_newer(&IID, 0));
    assert!(layout_is_newer(&LEVEL_IIDS[DEVICE11], 0));
    assert!(!layout_is_newer(&LEVEL_IIDS[DEVICE11 - 1], 0));
}

/// `D3D12CreateDevice` hands out the one device for levels up to 12_2.
#[test]
fn creation_by_feature_level() {
    let mut device = std::ptr::null();
    assert_eq!(create_with_level(std::ptr::null(), 0xc000, &IID, &mut device), S_OK);
    assert_eq!(device, super::device());
    let mut none = std::ptr::null();
    assert_eq!(create_with_level(std::ptr::null(), 0xc300, &IID, &mut none), UNSUPPORTED);
    assert!(none.is_null());
}

/// A device child, and the DXGI device, hand out the device as any
/// interface the device itself answers to.
#[test]
fn the_device_is_found_at_every_level_through_others() {
    type Get = extern "system" fn(This, *const Iid, *mut This) -> HRESULT;
    let fence_iid = &crate::fence::FENCE_IIDS[0];
    let mut fence = std::ptr::null();
    assert_eq!(
        crate::fence::create(std::ptr::null(), 0, 0, fence_iid, &mut fence),
        S_OK
    );
    let get_device = slot::<Get>(fence, 0x38);
    let dxgi = dxgi::device();
    let query = slot::<Get>(dxgi, 0);
    for iid in std::iter::once(&IID).chain(&LEVEL_IIDS) {
        let mut found = std::ptr::null();
        assert_eq!(get_device(fence, iid, &mut found), S_OK, "{iid:02x?}");
        assert_eq!(found, device());
        let mut found = std::ptr::null();
        assert_eq!(query(dxgi, iid, &mut found), S_OK, "{iid:02x?}");
        assert_eq!(found, device());
    }
    // What the device is not, it is not through them either.
    let mut found = device();
    assert_eq!(get_device(fence, fence_iid, &mut found), E_NOINTERFACE);
    assert!(found.is_null());
    slot::<extern "system" fn(This) -> u32>(fence, 0x10)(fence);
}

/// The host's: a fence's `GetDevice` for `ID3D12Device5`.
#[cfg(windows)]
#[test]
fn the_hosts_children_hand_out_newer_device_levels() {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_FENCE_FLAG_NONE, ID3D12Device5, ID3D12Fence,
    };
    let Some(host) = crate::host::host() else {
        return; // no host GPU here
    };
    // SAFETY: plain calls on the host device and its fence.
    unsafe {
        let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let mut device: Option<ID3D12Device5> = None;
        assert!(fence.GetDevice(&mut device).is_ok());
        assert!(device.is_some());
    }
}

#[test]
fn virtual_memory_configuration_reports_user_space() {
    let mut config = VirtualMemory {
        flags: 0,
        page_table_pages: 7,
        preserved_bytes: 0,
        lowest: 0,
        highest: 0,
    };
    assert_eq!(configure_virtual_memory(&mut config), S_OK);
    assert!(0 < config.lowest && config.lowest < config.highest);
    let heap = Box::new(0u8);
    assert!((config.lowest..=config.highest).contains(&(&raw const *heap as u64)));
    assert_eq!(configure_virtual_memory(std::ptr::null_mut()), E_INVALIDARG);
}

/// A cached pipeline is refused with `out` cleared, and its description
/// is read as the console lays it out.
#[cfg(windows)]
#[test]
fn deserialized_pipelines_are_refused_and_their_parts_named() {
    let packet = [0x11u32, 0x22];
    let meta = [0x403u32];
    let code = [0xbf81_0000u32; 3];
    let words: [u64; 9] = [
        0x1234,
        packet.as_ptr() as u64,
        8,
        meta.as_ptr() as u64,
        4,
        code.as_ptr() as u64,
        12,
        0,
        0,
    ];
    let parts = deserialize_parts(words.as_ptr().cast(), 1);
    assert!(parts.starts_with("root signature 0x1234; packet 8 B Some([11, 22]); metadata 4 B Some([403])"), "{parts}");
    assert!(parts.contains("CS: code 12 B"), "{parts}");
    let mut out: This = 1usize as This;
    let deserialize = unknown_pipeline::<0x218>;
    assert_eq!(deserialize(std::ptr::null(), words.as_ptr().cast(), std::ptr::null(), &mut out), E_NOTIMPL);
    assert!(out.is_null());
    assert_eq!(deserialize_parts(std::ptr::null(), 7), "(the description is not readable)");
}

/// A dumped description keeps every part whole, once.
#[cfg(windows)]
#[test]
fn deserialize_descriptions_are_dumped_whole() {
    let (packet, meta, code, code_meta) = ([1u8; 388], [2u8; 188], [3u8; 512], [4u8; 208]);
    let mut words = vec![
        0x1234,
        packet.as_ptr() as u64,
        388,
        meta.as_ptr() as u64,
        188,
        code.as_ptr() as u64,
        512,
        code_meta.as_ptr() as u64,
        208,
    ];
    words.resize(5 + 4 * 7, 0);
    let dir = std::env::temp_dir().join(format!("victory-dump-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dump_description_dir(&dir, words.as_ptr().cast(), 7);
    dump_description_dir(&dir, words.as_ptr().cast(), 7);
    let folders: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(folders.len(), 1);
    let read = |name: &str| std::fs::read(folders[0].join(name)).unwrap();
    assert_eq!(read("packet"), packet);
    assert_eq!(read("metadata"), meta);
    assert_eq!(read("ps.code"), code);
    assert_eq!(read("ps.meta"), code_meta);
    assert!(!folders[0].join("vs.code").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The queries engines ask past the first five, answered as the console
/// does, at the sizes of the console's structures.
#[test]
fn more_feature_queries_are_answered_as_the_console() {
    type Check = extern "system" fn(This, u32, *mut c_void, u32) -> HRESULT;
    let device = device();
    let check = slot::<Check>(device, 0x68);
    let ask = |feature: u32, mut words: Vec<u32>| {
        let hr = check(device, feature, words.as_mut_ptr().cast(), (words.len() * 4) as u32);
        (hr, words)
    };
    // Shader model and root signature: the highest asked, capped.
    assert_eq!(ask(7, vec![0x68]), (S_OK, vec![0x67]));
    assert_eq!(ask(7, vec![0x65]), (S_OK, vec![0x65]));
    assert_eq!(ask(12, vec![3]), (S_OK, vec![2]));
    // Two planes for depth with stencil and NV12, one for colour.
    assert_eq!(ask(5, vec![45, 0]).1[1], 2);
    assert_eq!(ask(5, vec![103, 0]).1[1], 2);
    assert_eq!(ask(5, vec![28, 0]).1[1], 1);
    assert_eq!(ask(5, vec![0, 0]).0, E_INVALIDARG);
    // Wave sizes 32 to 64; unified memory on node 0 only.
    let (hr, options1) = ask(8, vec![0; 6]);
    assert_eq!((hr, &options1[..3]), (S_OK, &[1, 32, 64][..]));
    assert_eq!(ask(16, vec![0, 9, 9, 9, 9]), (S_OK, vec![0, 0, 1, 1, 1]));
    assert_eq!(ask(16, vec![1, 0, 0, 0, 0]).0, E_INVALIDARG);
    // Normal and high queue priorities.
    assert_eq!(ask(20, vec![0, 100, 0]).1[2], 1);
    assert_eq!(ask(20, vec![0, 10_000, 1]).1[2], 0);
    // Ray tracing 1.1, mesh shaders and sampler feedback, VRS tier 2.
    assert_eq!(ask(27, vec![0; 3]).1[2], 11);
    assert_eq!(ask(32, vec![0; 2]), (S_OK, vec![10, 100]));
    assert_eq!(ask(30, vec![0; 5]).1[2], 2);
    // The wrong size is refused; an unknown query is not implemented.
    assert_eq!(ask(8, vec![0; 5]).0, E_INVALIDARG);
    assert_eq!(ask(43, vec![0; 4]).0, E_NOTIMPL);
}

/// Format support is the host device's: a format it lacks fails with
/// nothing supported; without a host every use is claimed, as before.
#[test]
fn format_support_is_the_hosts() {
    let ask = |format: u32, host: HostFormatSupport| {
        let mut q = [format, 9, 9];
        let hr = format_support(&mut q, host);
        (hr, q[1], q[2])
    };
    let none: HostFormatSupport = |_| None;
    assert_eq!(ask(28, none), (S_OK, 0x7fff_ffff, 0xffff));
    let only_rgba8: HostFormatSupport = |f| Some((f == 28).then_some((0x4321, 0xc0)));
    assert_eq!(ask(28, only_rgba8), (S_OK, 0x4321, 0xc0));
    assert_eq!(ask(0x7777, only_rgba8), (E_FAIL, 0, 0));
    // 16-bit depth with stencil is asked as the 24-bit one.
    let d24s8: HostFormatSupport = |f| Some((f == 45).then_some((0x1_0000, 0)));
    assert_eq!(ask(118, d24s8), (S_OK, 0x1_0000, 0));
    // Formats PC does not have are not asked.
    let fail: HostFormatSupport = |_| Some(None);
    assert_eq!(ask(191, fail), (S_OK, 0x7fff_ffff, 0xffff));

    // The device's own answer, through its slot.
    type Check = extern "system" fn(This, u32, *mut c_void, u32) -> HRESULT;
    let device = device();
    let check = slot::<Check>(device, 0x68);
    let mut q = [28u32, 0, 0];
    let hr = check(device, 3, q.as_mut_ptr().cast(), 12);
    if host_format_support(28).is_none() {
        // No host GPU here.
        assert_eq!((hr, q[1], q[2]), (S_OK, 0x7fff_ffff, 0xffff));
        return;
    }
    // RGBA8: a 2D texture, a render target; an undefined format fails.
    assert_eq!(hr, S_OK);
    assert_eq!(q[1] & (0x20 | 0x4000), 0x20 | 0x4000, "{:#x}", q[1]);
    let mut q = [0x7777u32, 1, 1];
    assert_eq!(check(device, 3, q.as_mut_ptr().cast(), 12), E_FAIL);
    assert_eq!(q[1..], [0, 0]);
}

#[test]
fn feature_levels_pick_the_highest_supported() {
    type Check = extern "system" fn(This, u32, *mut c_void, u32) -> HRESULT;
    let device = device();
    let check = slot::<Check>(device, 0x68);
    let query = |levels: &[u32], size| {
        let mut query = FeatureLevels {
            count: levels.len() as u32,
            requested: levels.as_ptr(),
            highest: 0,
        };
        let hr = check(device, 2, (&raw mut query).cast(), size);
        (hr, query.highest)
    };
    let levels = [0xb000, 0xb100, 0xc000, 0xc100, 0xd000];
    assert_eq!(query(&levels, 0x18), (S_OK, 0xc100));
    assert_eq!(query(&levels, 0x10).0, E_INVALIDARG);
    assert_eq!(query(&levels[4..], 0x18).0, UNSUPPORTED);
}
