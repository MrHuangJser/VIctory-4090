use super::*;

#[test]
fn pagefile_entries_say_their_volume_and_largest_size() {
    let f = parse_pagefile(r"?:\pagefile.sys", "C:").unwrap();
    assert_eq!((f.root.as_str(), f.max_mb), (r"C:\", None));
    let f = parse_pagefile(r"d:\pagefile.sys 0 0", "C:").unwrap();
    assert_eq!((f.root.as_str(), f.max_mb), (r"D:\", None));
    let f = parse_pagefile(r"C:\pagefile.sys 16384 49152", "C:").unwrap();
    assert_eq!((f.root.as_str(), f.max_mb), (r"C:\", Some(49152)));
    assert!(parse_pagefile("", "C:").is_none());
}

#[test]
fn bake_and_lookahead_leave_room_for_live_game_allocations() {
    for (commit, bake, lookahead, growth) in [
        (128 * MIB, false, false, false),
        (256 * MIB, true, false, false),
        (512 * MIB, true, true, false),
        (768 * MIB, true, true, false),
        (1024 * MIB, true, true, true),
    ] {
        assert_eq!(has_upload_reserve(commit, true), bake);
        assert_eq!(has_upload_reserve(commit, false), lookahead);
        assert_eq!(has_growth_reserve(commit, false), growth);
    }
}

#[test]
fn a_budget_of_a_16_gb_pc_is_small_and_one_of_32_is_not() {
    assert!(small_budget(7224 * MIB));
    assert!(!small_budget(16 * GIB));
    assert!(!small_budget(0), "no answer is not a small budget");
}

#[test]
fn either_constraint_enters_pressure_and_both_must_recover() {
    assert!(next_pressure(false, 12 * GIB, 4 * GIB));
    assert!(next_pressure(false, 3 * GIB, 16 * GIB));
    assert!(next_pressure(true, 4 * GIB, 7 * GIB));
    assert!(next_pressure(true, 6 * GIB, 5 * GIB));
    assert!(!next_pressure(true, 5 * GIB, 6 * GIB));
    assert!(!next_pressure(false, 4 * GIB, 5 * GIB));
}

#[test]
fn prefetch_respects_existing_budgets_and_resumes_after_recovery() {
    assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB), 64 << 20);
    assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB - 1), 512 << 20);
    assert_eq!(prefetch_limit(512 << 20, false, false, false, 2 * GIB), 512 << 20);
    assert_eq!(prefetch_limit(0, true, true, false, 0), 0);
    assert_eq!(prefetch_limit(8 << 20, true, true, false, 0), 8 << 20);
    assert_eq!(prefetch_limit(512 << 20, true, false, false, 0), 64 << 20);
    assert_eq!(prefetch_limit(512 << 20, true, true, false, 0), 16 << 20);
    assert_eq!(prefetch_limit(192 << 20, false, false, false, 0), 192 << 20);
}

#[test]
fn host_texture_idle_follows_host_commit_not_only_the_card() {
    assert_eq!(host_texture_idle_for(20 * GIB, 64 * GIB), None);
    assert_eq!(host_texture_idle_for(16 * GIB, 64 * GIB), None);
    assert_eq!(host_texture_idle_for(15 * GIB, 64 * GIB), Some(5_000));
    assert_eq!(host_texture_idle_for(8 * GIB, 64 * GIB), Some(5_000));
    assert_eq!(host_texture_idle_for(7 * GIB, 64 * GIB), Some(1_000));
    assert_eq!(host_texture_idle_for(9 * GIB, 32 * GIB), None);
    assert_eq!(host_texture_idle_for(7 * GIB, 32 * GIB), Some(1_000));
    assert_eq!(host_texture_idle_for(GIB, 0), None);
}

#[test]
fn a_scaled_default_takes_the_switch_and_falls_back_by_host_size() {
    // An explicit value decides on any host, 0 included.
    assert_eq!(scaled_default_with(true, Some(0), 128, 1024), 0);
    assert_eq!(scaled_default_with(false, Some(7), 128, 1024), 7);
    // Unset: the small host's value under 24 GiB of RAM, the large one's on
    // bigger machines.
    assert_eq!(scaled_default_with(true, None, 128, 1024), 128);
    assert_eq!(scaled_default_with(false, None, 128, 1024), 1024);
}

#[test]
fn residency_priority_ordering_stays_within_d3d12_guaranteed_range() {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_RESIDENCY_PRIORITY_HIGH, D3D12_RESIDENCY_PRIORITY_LOW,
        D3D12_RESIDENCY_PRIORITY_MAXIMUM, D3D12_RESIDENCY_PRIORITY_MINIMUM,
        D3D12_RESIDENCY_PRIORITY_NORMAL,
    };
    let min = D3D12_RESIDENCY_PRIORITY_MINIMUM.0 as u32;
    let low = Priority::Low.raw().0 as u32;
    let normal = D3D12_RESIDENCY_PRIORITY_NORMAL.0 as u32;
    let elevated = Priority::Elevated.raw().0 as u32;
    let critical = Priority::Critical.raw().0 as u32;
    let max = D3D12_RESIDENCY_PRIORITY_MAXIMUM.0 as u32;
    assert_eq!(low, D3D12_RESIDENCY_PRIORITY_LOW.0 as u32);
    assert_eq!(critical, D3D12_RESIDENCY_PRIORITY_HIGH.0 as u32);
    assert!(min < low && low < normal && normal < elevated && elevated < critical && critical < max);
}

#[test]
fn residency_texture_flags_classify_targets_uavs_and_read_only() {
    assert_eq!(for_texture_flags(0), None);
    assert_eq!(for_texture_flags(0x8), None);
    assert_eq!(for_texture_flags(0x1), Some(Priority::Critical));
    assert_eq!(for_texture_flags(0x2), Some(Priority::Critical));
    assert_eq!(for_texture_flags(0x1 | 0x4), Some(Priority::Critical));
    assert_eq!(for_texture_flags(0x4), Some(Priority::Elevated));
}

#[test]
fn residency_set_resource_and_heap_succeed_on_host_device() {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
    let Some(host) = crate::host::host() else { return };
    let before = priority_counts();
    let heap_desc = D3D12_HEAP_DESC {
        SizeInBytes: 64 << 10,
        Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain heap creation on live device.
    unsafe { host.device.CreateHeap(&heap_desc, &mut heap) }.expect("CreateHeap");
    set_heap(&host.device, heap.as_ref().unwrap(), Priority::Critical);

    let buf_desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: 4096,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
        ..Default::default()
    };
    let mut up: Option<ID3D12Resource> = None;
    // SAFETY: plain upload buffer creation on live device.
    unsafe {
        host.device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() },
            D3D12_HEAP_FLAG_NONE,
            &buf_desc,
            D3D12_RESOURCE_STATE_GENERIC_READ,
            None,
            &mut up,
        )
    }
    .expect("CreateCommittedResource");
    set_resource(&host.device, up.as_ref().unwrap(), Priority::Low);
    let after = priority_counts();
    assert!(after[0] > before[0], "Critical heap priority should succeed");
    assert!(after[2] > before[2], "Low upload resource priority should succeed");
    assert_eq!(after[3], before[3], "no SetResidencyPriority errors expected");
}


#[test]
fn failed_queue_wait_keeps_fallback_and_only_deduplicates_success() {
    let mut waited = Vec::new();
    let mut fallback = Vec::new();
    let mut submit = |key, result| wait_once(&mut waited, key, &42u32, 7, &mut fallback, || result);
    assert_eq!(submit(1, Err(-1)), Err(-1));
    assert_eq!(submit(1, Ok(())), Ok(true));
    assert_eq!(submit(1, Err(-2)), Ok(false));
    assert_eq!(submit(2, Ok(())), Ok(true));
    assert_eq!(waited, [1, 2]);
    assert_eq!(fallback, [(42u32, 7)]);
}

#[test]
fn format_26_writable_texture_elevates_to_critical_priority() {
    assert_eq!(for_texture_flags_and_format(0, 26), None);
    assert_eq!(for_texture_flags_and_format(0x4, 28), Some(Priority::Elevated));
    assert_eq!(for_texture_flags_and_format(0x4, 26), Some(Priority::Critical));
    assert_eq!(for_texture_flags_and_format(0x1, 26), Some(Priority::Critical));
}

#[test]
fn settle_raw_zero_and_empty_pending_fast_paths_do_not_block() {
    settle_raw(0);
    settle_raw(0xdead_beef);
}
