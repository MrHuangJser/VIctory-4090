use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

fn texture(size: u32) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(size),
        Height: size,
        DepthOrArraySize: 1,
        MipLevels: 0,
        Format: DXGI_FORMAT_BC7_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    }
}

fn buffer(size: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    }
}

fn committed(device: &ID3D12Device, kind: D3D12_HEAP_TYPE, flags: D3D12_HEAP_FLAGS, desc: &D3D12_RESOURCE_DESC) -> ID3D12Resource {
    let heap = D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() };
    let state = if kind == D3D12_HEAP_TYPE_UPLOAD { D3D12_RESOURCE_STATE_GENERIC_READ } else { D3D12_RESOURCE_STATE_COMMON };
    let mut out = None;
    // SAFETY: plain creation.
    unsafe { device.CreateCommittedResource(&heap, flags, desc, state, None, &mut out) }.expect("committed");
    out.unwrap()
}

fn timed(what: &str, n: usize, threads: usize, make: &(dyn Fn(usize) -> ID3D12Resource + Sync)) {
    let began = std::time::Instant::now();
    let all: Vec<_> = std::thread::scope(|s| {
        (0..threads)
            .map(|t| s.spawn(move || (t..n).step_by(threads).map(make).collect::<Vec<_>>()))
            .collect::<Vec<_>>()
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect()
    });
    let took = began.elapsed().as_secs_f64() * 1e3;
    println!("{what}, {threads} thread(s): {n} in {took:.1} ms, {:.0} us each", took * 1e3 / n as f64);
    drop(all);
}

/// What a look at how much of a texture is there costs: by questions to
/// the host, and by the runtime's record of its views.
#[test]
#[ignore = "a measurement, not a check"]
fn look_costs() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
    const BLOCK: usize = 64 << 10;
    for (name, blocks, there) in [("350 KB, all there", 6, 6), ("22 MB, all there", 350, 350), ("22 MB, 1 MB there", 350, 16)] {
        let make = || {
            // SAFETY: a reservation of our own, of which the first part
            // is committed and touched.
            unsafe {
                let at = VirtualAlloc(std::ptr::null(), blocks * BLOCK, MEM_RESERVE, PAGE_READWRITE);
                VirtualAlloc(at, there * BLOCK, MEM_COMMIT, PAGE_READWRITE);
                std::ptr::write_bytes(at.cast::<u8>(), 1, there * BLOCK);
                at as usize
            }
        };
        let (asked, noted) = (make(), make());
        for block in 0..there {
            crate::title_memory_view(noted + block * BLOCK, BLOCK, 9, 0);
        }
        for (how, at) in [("asking the host", asked), ("by the views", noted)] {
            const N: u32 = 200;
            let began = std::time::Instant::now();
            for _ in 0..N {
                assert_eq!(super::mapped_bytes(at as *const u8, blocks * BLOCK), (there * BLOCK) as u64);
            }
            println!("{name}, {how}: {:.1} us a look", began.elapsed().as_secs_f64() * 1e6 / f64::from(N));
        }
        crate::inplace::views_gone(noted, blocks * BLOCK);
    }
}

/// What the pass over textures picked by index pays per slot outside its
/// timed parts (2026-11-26): asking whether a staged texture's memory is
/// all there (`staged(_, true)`, a question per 256 pages), and the
/// fingerprint of 48 KiB made after each upload and each texture found
/// the same. For `cargo test -p victory-gpu --release --lib pass_costs --
/// --ignored --nocapture`.
#[test]
#[ignore = "a measurement, not a check"]
fn pass_costs() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
    use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    for mb in [1usize, 4, 16] {
        let len = mb << 20;
        // SAFETY: memory of our own, committed and touched.
        let at = unsafe {
            let at = VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
            std::ptr::write_bytes(at.cast::<u8>(), 1, len);
            at as usize
        };
        const N: u32 = 200;
        let began = std::time::Instant::now();
        for _ in 0..N {
            assert!(super::committed(at as *const u8, len));
        }
        println!("{mb} MB, all in the working set: whether it is all there, {:.1} us", began.elapsed().as_secs_f64() * 1e6 / f64::from(N));
        // Pages out of the working set (trimmed, as Windows does to a
        // process under pressure) are asked again by a read of a byte.
        let mut worst = 0f64;
        for _ in 0..5 {
            // SAFETY: our own process.
            unsafe { K32EmptyWorkingSet(GetCurrentProcess()) };
            let began = std::time::Instant::now();
            assert!(super::committed(at as *const u8, len));
            worst = worst.max(began.elapsed().as_secs_f64() * 1e6);
        }
        println!("{mb} MB, just trimmed from the working set: {worst:.1} us");
        let began = std::time::Instant::now();
        for _ in 0..N {
            std::hint::black_box(super::fingerprint(at as u64, len as u64));
        }
        println!("{mb} MB: a fingerprint, {:.1} us", began.elapsed().as_secs_f64() * 1e6 / f64::from(N));
    }
}

/// The digest tells every length and every changed byte apart, zeros
/// among them.
#[test]
fn a_digest_tells_bytes_apart() {
    use super::digest;
    let zeros = [0u8; 400];
    let mut seen: Vec<super::Digest> = (0..400).map(|n| digest(&zeros[..n])).collect();
    for at in 0..400 {
        for value in [1u8, 0x80, 0xff] {
            let mut bytes = zeros;
            bytes[at] = value;
            seen.push(digest(&bytes));
        }
    }
    let text: Vec<u8> = (0..400u32).map(|i| ((i * 37) >> 2) as u8).collect();
    for at in 0..399 {
        let mut bytes = text.clone();
        bytes.swap(at, at + 1);
        if bytes != text {
            seen.push(digest(&bytes));
        }
    }
    seen.push(digest(&text));
    let n = seen.len();
    seen.sort_unstable_by_key(|d| d.0);
    seen.dedup();
    assert_eq!(seen.len(), n);
    assert_eq!(digest(&text), digest(&text.clone()));
}

#[test]
fn digest_tex_parallel_is_deterministic_and_sensitive() {
    let mut buf = vec![0x5Au8; (3 << 20) + 77];
    for (i, b) in buf.iter_mut().enumerate().step_by(4093) {
        *b = (i & 0xFF) as u8;
    }
    let d0 = super::digest_tex(&buf);
    let d1 = super::digest_tex(&buf);
    assert_eq!(d0, d1);
    buf[(2 << 20) + 13] ^= 1;
    let d2 = super::digest_tex(&buf);
    assert_ne!(d0, d2);
    // Below 2 MiB matches `digest` directly.
    assert_eq!(super::digest_tex(&buf[..1024]), super::digest(&buf[..1024]));
}

/// What a texture met for the first time costs, by step, in
/// milliseconds a megabyte on one thread: for whether a store of
/// detiled copies on disk could be worth it (its key is a hash of the
/// title's bytes, so reading and hashing them stay; `VICTORY_BENCH_FILE`
/// is a big file to read past the system's cache).
#[test]
#[ignore = "a measurement, not a check"]
fn cold_texture_costs() {
    let Some(host) = crate::host::host() else { return };
    let desc = [3u32, 0, 0, 0, 1024, 0, 1024, 0xb_0001, 98, 1, 0, 0x105, 0, 0];
    // SAFETY: 56 bytes in the description's layout.
    let desc = unsafe { desc.as_ptr().cast::<crate::resource::ResourceDesc>().read_unaligned() };
    let layout = crate::resource::texture_layout(&desc).unwrap().planes[0].layout.clone();
    let size = layout.size as usize;
    let title: Vec<u8> = (0..size).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
    let (_buffer, up) = host.upload_buffer(2 * layout.size).unwrap();
    // SAFETY: the mapping.
    let up = unsafe { std::slice::from_raw_parts_mut(up, 2 * size) };
    let mut read = vec![0u8; size];
    const N: u32 = 200;
    let per_mb = |t: std::time::Duration| t.as_secs_f64() * 1e3 / (f64::from(N) * size as f64 / 1e6);
    let timed = |what: &str, f: &mut dyn FnMut()| {
        f();
        let started = std::time::Instant::now();
        (0..N).for_each(|_| f());
        println!("{what}: {:.3} ms/MB", per_mb(started.elapsed()));
    };
    timed("read through the kernel or a safe copy", &mut || {
        std::hint::black_box(crate::host::read_into(title.as_ptr(), &mut read));
    });
    timed("blake3", &mut || {
        std::hint::black_box(blake3::hash(&title));
    });
    timed("digest", &mut || {
        std::hint::black_box(super::digest(&title));
    });
    timed("detiled into upload memory", &mut || {
        let mut at = 0;
        for (mip, m) in layout.mips.iter().enumerate() {
            let pitch = (m.width as usize * 16).next_multiple_of(256);
            let len = pitch * m.height as usize;
            layout.detile(&title, mip as u32, 0, &mut up[at..at + len], pitch, len).unwrap();
            at += len.next_multiple_of(512);
        }
    });
    timed("copied into upload memory", &mut || up[..size].copy_from_slice(&title));
    if let Some(file) = std::env::var_os("VICTORY_BENCH_FILE") {
        use std::os::windows::fs::{FileExt, OpenOptionsExt};
        const NO_BUFFERING: u32 = 0x2000_0000;
        let file = std::fs::OpenOptions::new().read(true).custom_flags(NO_BUFFERING).open(file).unwrap();
        let len = file.metadata().unwrap().len();
        let mut block = vec![0u8; size + 4096];
        let skew = block.as_ptr().align_offset(4096);
        let n = size / 4096 * 4096;
        let mut at = 0u64;
        timed("read from the disk, one request at a time", &mut || {
            at = (at + 7919 * 4096 * 64) % (len - n as u64) / 4096 * 4096;
            file.seek_read(&mut block[skew..skew + n], at).unwrap();
        });
    }
}

#[test]
#[ignore = "a measurement, not a check"]
fn allocation_costs() {
    let Some(host) = crate::host::host() else { return };
    let device = &host.device;
    let not_zeroed = D3D12_HEAP_FLAG_CREATE_NOT_ZEROED;
    const N: usize = 1000;
    for size in [128u32, 512, 1024] {
        let (t, b) = (texture(size), buffer(u64::from(size * size) * 4 / 3 + 65536));
        println!("-- BC7 {size}x{size}");
        for threads in [1, 4, 8] {
            timed("texture committed", N, threads, &|_| committed(device, D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_FLAG_NONE, &t));
            timed("texture committed not zeroed", N, threads, &|_| committed(device, D3D12_HEAP_TYPE_DEFAULT, not_zeroed, &t));
            let mapped = |flags| {
                let b = &b;
                move |_| {
                    let r = committed(device, D3D12_HEAP_TYPE_UPLOAD, flags, b);
                    let mut data = std::ptr::null_mut();
                    // SAFETY: a live upload buffer.
                    unsafe { r.Map(0, None, Some(&mut data)) }.unwrap();
                    // SAFETY: the first byte of the mapping (its first touch).
                    unsafe { data.cast::<u8>().write_volatile(1) };
                    r
                }
            };
            timed("staging committed and mapped", N, threads, &mapped(D3D12_HEAP_FLAG_NONE));
            timed("staging committed and mapped, not zeroed", N, threads, &mapped(not_zeroed));
        }
        // SAFETY: plain query.
        let info = unsafe { device.GetResourceAllocationInfo(0, &[t]) };
        let per_heap = ((64u64 << 20) / info.SizeInBytes).max(1) as usize;
        let heaps: Vec<ID3D12Heap> = (0..N.div_ceil(per_heap))
            .map(|_| {
                let desc = D3D12_HEAP_DESC {
                    SizeInBytes: per_heap as u64 * info.SizeInBytes,
                    Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | not_zeroed,
                    ..Default::default()
                };
                let mut heap = None;
                // SAFETY: plain creation.
                unsafe { device.CreateHeap(&desc, &mut heap) }.expect("heap");
                heap.unwrap()
            })
            .collect();
        let place = |i: usize| {
            let mut out: Option<ID3D12Resource> = None;
            let at = (i % per_heap) as u64 * info.SizeInBytes;
            // SAFETY: a part of a live heap no other texture has.
            unsafe { device.CreatePlacedResource(&heaps[i / per_heap], at, &t, D3D12_RESOURCE_STATE_COMMON, None, &mut out) }.expect("placed");
            out.unwrap()
        };
        timed("texture placed in 64 MB heaps", N, 1, &place);
        timed("texture placed in 64 MB heaps", N, 8, &place);
    }
}

#[test]
fn plane_step_skips_static_and_trusts_active_video() {
    let mut last = super::Last::default();
    let d = |seed: u8| super::digest(&[seed; 16]);
    let samples = std::cell::Cell::new(0usize);
    let mut step = |frame: u64, val: u8| {
        last.plane_step(frame, || {
            samples.set(samples.get() + 1);
            d(val)
        })
    };

    // First sample seeds baseline and triggers upload.
    assert!(!step(1, 10));
    assert_eq!(samples.get(), 1);
    // Same frame after a change reuses cached false without re-hashing.
    assert!(!step(1, 10));
    assert_eq!(samples.get(), 1);
    // Next frame with identical bytes skips upload; if still unchanged on
    // a later call in the same frame it still skips, while a mid-frame
    // write invalidates the skip immediately without a 1-frame delay.
    assert!(step(2, 10));
    assert!(step(2, 10));
    assert_eq!(samples.get(), 3);
    assert!(!step(2, 99));
    assert_eq!(samples.get(), 4);
    // Subsequent call in frame 2 after the mid-frame write reuses false.
    assert!(!step(2, 99));
    assert_eq!(samples.get(), 4);

    // Four consecutive changing checks enter the 30-frame video trust window
    // (1 change already counted on frame 2 above, plus 3 more below).
    assert!(!step(3, 11)); // change 2
    assert!(!step(4, 12)); // change 3
    assert!(!step(5, 13)); // change 4 -> trust_until = 35
    assert_eq!(samples.get(), 7);

    // Inside the trust window [6..34], returns false without hashing.
    assert!(!step(6, 13));
    assert!(!step(34, 13));
    assert_eq!(samples.get(), 7);

    // At frame 35, trust expires and hashing resumes.
    assert!(step(35, 13));
    assert_eq!(samples.get(), 8);
}
