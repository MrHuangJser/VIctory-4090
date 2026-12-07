use super::*;

/// On a Core Ultra 7 265K (fast cores 0, 1, 6-9, 18, 19) the title's
/// processors 0-7 become the eight fast cores and its 13 a slow one;
/// where all cores are alike nothing moves.
#[test]
fn the_titles_low_processors_are_the_fast_cores() {
    let fast = [0u8, 1, 6, 7, 8, 9, 18, 19];
    let cores: Vec<(u8, u8)> = (0..20u8)
        .map(|p| (p, u8::from(fast.contains(&p))))
        .collect();
    let order = order_fast_first(&cores);
    assert_eq!(
        order,
        [
            0, 1, 6, 7, 8, 9, 18, 19, 2, 3, 4, 5, 10, 11, 12, 13, 14, 15, 16, 17
        ]
    );
    assert_eq!(remap_mask(0xFF, &order), 0b1100_0000_0011_1100_0011);
    assert_eq!(remap_mask(1 << 13, &order), 1 << 11);
    assert_eq!(remap_mask(0xF_FFFF, &order), 0xF_FFFF);
    let alike: Vec<(u8, u8)> = (0..16u8).map(|p| (p, 0)).collect();
    let order = order_fast_first(&alike);
    for mask in [0x1, 0xFF, 0x1F00, 0x2000, 0xFFFF] {
        assert_eq!(remap_mask(mask, &order), mask);
    }
    // Past the host's processors a bit stays where it is.
    assert_eq!(remap_mask(1 << 40, &order), 1 << 40);
}

/// `1ccd` / `mask:<hex>` orders physical cores first within the V-Cache CCD
/// and wraps high console CPU numbers (like 13) back inside that CCD.
#[test]
fn single_ccd_mask_orders_physical_cores_first_and_wraps() {
    // 7900X3D topology: 12 physical cores x 2 SMT siblings = 24 logical CPUs.
    let procs: Vec<(u8, u8, u8)> = (0..24u8).map(|lp| (lp, 0, lp / 2)).collect();
    let ccd0 = 0x0FFFusize;
    assert_eq!(parse_title_affinity(Some("1ccd"), Some(ccd0)), TitleAffinity::Mask(ccd0));
    assert_eq!(parse_title_affinity(Some("mask:0x0fff"), None), TitleAffinity::Mask(ccd0));
    let order = order_mask_physical_first(&procs, ccd0);
    assert_eq!(order, [0, 2, 4, 6, 8, 10, 1, 3, 5, 7, 9, 11]);
    // Console's 0..5 land on all 6 distinct physical V-Cache cores.
    assert_eq!(remap_mask_wrapped(0x3F, &order), (1 << 0) | (1 << 2) | (1 << 4) | (1 << 6) | (1 << 8) | (1 << 10));
    // Console's time-critical CPU 13 wraps onto CCD0 (CPU 2, physical core 1).
    let mapped_13 = remap_mask_wrapped(1 << 13, &order);
    assert_eq!(mapped_13, 1 << 2);
    assert_eq!(mapped_13 & !ccd0, 0);

    // Dual-CCD default carves the last physical core (`C10/C11` on 7900X3D)
    // for `victory-submit`, yielding `0x3ff`; explicit `fast` stays `Fast`.
    let carved = carve_last_core_from_mask(&procs, ccd0);
    assert_eq!(carved, 0x03FF);
    assert_eq!(parse_title_affinity(None, Some(carved)), TitleAffinity::Mask(0x03FF));
    assert_eq!(parse_title_affinity(Some("fast"), Some(carved)), TitleAffinity::Fast);
    let carved_order = order_mask_physical_first(&procs, carved);
    assert_eq!(carved_order, [0, 2, 4, 6, 8, 1, 3, 5, 7, 9]);
    assert_eq!(remap_mask_wrapped(1 << 13, &carved_order) & 0x0C00, 0);
}

/// A title image the host loader never saw is found by an address in it.
#[cfg(windows)]
#[test]
fn module_handle_ex_finds_title_images_by_address() {
    // Just the headers the lookup reads: `e_lfanew` and `SizeOfImage`.
    let mut image = vec![0u8; 0x2000];
    image[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    image[0xd0..0xd4].copy_from_slice(&0x2000u32.to_le_bytes());
    let base = image.as_ptr() as usize;
    runtime::set_image_path(base, std::path::Path::new("fake_title.dll"));
    let mut out = std::ptr::null_mut();
    let inside = (base + 0x1234) as *const u16;
    assert_eq!(GetModuleHandleExW(FROM_ADDRESS | 2, inside, &mut out), 1);
    assert_eq!(out as usize, base);
    out = std::ptr::null_mut();
    assert_eq!(GetModuleHandleExA(0, c"fake_title.dll".as_ptr().cast(), &mut out), 1);
    assert_eq!(out as usize, base, "by name");
    let past = (base + 0x2000) as *const u8;
    // Past the image: the host's answer (no module there).
    assert_eq!(GetModuleHandleExA(FROM_ADDRESS, past, &mut out), 0);
    runtime::forget_image(base);
}

/// The title's idle and lowest threads run below normal; the others as
/// it sets them.
#[test]
fn no_title_thread_waits_for_idle_processors() {
    let given: Vec<i32> = [-15, -2, -1, 0, 1, 2, 15]
        .into_iter()
        .map(|p| title_priority(p, true, false))
        .collect();
    assert_eq!(given, [-1, -1, -1, 0, 1, 2, 15]);
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadPriority};
    std::thread::spawn(|| {
        // SAFETY: plain calls on this thread.
        let thread = unsafe { GetCurrentThread() };
        assert_eq!(SetThreadPriority(thread, -15), 1);
        // SAFETY: as above.
        assert_eq!(unsafe { GetThreadPriority(thread) }, -1);
    })
    .join()
    .unwrap();
}

/// Idle, lowest, normal, highest and time critical asks under each
/// setting of `VICTORY_TITLE_PRIORITIES` and `VICTORY_STARTUP_PRIORITIES`
/// (during and after its seconds): no title thread above normal while
/// the startup switch is on.
#[test]
fn startup_priorities_raise_then_give_back_and_never_pass_normal() {
    use std::time::Duration;
    let asks = [-15, -2, 0, 2, 15];
    let window = Some(Duration::from_secs(220));
    let given = |as_set, startup, elapsed: u64| -> Vec<i32> {
        let (raise, cap) = priority_rules(as_set, startup, Duration::from_secs(elapsed));
        asks.iter()
            .map(|&p| title_priority(p, raise, cap))
            .collect()
    };
    // Neither switch: raised, the rest as asked.
    assert_eq!(given(false, None, 10), [-1, -1, 0, 2, 15]);
    // VICTORY_TITLE_PRIORITIES=0: as asked.
    assert_eq!(given(true, None, 10), [-15, -2, 0, 2, 15]);
    // With the startup switch, during its seconds and after.
    assert_eq!(given(true, window, 10), [-1, -1, 0, 0, 0]);
    assert_eq!(given(true, window, 300), [-15, -2, 0, 0, 0]);
    assert_eq!(given(false, window, 10), [-1, -1, 0, 0, 0]);
    assert_eq!(given(false, window, 300), [-1, -1, 0, 0, 0]);
}

#[test]
fn title_images_report_their_original_path() {
    let base = 0x7000_0000_0000;
    runtime::set_image_path(base, std::path::Path::new(r"C:\title\game.exe"));
    let module = base as *mut c_void;
    let mut buf = [0xFFFFu16; 32];
    let n = GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32);
    assert_eq!(
        String::from_utf16_lossy(&buf[..n as usize]),
        r"C:\title\game.exe"
    );
    assert_eq!(buf[n as usize], 0);

    // Too small: truncated, NUL-terminated, the buffer size returned.
    let mut small = [0u8; 4];
    assert_eq!(GetModuleFileNameA(module, small.as_mut_ptr(), 4), 4);
    assert_eq!(&small, &[b'C', b':', b'\\', 0]);
}

/// A name that fits clears the last error, as the host does: titles tell
/// a truncated name from a whole one by it.
#[cfg(windows)]
#[test]
fn a_module_name_that_fits_clears_the_last_error() {
    use windows_sys::Win32::Foundation::{GetLastError, SetLastError};
    // SAFETY: this thread's last error.
    let last_error = || unsafe { GetLastError() };
    // SAFETY: sets this thread's last error.
    let stale = || unsafe { SetLastError(ERROR_INSUFFICIENT_BUFFER) };
    let base = 0x7200_0000_0000;
    runtime::set_image_path(base, std::path::Path::new(r"C:\title\game.exe"));
    let module = base as *mut c_void;
    let (mut wide, mut narrow) = ([0u16; 512], [0u8; 512]);
    stale();
    assert_eq!(GetModuleFileNameW(module, wide.as_mut_ptr(), 512), 17);
    assert_eq!(last_error(), 0, "a title image, wide");
    stale();
    assert_eq!(GetModuleFileNameA(module, narrow.as_mut_ptr(), 512), 17);
    assert_eq!(last_error(), 0, "a title image, narrow");
    // An exact fit is whole too (17 characters and the NUL).
    stale();
    assert_eq!(GetModuleFileNameA(module, narrow.as_mut_ptr(), 18), 17);
    assert_eq!(last_error(), 0);
    assert_eq!(GetModuleFileNameA(module, narrow.as_mut_ptr(), 17), 17);
    assert_eq!(last_error(), ERROR_INSUFFICIENT_BUFFER);
}

/// The title's arguments come right after the program, and the list ends
/// in a null pointer; without any there is only the program.
#[test]
fn the_title_gets_its_own_arguments() {
    let read = |made: &TitleArgv| {
        // SAFETY: made above, kept for the whole run.
        unsafe {
            let (count, list) = (*made.count.get() as usize, *made.list.get());
            assert!((*list.add(count)).is_null());
            (0..count)
                .map(|i| CStr::from_ptr(*list.add(i)).to_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        }
    };
    let some = title_argv("victory.exe", &["-skipToIIS".into(), "-x=1".into()]);
    assert_eq!(read(&some), ["victory.exe", "-skipToIIS", "-x=1"]);
    assert_eq!(read(&title_argv("victory.exe", &[])), ["victory.exe"]);
    // What the title is given: the same list every time.
    assert_eq!(__p___argc(), __p___argc());
    // SAFETY: as above.
    unsafe { assert_eq!((*__p___argc(), (**__p___argv()).is_null()), (1, false)) };
}

fn w(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// The command line reads back, as the host splits one, to the same
/// list as the title's argv, and has none of our own options.
#[cfg(windows)]
#[test]
fn the_command_line_reads_back_as_the_title_arguments() {
    use windows_sys::Win32::UI::Shell::CommandLineToArgvW;
    let split = |line: &[u16]| -> Vec<String> {
        let mut count = 0;
        // SAFETY: a NUL-terminated line; the list is freed below.
        unsafe {
            let list = CommandLineToArgvW(line.as_ptr(), &mut count);
            assert!(!list.is_null());
            let args = (0..count as usize).map(|i| wide(*list.add(i))).collect();
            windows_sys::Win32::Foundation::LocalFree(list.cast());
            args
        }
    };
    let program = r"C:\Program Files\victory\victory.exe";
    #[rustfmt::skip]
    let args: Vec<String> = [
        "-skipToIIS", "", "a b", "say \"hi\"", r"C:\dir\", r"C:\dir with space\",
        r"back\\slash", r#"x\"y"#, "tab\there", r"trailing\\",
    ]
    .map(String::from)
    .into();
    let line = command_line(program, &args);
    let mut expected = vec![program.to_owned()];
    expected.extend(args.iter().cloned());
    assert_eq!(split(&w(&line)), expected, "{line}");
    assert_eq!(command_line("victory.exe", &[]), "victory.exe");

    // What the title is given: the same pointer every time, the same
    // list as argv, and nothing of ours.
    assert_eq!(GetCommandLineA(), GetCommandLineA());
    assert_eq!(GetCommandLineW(), GetCommandLineW());
    // SAFETY: NUL-terminated, kept for the whole run.
    let (narrow, wide_line) = unsafe { (CStr::from_ptr(GetCommandLineA()), GetCommandLineW()) };
    let given = split(&w(&wide(wide_line)));
    assert_eq!(split(&w(narrow.to_str().unwrap())), given);
    // SAFETY: as in `the_title_gets_its_own_arguments`.
    let argv: Vec<String> = unsafe {
        let list = *__p___argv();
        (0..*__p___argc() as usize)
            .map(|i| CStr::from_ptr(*list.add(i)).to_string_lossy().into_owned())
            .collect()
    };
    assert_eq!(given, argv);
    for ours in ["play", "--res", "--dlss", "--fps"] {
        assert!(!given[1..].iter().any(|a| a == ours), "{ours} in {given:?}");
    }
    let dll = "api-ms-win-core-processenvironment-l1-1-0.dll";
    assert_eq!(
        crate::registry::lookup(dll, "GetCommandLineA"),
        Some(GetCommandLineA as *const () as usize)
    );
}

/// The narrow command line is in the ANSI code page, as the host
/// encodes it, and reads back to the wide one where the code page has
/// every character; ASCII is unchanged, and a NUL ends the line.
#[cfg(windows)]
#[test]
fn the_narrow_command_line_is_in_the_ansi_code_page() {
    use windows_sys::Win32::Globalization::{
        CP_ACP, GetACP, MultiByteToWideChar, WideCharToMultiByte,
    };
    let line = command_line(r"C:\victory.exe", &["-name=Zoë".into(), "日本".into()]);
    let wide = w(&line);
    let narrow = host::ansi(&wide);
    let (mut expected, mut defaulted) = (vec![0u8; 256], 0);
    let null = std::ptr::null();
    // SAFETY: a NUL-terminated line into a buffer of 256 bytes.
    let len = unsafe {
        let out = expected.as_mut_ptr();
        WideCharToMultiByte(CP_ACP, 0, wide.as_ptr(), -1, out, 256, null, &mut defaulted)
    };
    assert!(len > 0);
    expected.truncate(len as usize - 1);
    assert_eq!(narrow.as_bytes(), expected, "as the host encodes it");
    // SAFETY: reads the process's code page.
    if unsafe { GetACP() } != 65001 {
        assert_ne!(narrow.as_bytes(), line.as_bytes(), "not UTF-8");
    }
    if defaulted == 0 {
        let mut back = vec![0u16; 256];
        // SAFETY: a NUL-terminated string into a buffer of 256 units.
        let len = unsafe {
            let out = back.as_mut_ptr();
            MultiByteToWideChar(CP_ACP, 0, narrow.as_ptr().cast(), -1, out, 256)
        };
        assert_eq!(&back[..len as usize], wide, "round trip");
    }
    let ascii = r#"C:\victory.exe -skipToIIS "a b""#;
    assert_eq!(host::ansi(&w(ascii)).as_bytes(), ascii.as_bytes());
    assert_eq!(host::ansi(&w("a\0b")).as_bytes(), b"a");
}

#[cfg(windows)]
#[test]
fn host_lookups_by_name_get_our_overrides() {
    let kernel32 = GetModuleHandleW(w("kernel32.dll").as_ptr());
    assert!(!kernel32.is_null());
    let ours = crate::registry::lookup("kernel32.dll", "CreateFileW").unwrap();
    assert_eq!(
        GetProcAddress(kernel32, c"CreateFileW".as_ptr().cast()) as usize,
        ours
    );
    // A plain name stays the host's.
    let host = host::get_proc_address(kernel32, c"GetTickCount".as_ptr().cast());
    assert!(!host.is_null());
    assert_eq!(
        GetProcAddress(kernel32, c"GetTickCount".as_ptr().cast()),
        host
    );
    // Host DLLs outside the host policy do not exist for the title.
    assert!(LoadLibraryW(w("wininet.dll").as_ptr()).is_null());
    assert!(LoadLibraryA(c"C:\\Windows\\System32\\urlmon".as_ptr().cast()).is_null());
    assert!(GetModuleHandleW(w("WININET.DLL").as_ptr()).is_null());
    assert_eq!(
        // SAFETY: reads this thread's last error.
        unsafe { windows_sys::Win32::Foundation::GetLastError() },
        ERROR_MOD_NOT_FOUND
    );
    assert!(!LoadLibraryW(w("kernel32").as_ptr()).is_null());
    // By ordinal too (ws2_32 #4 is `connect`).
    let ws2 = LoadLibraryW(w("ws2_32.dll").as_ptr());
    assert_eq!(
        GetProcAddress(ws2, 4 as *const u8) as usize,
        crate::registry::lookup("ws2_32.dll", "connect").unwrap()
    );
    // Explicit System32 paths for allow-listed DLLs stay allowed.
    let sys32 = system32_dir().expect("System32 resolved from kernel32.dll");
    let sys_kernel32 = format!(r"{sys32}\kernel32.dll");
    assert_eq!(LoadLibraryW(w(&sys_kernel32).as_ptr()), kernel32);
    let verbatim_kernel32 = format!(r"\\?\{sys_kernel32}");
    assert_eq!(GetModuleHandleW(w(&verbatim_kernel32).as_ptr()), kernel32);
    // Datafile loads of allow-listed System32 DLLs still work with forced System32 search.
    let as_data = LoadLibraryExW(w("kernel32.dll").as_ptr(), std::ptr::null_mut(), 0x2);
    assert!(!as_data.is_null());
    assert_eq!(FreeLibrary(as_data), 1);
}

#[cfg(windows)]
#[test]
fn load_library_refuses_paths_outside_system32() {
    let dir = tempfile::tempdir().unwrap();
    let planted_wildcard = dir.path().join("vcruntime140_hijack.dll");
    let planted_exact = dir.path().join("dbghelp.dll");
    std::fs::copy(r"C:\Windows\System32\version.dll", &planted_wildcard).unwrap();
    std::fs::copy(r"C:\Windows\System32\version.dll", &planted_exact).unwrap();

    let sys32 = system32_dir().expect("System32 resolved from kernel32.dll");
    let bad_paths = [
        planted_wildcard.to_string_lossy().into_owned(),
        planted_exact.to_string_lossy().into_owned(),
        r"\\127.0.0.1\share\cabinet.dll".to_owned(),
        r"//127.0.0.1/share/cabinet.dll".to_owned(),
        r"vcruntime140\..\ws2_32.dll".to_owned(),
        r"vcruntime140/../wininet.dll".to_owned(),
        r".\dbghelp.dll".to_owned(),
        r"C:dbghelp.dll".to_owned(),
        format!(r"{sys32}\..\System32\kernel32.dll"),
        format!(r"{sys32}\kernel32.dll:stream"),
    ];
    for path in &bad_paths {
        assert!(
            LoadLibraryW(w(path).as_ptr()).is_null(),
            "LoadLibraryW should refuse {path}"
        );
        assert_eq!(
            // SAFETY: reads this thread's last error.
            unsafe { windows_sys::Win32::Foundation::GetLastError() },
            ERROR_MOD_NOT_FOUND,
            "{path}"
        );
        let narrow = std::ffi::CString::new(path.as_str()).unwrap();
        assert!(
            LoadLibraryA(narrow.as_ptr().cast()).is_null(),
            "LoadLibraryA should refuse {path}"
        );
        assert!(
            GetModuleHandleW(w(path).as_ptr()).is_null(),
            "GetModuleHandleW should refuse {path}"
        );
    }
}

/// Overrides served under an API set are found through the host DLL
/// the API set loads as: the window ones in user32, the registry ones
/// in kernelbase. `user32.dll` itself stays refused.
#[cfg(windows)]
#[test]
fn host_lookups_by_name_get_overrides_served_under_api_sets() {
    use windows_sys::Win32::System::LibraryLoader::LoadLibraryW as HostLoadLibraryW;
    let lookup = |dll, name| crate::registry::lookup(dll, name).unwrap();
    let window_set = "ext-ms-win-rtcore-ntuser-window-l1-1-0.dll";
    let window = lookup(window_set, "CreateWindowExW");
    let registry = lookup("api-ms-win-core-registry-l1-1-0.dll", "RegOpenKeyExW");
    // SAFETY: loads a system DLL.
    let user32 = unsafe { HostLoadLibraryW(w("user32.dll").as_ptr()) };
    assert!(!user32.is_null());
    let proc = |module, name: &CStr| GetProcAddress(module, name.as_ptr().cast()) as usize;
    assert_eq!(proc(user32, c"CreateWindowExW"), window);
    // What a title gets when it loads the API sets by name.
    let api_set = LoadLibraryW(w(window_set).as_ptr());
    assert_eq!(api_set, user32);
    let kernelbase = LoadLibraryW(w("api-ms-win-core-registry-l1-1-0.dll").as_ptr());
    assert_eq!(kernelbase, GetModuleHandleW(w("kernelbase.dll").as_ptr()));
    assert_eq!(proc(kernelbase, c"RegOpenKeyExW"), registry);
    let advapi32 = LoadLibraryW(w("advapi32.dll").as_ptr());
    assert_eq!(proc(advapi32, c"RegOpenKeyExW"), registry);
    // Names we do not override stay the host's.
    let host = host::get_proc_address(user32, c"GetSystemMetrics".as_ptr().cast());
    assert!(!host.is_null());
    assert_eq!(proc(user32, c"GetSystemMetrics"), host as usize);
    // Refused by name.
    assert!(LoadLibraryW(w("user32.dll").as_ptr()).is_null());
}

#[test]
fn title_dlls_and_pseudo_modules_are_found_by_name() {
    let base = 0x7100_0000_0000usize;
    runtime::set_image_path(base, std::path::Path::new(r"C:\title\Mapped.dll"));
    runtime::set_title_dll_loader(Box::new(|file| match file {
        "late.dll" => Ok(Some(0x7200_0000_0000)),
        "broken.dll" => Err("bad image".into()),
        _ => Ok(None),
    }));
    let mapped = base as *mut c_void;
    assert_eq!(GetModuleHandleW(w("MAPPED").as_ptr()), mapped);
    assert_eq!(GetModuleHandleA(c"sub\\mapped.dll".as_ptr().cast()), mapped);
    assert_eq!(LoadLibraryW(w("mapped.dll").as_ptr()), mapped);
    assert_eq!(FreeLibrary(mapped), 1, "title images stay loaded");

    // Not mapped yet: `LoadLibrary` maps it, `GetModuleHandle` does not.
    assert!(GetModuleHandleW(w("late.dll").as_ptr()).is_null());
    assert_eq!(
        LoadLibraryA(c"late".as_ptr().cast()) as usize,
        0x7200_0000_0000
    );
    assert!(LoadLibraryA(c"broken.dll".as_ptr().cast()).is_null());
    // As data it runs no code, so it is not mapped by us (no title
    // folder here, so nothing is loaded).
    let data = LoadLibraryExW(w("late.dll").as_ptr(), std::ptr::null_mut(), 0x2);
    assert_ne!(data as usize, 0x7200_0000_0000);

    let runtime = LoadLibraryA(c"xgameruntime.dll".as_ptr().cast());
    assert!(!runtime.is_null());
    assert_eq!(GetModuleHandleW(w("XGameRuntime.dll").as_ptr()), runtime);
}

/// A probe of one of the title's DLLs that is not mapped yet fails as
/// the host's would (`NULL`, `ERROR_MOD_NOT_FOUND`) without being taken
/// for a refused host DLL; host DLLs outside the policy still are.
#[cfg(windows)]
#[test]
fn a_title_dll_not_loaded_yet_is_not_refused() {
    use windows_sys::Win32::Foundation::{GetLastError, SetLastError};
    let folder = tempfile::tempdir().unwrap();
    let name = "amd_fidelityfx_upscaler_xbox.dll";
    std::fs::write(folder.path().join(name), b"").unwrap();
    std::fs::create_dir(folder.path().join("folder.dll")).unwrap();
    let dir = Some(folder.path());
    assert_eq!(resolve(name, Ask::Probe, dir), Found::NotLoaded);
    let upper = dll_file("AMD_FidelityFX_Upscaler_Xbox");
    assert_eq!(resolve(&upper, Ask::Probe, dir), Found::NotLoaded);
    let refused = |file, dir| resolve(file, Ask::Probe, dir) == Found::Refused;
    assert!(refused("folder.dll", dir), "a folder");
    assert!(refused(name, None), "no title yet");
    assert_eq!(resolve("wininet.dll", Ask::Probe, dir), Found::Refused);
    // A load the title DLL loader turned down stays refused.
    assert_eq!(resolve(name, Ask::Load, dir), Found::Refused);

    // SAFETY: this thread's last error.
    unsafe { SetLastError(0) };
    assert!(matches!(answer(name, Found::NotLoaded), ModuleLookup::Resolved(p) if p.is_null()));
    // SAFETY: as above.
    assert_eq!(unsafe { GetLastError() }, ERROR_MOD_NOT_FOUND);
    assert!(!REFUSED.lock().unwrap().iter().any(|f| f == name));
    assert!(matches!(answer("kernel32.dll", Found::Host), ModuleLookup::Host(_)));
}

/// A load as data or resources of one of the title's DLLs that is not
/// mapped goes to the host, from the title's folder, with the title's
/// flags; a load that runs code and a probe do not.
#[cfg(windows)]
#[test]
fn title_dlls_load_as_data_from_the_title_folder() {
    use windows_sys::Win32::Foundation::FreeLibrary as HostFreeLibrary;
    use windows_sys::Win32::System::LibraryLoader::FindResourceW;
    let folder = tempfile::tempdir().unwrap();
    // Any DLL with resources stands in for the title's.
    let system = std::env::var_os("SystemRoot").unwrap();
    let source = std::path::Path::new(&system).join(r"System32\version.dll");
    let name = "title_resources.dll";
    std::fs::copy(source, folder.path().join(name)).unwrap();
    let dir = Some(folder.path());
    let path = folder.path().join(name);
    for flags in [0x2, 0x20, 0x40, 0x22] {
        let found = resolve(name, Ask::library(flags), dir);
        assert_eq!(found, Found::DataFile(path.clone(), flags));
    }
    // LOAD_WITH_ALTERED_SEARCH_PATH runs code.
    assert_eq!(Ask::library(0x8), Ask::Load);
    assert_eq!(resolve(name, Ask::Load, dir), Found::Refused);
    assert_eq!(resolve(name, Ask::Probe, dir), Found::NotLoaded);
    assert_eq!(resolve("wininet.dll", Ask::Data(0x2), dir), Found::Refused);

    // The host loads the file as an image resource: its version
    // resource (RT_VERSION 16, id 1) is there.
    let found = resolve(name, Ask::library(0x20), dir);
    let ModuleLookup::Resolved(module) = answer(name, found) else { panic!("a data file is loaded") };
    assert!(!module.is_null());
    // `MAKEINTRESOURCE`: an integer resource name.
    let id = |n: usize| std::ptr::without_provenance::<u16>(n);
    // SAFETY: a module the host loaded; integer resource names.
    unsafe {
        assert!(!FindResourceW(module, id(1), id(16)).is_null());
        assert_ne!(HostFreeLibrary(module), 0);
    }
}

/// No buffer: nothing written, the error says it was too small.
#[test]
fn a_title_image_name_into_no_buffer() {
    let base = 0x7300_0000_0000;
    runtime::set_image_path(base, std::path::Path::new(r"C:\title\game.exe"));
    let module = base as *mut c_void;
    assert_eq!(GetModuleFileNameW(module, std::ptr::null_mut(), 0), 0);
    assert_eq!(GetModuleFileNameA(module, std::ptr::null_mut(), 0), 0);
    #[cfg(windows)]
    {
        // SAFETY: reads this thread's last error.
        let last = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        assert_eq!(last, ERROR_INSUFFICIENT_BUFFER);
    }
}
