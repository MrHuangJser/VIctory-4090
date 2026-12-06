use super::*;

#[test]
fn the_resolver_table_has_room_after_its_last_method() {
    let bytes = size_of::<Methods>();
    assert!(bytes >= (10 + 8) * 8, "{bytes} bytes of table");
    let table = std::ptr::from_ref(&METHODS).cast::<*const ()>();
    let mut seen = Vec::new();
    for index in 10..10 + 8 {
        // SAFETY: a `repr(C)` table of function pointers, of at least this many.
        let entry = unsafe { table.add(index).read() };
        assert!(!entry.is_null(), "entry {index}");
        assert!(!seen.contains(&entry), "entry {index} repeats");
        seen.push(entry);
        type Spare = extern "system" fn(*mut Resolver) -> HRESULT;
        // SAFETY: a spare entry, which takes the object and returns a result.
        let spare: Spare = unsafe { std::mem::transmute(entry) };
        assert_eq!(
            spare(std::ptr::null_mut()),
            crate::modules::xasync::E_NOTIMPL
        );
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn text(v: &[u16]) -> String {
    String::from_utf16_lossy(v.strip_suffix(&[0]).unwrap_or(v))
}

#[test]
fn percent_decode_requires_two_hex_digits() {
    assert_eq!(percent_decode("%20"), " ");
    assert_eq!(percent_decode("%+1"), "%+1");
    assert_eq!(percent_decode("%2"), "%2");
    assert_eq!(percent_decode("%%20"), "% ");
    assert_eq!(percent_decode("a%2Gb"), "a%2Gb");
}

#[test]
fn only_local_files_reach_the_host() {
    // Network schemes and shares are refused, naming scheme and host.
    let refused = |url: &str| local(&wide(url)).unwrap_err();
    assert_eq!(
        refused("https://cdn.example.com/a.mp4"),
        ("https".into(), "cdn.example.com".into())
    );
    assert_eq!(refused("RTSP://10.0.0.1:554/x").0, "rtsp");
    assert_eq!(refused("mms://h/x").0, "mms");
    assert_eq!(
        refused(r"\\server\share\a.mp4"),
        ("unc".into(), "server".into())
    );
    assert_eq!(
        refused("file://server/share/a.mp4"),
        ("file".into(), "server".into())
    );

    // A path on a virtual drive goes to its host folder, also as a
    // `file:` URL; other local files pass as they are.
    // Checked by opening the files: `files` may spell the host root
    // differently (absolute, `\\?\` for long paths) from the temp dir.
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("movies")).unwrap();
    std::fs::write(dir.path().join("movies").join("intro.mp4"), b"1").unwrap();
    std::fs::write(dir.path().join("movies").join("intro a.mp4"), b"2").unwrap();
    let letter = files::mount(dir.path()).expect("a free drive letter");
    let host = text(&local(&wide(&format!(r"{letter}:\movies\intro.mp4"))).unwrap());
    assert_eq!(
        std::fs::read(&host).ok().as_deref(),
        Some(&b"1"[..]),
        "{host}"
    );
    let from_url =
        text(&local(&wide(&format!("file:///{letter}:/movies/intro%20a.mp4"))).unwrap());
    assert_eq!(
        std::fs::read(&from_url).ok().as_deref(),
        Some(&b"2"[..]),
        "{from_url}"
    );
    assert_eq!(
        text(&local(&wide("file:///C:/Windows/a.wav")).unwrap()),
        r"C:\Windows\a.wav"
    );
    assert_eq!(text(&local(&wide("clip.mp4")).unwrap()), "clip.mp4");
}

/// Other spellings of `\\server\share\a.mp4`, as paths and as `file:`
/// URLs without a host.
const SHARE_PATHS: [&str; 3] = [
    r"/\server\share\a.mp4",
    r"\/server/share/a.mp4",
    r"\??\UNC\server\share\a.mp4",
];
const SHARE_URLS: [&str; 5] = [
    "file:////server/share/a.mp4",
    "file://///server/share/a.mp4",
    r"file:\\server\share\a.mp4",
    "file:/%5Cserver/share/a.mp4",
    "file:///%5C%5Cserver/share/a.mp4",
];

#[test]
fn shares_are_refused_however_they_are_spelled() {
    let asked = |url: &str| local(&wide(url)).map(|v| text(&v));
    for path in SHARE_PATHS {
        assert_eq!(asked(path), Err(("unc".into(), "server".into())), "{path}");
    }
    for url in SHARE_URLS {
        assert_eq!(asked(url), Err(("file".into(), "server".into())), "{url}");
    }
    // Local files that look alike still pass: one leading separator, a
    // drive after the slashes, a drive after the object prefix, and the
    // path of a URL that names this machine.
    for local_file in [
        r"\movies\a.mp4",
        "file:///movies/a.mp4",
        r"\??\C:\Windows\a.wav",
        "file://localhost//server/share/a.mp4",
    ] {
        assert_eq!(asked(local_file), Ok(local_file.into()), "{local_file}");
    }
    assert_eq!(
        asked("file:////C:/Windows/a.wav"),
        Ok(r"C:\Windows\a.wav".into())
    );
}

/// What the host makes of those spellings: the share, for each.
#[cfg(windows)]
#[test]
fn the_host_reads_those_spellings_as_shares() {
    for path in &SHARE_PATHS[..2] {
        assert_eq!(
            std::path::absolute(path).unwrap().to_str(),
            Some(r"\\server\share\a.mp4"),
            "{path}"
        );
    }
    // The object prefix reaches the host's file calls as it is.
    let windows = std::env::var("SystemRoot").unwrap();
    assert!(std::fs::metadata(format!(r"\??\{windows}")).is_ok());

    let from_url = files::host!("shlwapi.dll", "PathCreateFromUrlW":
        extern "system" fn(*const u16, *mut u16, *mut u32, u32) -> HRESULT);
    let host_path = |url: &str| {
        let url: Vec<u16> = url.encode_utf16().chain([0]).collect();
        let (mut path, mut n) = ([0u16; 260], 260);
        assert_eq!(from_url(url.as_ptr(), path.as_mut_ptr(), &mut n, 0), S_OK);
        String::from_utf16_lossy(&path[..n as usize])
    };
    for url in SHARE_URLS {
        let path = host_path(url);
        assert!(
            path.starts_with(r"\\") && path.ends_with(r"server\share\a.mp4"),
            "{url}: {path}"
        );
    }
    // And of the ones that pass: local paths.
    assert_eq!(
        host_path("file://localhost//server/share/a.mp4"),
        r"\server\share\a.mp4"
    );
    assert_eq!(host_path("file:////C:/Windows/a.wav"), r"C:\Windows\a.wav");
    assert_eq!(host_path("file:///movies/a.mp4"), r"\movies\a.mp4");
}

/// Media Foundation started once for the tests that open files, and a
/// virtual drive holding `clip.wav` (a tenth of a second of silence).
fn drive_with_a_clip() -> char {
    static DRIVE: OnceLock<(tempfile::TempDir, char)> = OnceLock::new();
    DRIVE
        .get_or_init(|| {
            let startup = files::host!("mfplat.dll", "MFStartup":
                extern "system" fn(u32, u32) -> HRESULT);
            assert_eq!(startup(0x0002_0070, 0), S_OK);
            let (rate, samples) = (8000u32, 800u32);
            let mut wav = Vec::new();
            wav.extend(b"RIFF");
            wav.extend((36 + samples * 2).to_le_bytes());
            wav.extend(b"WAVEfmt ");
            wav.extend(16u32.to_le_bytes());
            wav.extend(1u16.to_le_bytes()); // PCM
            wav.extend(1u16.to_le_bytes()); // mono
            wav.extend(rate.to_le_bytes());
            wav.extend((rate * 2).to_le_bytes());
            wav.extend(2u16.to_le_bytes());
            wav.extend(16u16.to_le_bytes());
            wav.extend(b"data");
            wav.extend((samples * 2).to_le_bytes());
            wav.resize(wav.len() + samples as usize * 2, 0);
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("clip.wav"), wav).unwrap();
            let letter = files::mount(dir.path()).expect("a free drive letter");
            (dir, letter)
        })
        .1
}

fn release(object: Unknown) {
    assert!(!object.is_null());
    // SAFETY: a live COM object; slot 2 is `Release`.
    let release: extern "system" fn(Unknown) -> u32 =
        unsafe { std::mem::transmute(*(*object.cast::<*const usize>()).add(2)) };
    release(object);
}

#[test]
fn readers_open_files_on_virtual_drives() {
    let letter = drive_with_a_clip();
    let clip = wide(&format!("{letter}:\\clip.wav\0"));
    let mut reader = std::ptr::null_mut();
    let hr = MFCreateSourceReaderFromURL(clip.as_ptr(), std::ptr::null_mut(), &mut reader);
    assert_eq!(hr, S_OK, "{hr:#x}");
    release(reader);

    let url = wide(&format!("file:///{letter}:/clip.wav\0"));
    let hr = MFCreateSourceReaderFromURL(url.as_ptr(), std::ptr::null_mut(), &mut reader);
    assert_eq!(hr, S_OK, "{hr:#x}");
    release(reader);

    let mut stream = std::ptr::null_mut();
    // Read access (1), fail if the file does not exist (0), no flags.
    let hr = MFCreateFile(1, 0, 0, clip.as_ptr(), &mut stream);
    assert_eq!(hr, S_OK, "{hr:#x}");
    release(stream);
    // The drive is not the host's: its own call cannot open the path.
    let host = files::host!("mfplat.dll", "MFCreateFile":
        extern "system" fn(u32, u32, u32, *const u16, *mut Unknown) -> HRESULT);
    assert!(host(1, 0, 0, clip.as_ptr(), &mut stream) < 0);
}

#[test]
fn readers_refuse_the_network() {
    let url = wide("https://cdn.example.com/intro.mp4\0");
    let mut reader = 1usize as Unknown;
    let hr = MFCreateSourceReaderFromURL(url.as_ptr(), std::ptr::null_mut(), &mut reader);
    assert_eq!((hr, reader), (UNSUPPORTED_SCHEME, std::ptr::null_mut()));

    let mut writer = 1usize as Unknown;
    let hr = MFCreateSinkWriterFromURL(
        url.as_ptr(),
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        &mut writer,
    );
    assert_eq!((hr, writer), (UNSUPPORTED_SCHEME, std::ptr::null_mut()));
}

/// `MFBeginCreateFile` opens the file on a work queue after it returns:
/// the rewritten path must still be there.
#[test]
fn asynchronous_file_creation_reads_the_rewritten_path() {
    use std::sync::mpsc;

    #[repr(C)]
    struct Callback {
        vtable: *const usize,
        done: Mutex<mpsc::Sender<HRESULT>>,
    }
    const IID_CALLBACK: [u8; 16] = guid(
        0xA270_03CF,
        0x2354,
        0x4F2A,
        [0x8D, 0x6A, 0xAB, 0x7C, 0xFF, 0x15, 0x43, 0x7E],
    );
    extern "system" fn qi(this: Unknown, iid: *const [u8; 16], out: *mut Unknown) -> HRESULT {
        // SAFETY: MF's arguments.
        let iid = unsafe { *iid };
        let found = iid == IID_IUNKNOWN || iid == IID_CALLBACK;
        // SAFETY: as above.
        unsafe { out.write(if found { this } else { std::ptr::null_mut() }) };
        if found { S_OK } else { E_NOINTERFACE }
    }
    // The callback lives on the test's stack until `Invoke` has run.
    extern "system" fn one(_: Unknown) -> u32 {
        1
    }
    extern "system" fn parameters(_: Unknown, _: *mut u32, _: *mut u32) -> HRESULT {
        0x8000_4001_u32 as i32 // E_NOTIMPL: the defaults.
    }
    extern "system" fn invoke(this: *mut Callback, result: Unknown) -> HRESULT {
        let end = files::host!("mfplat.dll", "MFEndCreateFile":
            extern "system" fn(Unknown, *mut Unknown) -> HRESULT);
        let mut stream = std::ptr::null_mut();
        let hr = end(result, &mut stream);
        if hr >= 0 {
            release(stream);
        }
        // SAFETY: our callback, alive until this send is received.
        let done = unsafe { &(*this).done };
        done.lock().unwrap().send(hr).unwrap();
        S_OK
    }
    let vtable: [usize; 5] = [
        qi as *const () as usize,
        one as *const () as usize,
        one as *const () as usize,
        parameters as *const () as usize,
        invoke as *const () as usize,
    ];

    let letter = drive_with_a_clip();
    let (tx, rx) = mpsc::channel();
    let mut callback = Callback {
        vtable: vtable.as_ptr(),
        done: Mutex::new(tx),
    };
    // A path that is gone (overwritten) once the call returns.
    let mut clip = wide(&format!("{letter}:\\clip.wav\0"));
    let mut cookie = std::ptr::null_mut();
    let hr = MFBeginCreateFile(
        1,
        0,
        0,
        clip.as_ptr(),
        (&raw mut callback).cast(),
        std::ptr::null_mut(),
        &mut cookie,
    );
    clip.fill(0);
    assert_eq!(hr, S_OK, "{hr:#x}");
    let hr = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the work queue completes the call");
    assert_eq!(hr, S_OK, "{hr:#x}");
    if !cookie.is_null() {
        release(cookie);
    }
}

/// The console's GPU video calls are served (not the reporting stub)
/// and refuse with Media Foundation's code for a device it cannot use.
#[test]
fn gpu_video_calls_refuse_the_titles_device() {
    let object = 0x1000usize as Unknown;
    assert_eq!(MFResetDXGIDeviceManagerX(object, object, 7), UNSUPPORTED_D3D_TYPE);
    assert_eq!(MFResetDXGIDeviceManagerX(std::ptr::null_mut(), object, 7), E_POINTER);
    let mut buffer = 1usize as Unknown;
    let hr = MFCreateDXGISurfaceBufferX(&IID_IUNKNOWN, object, 0, 0, &mut buffer);
    assert_eq!((hr, buffer), (UNSUPPORTED_D3D_TYPE, std::ptr::null_mut()));
    let names: Vec<_> = module().exports.iter().map(|e| e.name).collect();
    assert!(names.contains(&"MFResetDXGIDeviceManagerX") && names.contains(&"MFCreateDXGISurfaceBufferX"));
}

#[test]
fn interface_ids_are_the_resolvers() {
    assert_eq!(&IID_IUNKNOWN[8..], &[0xC0, 0, 0, 0, 0, 0, 0, 0x46]);
    assert_eq!(&IID_RESOLVER[..4], &[0x2D, 0xA3, 0xE5, 0xFB]);
}
