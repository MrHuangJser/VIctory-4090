use super::*;

/// The texels of a placed texture arrive by the copy queue, all levels of
/// them, and what waits for them is called then; a second asking finds the
/// first on its way, and a later one is the list's.
#[test]
fn a_placed_texture_is_filled_ahead_of_the_lists() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
    let Some(host) = crate::host::host() else { return };
    // 256x256 BC7, nine levels.
    let desc = [3u32, 0, 0, 0, 256, 0, 256, 0x9_0001, 98, 1, 0, 0x105, 0, 0];
    let whole = crate::resource::placed_bytes(&desc).unwrap() as usize;
    // SAFETY: memory of our own that stays.
    let at = unsafe { VirtualAlloc(std::ptr::null(), whole, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.cast::<u8>();
    // SAFETY: as above.
    unsafe { (0..whole).for_each(|i| at.add(i).write((i * 13 + i / 509) as u8)) };
    let texture = crate::resource::texture_at(at as u64, &desc).unwrap();
    crate::resource::want_level(texture, 0);
    let copy = crate::resource::host_copy(texture).unwrap();
    if !crate::pool::fresh(&copy.texture) {
        return;
    }
    assert!(!there(texture));
    let Some(Taken::New(job)) = claim(texture, 0, u64::MAX) else { panic!("not taken") };
    let (told, heard) = std::sync::mpsc::channel();
    let also = told.clone();
    let Some(Taken::Known(same)) = claim(texture, 0, u64::MAX) else { panic!("not known") };
    assert!(Arc::ptr_eq(&job, &same));
    let state = copy.clone();
    let (show, observed) = std::sync::mpsc::channel();
    job.then(move || {
        show.send(state.ahead.load(Ordering::Acquire)).unwrap();
        told.send(1).unwrap();
    });
    same.then(move || also.send(2).unwrap());
    send(&job);
    let wait = std::time::Duration::from_secs(20);
    assert_eq!((heard.recv_timeout(wait), heard.recv_timeout(wait)), (Ok(1), Ok(2)));
    assert_eq!(observed.recv_timeout(wait), Ok(PENDING), "completion must follow publication callbacks");
    wait_pending(&[texture]);
    assert!(there(texture) && claim(texture, 0, u64::MAX).is_none());
    // Level 0 as the card has it, and as the layout says.
    let layout = crate::resource::texture_memory(texture)
        .and_then(|(_, d)| crate::resource::texture_layout(&d).map(|t| t.planes[0].layout.clone()))
        .unwrap();
    let (pitch, rows) = (1024usize, 64usize);
    let mut expected = vec![0u8; pitch * rows];
    // SAFETY: the memory above.
    let tiled = unsafe { std::slice::from_raw_parts(at, whole) };
    layout.detile(tiled, 0, 0, &mut expected, pitch, pitch * rows).unwrap();
    let back = host.read_back_buffer((pitch * rows) as u64).unwrap();
    let list = host.new_list().unwrap();
    list.close();
    list.reset();
    let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
        Offset: 0,
        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(98),
            Width: 256,
            Height: 256,
            Depth: 1,
            RowPitch: pitch as u32,
        },
    };
    let to = D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(&back) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
    };
    let from = D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(&copy.texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
    };
    // SAFETY: an open list, live resources; the mapping spans the buffer.
    unsafe {
        list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
        list.close();
        host.execute(&[&list]);
        let mut data = std::ptr::null_mut();
        back.Map(0, None, Some(&mut data)).unwrap();
        let seen = std::slice::from_raw_parts(data.cast::<u8>(), pitch * rows);
        assert!(seen == expected.as_slice(), "level 0's blocks");
        back.Unmap(0, None);
    }
}

#[test]
fn drain_waits_until_then_callbacks_have_run() {
    use std::sync::atomic::AtomicBool;
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
    let Some(_host) = crate::host::host() else { return };
    let desc = [3u32, 0, 0, 0, 128, 0, 128, 0x8_0001, 98, 1, 0, 0x105, 0, 0];
    let whole = crate::resource::placed_bytes(&desc).unwrap() as usize;
    // SAFETY: memory of our own that stays for the test.
    let at = unsafe { VirtualAlloc(std::ptr::null(), whole, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.cast::<u8>();
    // SAFETY: as above.
    unsafe { std::ptr::write_bytes(at, 0x5a, whole) };
    let texture = crate::resource::texture_at(at as u64, &desc).unwrap();
    crate::resource::want_level(texture, 0);
    let copy = crate::resource::host_copy(texture).unwrap();
    if !crate::pool::fresh(&copy.texture) {
        return;
    }
    let Some(Taken::New(job)) = claim(texture, 0, u64::MAX) else { panic!("not taken") };
    let ran = Arc::new(AtomicBool::new(false));
    let flag = ran.clone();
    job.then(move || flag.store(true, std::sync::atomic::Ordering::Release));
    send(&job);
    assert!(drain() >= 1);
    assert!(ran.load(std::sync::atomic::Ordering::Acquire), "job.then callback must run before drain() returns");
    assert_eq!(drain(), 0);
}

#[test]
fn burst_in_flight_skips_trickle_coalescing_window() {
    // Steady trickling arrivals coalesce.
    assert!(!should_skip_coalesce(2, 128 << 10, 4, 0, 60_000));
    // Driving streaming bursts (>= 16 in flight) launch immediately.
    assert!(should_skip_coalesce(2, 128 << 10, 16, 0, 60_000));
    // Startup (< 45 s), active drain waiter, or full batch also skip sleep.
    assert!(should_skip_coalesce(1, 4 << 10, 1, 0, 10_000));
    assert!(should_skip_coalesce(1, 4 << 10, 1, 1, 60_000));
    assert!(should_skip_coalesce(BATCH.1, 4 << 10, 1, 0, 60_000));
    assert!(should_skip_coalesce(1, BATCH.0, 1, 0, 60_000));
}

#[test]
fn grown_mip_upgrade_takes_ahead_copy_queue_and_clears_grown_flag() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
    let Some(_host) = crate::host::host() else { return };
    let desc = [3u32, 0, 0, 0, 128, 0, 128, 0x8_0001, 98, 1, 0, 0x105, 0, 0];
    let whole = crate::resource::placed_bytes(&desc).unwrap() as usize;
    // SAFETY: memory of our own that stays for the test.
    let at = unsafe { VirtualAlloc(std::ptr::null(), whole, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.cast::<u8>();
    // SAFETY: as above.
    unsafe { std::ptr::write_bytes(at, 0x3c, whole) };
    let texture = crate::resource::texture_at(at as u64, &desc).unwrap();
    crate::resource::want_level(texture, 0);
    let copy = crate::resource::host_copy(texture).unwrap();
    if !crate::pool::fresh(&copy.texture) {
        return;
    }
    copy.grown.store(true, Relaxed);
    let Some(Taken::New(job)) = claim(texture, 0, u64::MAX) else {
        panic!("grown mip upgrade must be admitted to CopyQueue ahead uploads");
    };
    send(&job);
    let _ = drain();
    assert!(!copy.grown.load(Relaxed), "finish() must clear grown after CopyQueue completion");
    assert!(there(texture));
}

#[test]
fn pending_distinguishes_pending_from_done_none_and_listed() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
    let Some(_host) = crate::host::host() else { return };
    let desc = [3u32, 0, 0, 0, 128, 0, 128, 0x8_0001, 98, 1, 0, 0x105, 0, 0];
    let whole = crate::resource::placed_bytes(&desc).unwrap() as usize;
    // SAFETY: private allocation owned by this test.
    let at = unsafe { VirtualAlloc(std::ptr::null(), whole, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.cast::<u8>();
    // SAFETY: valid writable allocation.
    unsafe { std::ptr::write_bytes(at, 0x2d, whole) };
    let texture = crate::resource::texture_at(at as u64, &desc).unwrap();
    crate::resource::want_level(texture, 0);
    let copy = crate::resource::host_copy(texture).unwrap();
    if !crate::pool::fresh(&copy.texture) {
        return;
    }
    assert!(!pending(texture) && !there(texture));
    let Some(Taken::New(job)) = claim(texture, 0, u64::MAX) else { panic!("not taken") };
    assert!(pending(texture) && !there(texture), "PENDING must be true before send/finish");
    send(&job);
    assert_eq!(wait_pending(&[texture]), 1);
    assert!(!pending(texture) && there(texture), "DONE texture must NOT report pending()");
    assert_eq!(wait_pending(&[texture]), 0, "second wait_pending on DONE texture must be a 0-work no-op");
}

#[test]
fn copy_queue_bake_eligible_rejects_every_unsafe_state() {
    assert!(copy_queue_bake_eligible(0, 0, false, false, false, false, false, false));
    // Reject RT/DS/UAV flags (bits 0..=2).
    assert!(!copy_queue_bake_eligible(0x1, 0, false, false, false, false, false, false));
    assert!(!copy_queue_bake_eligible(0x2, 0, false, false, false, false, false, false));
    assert!(!copy_queue_bake_eligible(0x4, 0, false, false, false, false, false, false));
    // Reject non-COMMON state.
    assert!(!copy_queue_bake_eligible(0, 0x40, false, false, false, false, false, false));
    // Reject tiled, on_demand, movie_plane, aliased, host_wrote, begun_before.
    assert!(!copy_queue_bake_eligible(0, 0, true, false, false, false, false, false));
    assert!(!copy_queue_bake_eligible(0, 0, false, true, false, false, false, false));
    assert!(!copy_queue_bake_eligible(0, 0, false, false, true, false, false, false));
    assert!(!copy_queue_bake_eligible(0, 0, false, false, false, true, false, false));
    assert!(!copy_queue_bake_eligible(0, 0, false, false, false, false, true, false));
    assert!(!copy_queue_bake_eligible(0, 0, false, false, false, false, false, true));
}

#[test]
fn copy_bake_batch_uploads_placed_texture_on_copy_queue_without_direct_drain() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
    let Some(_host) = crate::host::host() else { return };
    let desc = [3u32, 0, 0, 0, 128, 0, 128, 0x8_0001, 98, 1, 0, 0x105, 0, 0];
    let whole = crate::resource::placed_bytes(&desc).unwrap() as usize;
    // SAFETY: private allocation owned by this test.
    let at = unsafe { VirtualAlloc(std::ptr::null(), whole, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.cast::<u8>();
    // SAFETY: valid writable allocation.
    unsafe { std::ptr::write_bytes(at, 0x7e, whole) };
    let texture = crate::resource::texture_at(at as u64, &desc).unwrap();
    crate::resource::want_level(texture, 0);
    let copy = crate::resource::host_copy(texture).unwrap();
    if crate::pool::begun_before(&copy.texture).is_some() {
        return;
    }
    let done = copy_bake_batch(&[(texture, 0)]).expect("copy_bake_batch must execute on host CopyQueue");
    assert_eq!(done, vec![true]);
    assert_eq!(copy.state.load(Ordering::Acquire), 0, "CopyQueue copy must leave destination in COMMON");
    assert_eq!(copy.ahead.load(Ordering::Acquire), LISTED, "listed() must transition NONE -> LISTED");
}

#[test]
fn demand_uploads_get_a_separate_fifo_batch_without_losing_streamed_jobs() {
    let mut q = UploadQueue::new();
    q.background.extend(0..128);
    q.promote(|&n| n == 127 || n == 34);
    q.promote(|&n| n == 34 || n == 0);
    assert_eq!(q.next_batch().drain(..).collect::<Vec<_>>(), [34, 127, 0]);
    assert_eq!(q.next_batch().drain(..).collect::<Vec<_>>(), (1..127).filter(|&n| n != 34).collect::<Vec<_>>());
    assert!(q.is_empty());
}
