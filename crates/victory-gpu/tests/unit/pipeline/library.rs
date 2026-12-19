use super::*;

/// A size the host cannot give is refused, not fatal; others are zeros.
#[test]
fn a_save_buffer_the_host_cannot_give_is_refused() {
    assert!(zeroed(usize::MAX / 2).is_none());
    assert_eq!(zeroed(100).as_deref(), Some(&[0u8; 100][..]));
}

/// Names spread over the shards by their first hex digits; a name that
/// is not hex, and one shard, go to the library.
#[test]
fn names_spread_over_the_shards() {
    let mut seen = [0u32; 4];
    for i in 0..400u32 {
        seen[shard_of(&name("graphics", &i.to_le_bytes(), &[], ""), 4)] += 1;
    }
    assert!(seen.iter().all(|&n| n > 60), "{seen:?}");
    assert_eq!(shard_of("not hex at all", 4), 0);
    assert_eq!(shard_of("ffffffff00", 1), 0);
}

#[test]
fn only_large_libraries_of_runs_that_reached_the_world_are_rebuilt() {
    let gb = 1u64 << 30;
    assert!(compacts(5 * gb, 2700, gb));
    assert!(!compacts(gb / 2, 2700, gb), "small enough");
    assert!(!compacts(5 * gb, 200, gb), "a run that ended at the menu");
    assert!(!compacts(5 * gb, 2700, 0), "switched off");
}

/// A rebuilt library holds what it was given, each name once, and
/// opens again from its bytes.
#[test]
fn a_rebuilt_library_holds_the_pipelines_it_was_given() {
    const CS: &str = "#define R \"RootFlags(0)\"\n[RootSignature(R)] [numthreads(1, 1, 1)] void main() {}";
    let Some(host) = crate::host::host() else {
        return; // no host GPU here
    };
    let device = host.device.cast::<ID3D12Device1>().unwrap();
    let code = crate::host::compile(CS, windows::core::s!("main"), windows::core::s!("cs_5_1")).unwrap();
    // SAFETY: plain object creation; the code lives through the calls,
    // the root signature is inside it.
    let pso: ID3D12PipelineState = unsafe {
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &code).unwrap();
        device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: code.as_ptr().cast(),
                    BytecodeLength: code.len(),
                },
                ..Default::default()
            })
            .unwrap()
    };
    let name = HSTRING::from("rebuilt");
    let live = vec![(name.clone(), Later(pso.clone())), (name.clone(), Later(pso.clone()))];
    let (fresh, rebuilt) = rebuild(&device, &live).expect("rebuilt");
    assert_eq!(rebuilt, Rebuilt { kept: 1, again: 1, refused: 0 });
    // SAFETY: a live pipeline; the name is there already, so refused.
    assert!(unsafe { fresh.StorePipeline(PCWSTR(name.as_ptr()), &pso) }.is_err());
    let dir = tempfile::tempdir().unwrap();
    let tmp = dir.path().join("rebuilt.bin");
    // SAFETY: a plain query.
    let size = unsafe { fresh.GetSerializedSize() };
    serialise(&fresh, &tmp, size).unwrap();
    let reopened = open(&device, Blob::Held(std::fs::read(&tmp).unwrap())).expect("a library");
    assert!(!matches!(reopened._blob, Blob::None), "the rebuilt library was refused");
}

#[test]
fn saves_of_large_libraries_wait_longer() {
    let s = |bytes, asked| save_every_for(bytes, asked).as_secs();
    assert_eq!(s(0, None), 20);
    assert_eq!(s(256 << 20, None), 20);
    assert_eq!(s(1 << 30, None), 80);
    assert_eq!(s(4_781_301_298, None), 356);
    assert_eq!(s(4_781_301_298, Some(20)), 20);
}

#[test]
fn names_change_with_what_goes_into_the_pipeline() {
    let a = name("graphics", b"root", &[b"vs", b"ps"], "state");
    assert_eq!(a, name("graphics", b"root", &[b"vs", b"ps"], "state"));
    assert_ne!(a, name("graphics", b"root", &[b"vs", b"ps2"], "state"));
    assert_ne!(a, name("graphics", b"root", &[b"vs", b"ps"], "state2"));
    assert_ne!(a, name("graphics", b"root2", &[b"vs", b"ps"], "state"));
    assert_ne!(a, name("mesh", b"root", &[b"vs", b"ps"], "state"));
    // Parts do not run into each other.
    assert_ne!(a, name("graphics", b"root", &[b"vsp", b"s"], "state"));
}

/// A pipeline with static samplers is made, not looked up in the library
/// (with or without a host); the guard gives the setting back.
#[test]
fn pipelines_with_static_samplers_skip_the_library() {
    let looked = std::cell::Cell::new(false);
    {
        let _guard = with_static_samplers(true, None);
        let made = pipeline(
            "with static samplers",
            |_, _| {
                looked.set(true);
                Err(windows::core::Error::empty())
            },
            || Err(windows::core::Error::empty()),
        );
        assert!(made.is_err());
        assert!(!looked.get(), "the library was asked");
        {
            let _inner = with_static_samplers(false, None);
            assert!(!STATIC_SAMPLERS.get());
        }
        assert!(STATIC_SAMPLERS.get());
    }
    assert!(!STATIC_SAMPLERS.get());
}

/// A pipeline that took long is listed as slow, and leaves the list when it
/// comes quickly (loaded from the library); a quick one is never listed.
#[test]
fn a_slow_pipeline_that_comes_quickly_leaves_the_slow_list() {
    let key = "a slow pipeline that comes quickly (test)";
    note_time(key, 10);
    assert!(!slow(key));
    note_time(key, SLOW_MS + 1200);
    assert!(slow(key));
    note_time(key, SLOW_MS);
    assert!(slow(key), "as long as the limit: still slow");
    note_time(key, 3);
    assert!(!slow(key));
}

/// Static samplers in their primed places: the pipeline may use the library
/// (unless `VICTORY_LIBRARY_STATIC_SAMPLERS=0`), under a name that holds the
/// places; without samplers, or once the guard is gone, names are as before.
#[test]
fn primed_static_samplers_keep_the_library_under_their_places() {
    if static_samplers_kept().is_some() {
        return; // set from outside: not the default this checks
    }
    let plain = name("graphics", b"root", &[b"vs", b"ps"], "state");
    {
        let _guard = with_static_samplers(true, Some(&[0, 3]));
        assert!(!STATIC_SAMPLERS.get(), "skips the library");
        let at = name("graphics", b"root", &[b"vs", b"ps"], "state");
        assert_ne!(at, plain);
        {
            let _other = with_static_samplers(true, Some(&[1, 3]));
            assert_ne!(name("graphics", b"root", &[b"vs", b"ps"], "state"), at, "other places, another name");
        }
        assert_eq!(name("graphics", b"root", &[b"vs", b"ps"], "state"), at);
        {
            let _none = with_static_samplers(false, None);
            assert_eq!(name("graphics", b"root", &[b"vs", b"ps"], "state"), plain);
        }
    }
    assert_eq!(name("graphics", b"root", &[b"vs", b"ps"], "state"), plain);
}

#[test]
fn a_rejected_blob_gives_an_empty_library() {
    let Some(device) = crate::host::host().and_then(|h| h.device.cast::<ID3D12Device1>().ok()) else {
        return; // no host GPU here
    };
    let library = open(&device, Blob::Held(b"not a pipeline library".repeat(16))).expect("an empty library");
    // SAFETY: a plain query on a live library.
    assert!(unsafe { library.library.GetSerializedSize() } > 0);
    assert!(matches!(library._blob, Blob::None));
}

/// A mapped file reads as the file's bytes, a file written through a
/// mapping holds what was written, and the library's file can be
/// replaced while it is mapped (or the new one waits as the next).
#[test]
fn the_library_file_is_mapped_and_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(LIBRARY_FILE);
    assert!(matches!(Blob::of(dir.path()), Blob::None), "no file yet");
    std::fs::write(&path, b"").unwrap();
    assert!(matches!(Blob::of(dir.path()), Blob::None), "an empty file");
    let old: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
    std::fs::write(&path, &old).unwrap();
    let blob = Blob::of(dir.path());
    assert!(matches!(blob, Blob::Mapped(_)));
    assert_eq!(blob.bytes(), &old[..]);
    // A save while the old file is mapped.
    let tmp = path.with_extension("tmp");
    let new: Vec<u8> = (0..300_000u32).map(|i| (i * 7) as u8).collect();
    {
        let mut file = Mapped::create(&tmp, new.len()).expect("a new file, mapped");
        file.bytes_mut().copy_from_slice(&new);
    }
    assert_eq!(std::fs::read(&tmp).unwrap(), new);
    replace_library(dir.path(), &tmp).unwrap();
    assert!(!tmp.exists());
    // The mapping still reads the old library.
    assert_eq!(blob.bytes(), &old[..]);
    drop(blob);
    // The next start reads the new one, wherever the save left it.
    assert_eq!(Blob::of(dir.path()).bytes(), &new[..]);
    assert!(!dir.path().join(NEXT_FILE).exists());
}

/// The bytes at `at` of the pattern the test below writes.
fn pattern(at: usize, out: &mut [u8]) {
    for (i, word) in out.chunks_exact_mut(4).enumerate() {
        let v = ((at / 4 + i) as u32).wrapping_mul(2_654_435_761).wrapping_add(1);
        word.copy_from_slice(&v.to_le_bytes());
    }
}

/// A file of `len` bytes (whole MiB) of [`pattern`], written past the
/// system's cache: none of its pages is in memory afterwards. False
/// where the folder's file system does not take such writes.
fn write_uncached(path: &std::path::Path, len: usize) -> bool {
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;
    // FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH
    const UNCACHED: u32 = 0x2000_0000 | 0x8000_0000;
    const CHUNK: usize = 1 << 20;
    let Ok(mut file) = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(UNCACHED)
        .open(path)
    else {
        return false;
    };
    // Such writes want a buffer on a sector boundary.
    let mut store = vec![0u8; CHUNK + 4096];
    let start = store.as_ptr().align_offset(4096);
    for at in (0..len).step_by(CHUNK) {
        let chunk = &mut store[start..start + CHUNK];
        pattern(at, chunk);
        if file.write_all(chunk).is_err() {
            return false;
        }
    }
    true
}

/// The device loss of runs 72, 73 and 82: the library's file is
/// replaced while it is mapped, and pages of the mapping that were not
/// in memory then are read afterwards (in the runs: pages the trim let
/// go and Windows gave to something else). With the file's handle kept
/// open they still read as the old file. (With it closed, as before,
/// all but the first few read as zeros on the PC this was found on.)
#[test]
fn a_replaced_library_file_still_reads_from_the_disk() {
    const LEN: usize = 8 << 20;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(LIBRARY_FILE);
    if !write_uncached(&path, LEN) {
        return; // no uncached writes here: nothing to show
    }
    let mapped = Mapped::open_holding(&path, true).expect("the file, mapped");
    // A save: the new library, renamed over the mapped one.
    let tmp = path.with_extension("tmp");
    {
        let mut file = Mapped::create(&tmp, LEN).expect("a new file, mapped");
        file.bytes_mut().fill(0xEE);
    }
    replace_library(dir.path(), &tmp).unwrap();
    // Every page of the old mapping, read for the first time now.
    let mut expected = vec![0u8; 4096];
    for (page, bytes) in mapped.bytes().chunks(4096).enumerate() {
        pattern(page * 4096, &mut expected);
        assert!(bytes == &expected[..], "page {page} of the replaced library no longer reads as the old file");
    }
}

#[test]
fn concurrent_write_atomically_never_fails_or_truncates() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("host-pipelines.bin");
    let threads: Vec<_> = (0..4)
        .map(|t| {
            let target = target.clone();
            std::thread::spawn(move || {
                let payload = vec![b'a' + t as u8; 4096];
                for _ in 0..30 {
                    write_atomically(&target, &payload).unwrap();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let final_bytes = std::fs::read(&target).unwrap();
    assert_eq!(final_bytes.len(), 4096);
    assert!(final_bytes.iter().all(|&b| b == final_bytes[0]));
}

/// Distinct 32-digit names ending in 00 and 22 collide under the previous
/// polynomial modulo 64 (the difference is 2 * 31 + 2). Hold one load open
/// until the other has entered the driver, without relying on real GPU timing.
#[test]
fn different_pipeline_names_can_load_together_despite_a_stripe_collision() {
    let first = same_name("00000000000000000000000000000000");
    let (send, recv) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let _second = same_name("00000000000000000000000000000022");
        let _ = send.send(());
    });
    let admitted = recv.recv_timeout(std::time::Duration::from_secs(2));
    drop(first);
    worker.join().unwrap();
    assert!(admitted.is_ok(), "an unrelated pipeline was blocked by the first load");
}

#[test]
fn duplicate_pipeline_loads_wait_for_release_then_reuse_the_name() {
    use std::sync::mpsc::{RecvTimeoutError, channel};
    use std::time::Duration;

    let first = same_name("repeat");
    let (ready, started) = channel();
    let (entered, loaded) = channel();
    let worker = std::thread::spawn(move || {
        let owned = String::from("repeat");
        ready.send(()).unwrap();
        let _next = same_name(&owned);
        entered.send(()).unwrap();
    });
    started.recv().unwrap();
    let blocked = loaded.recv_timeout(Duration::from_millis(50));
    drop(first);
    assert_eq!(blocked, Err(RecvTimeoutError::Timeout));
    loaded.recv_timeout(Duration::from_secs(2)).unwrap();
    worker.join().unwrap();
    let _again = same_name("repeat");
}
