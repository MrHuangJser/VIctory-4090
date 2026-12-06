use std::sync::{Arc, Mutex};

/// An executable the 1440p patch does not know is told what starts without it, the 4K
/// picture or the Series S profile, and not "DLSS off", which does not help (#1300).
#[test]
fn a_changed_executable_is_told_what_starts_without_the_patch() {
    let dir = std::env::temp_dir().join(format!("victory-changed-exe-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("game_scarlett_master.exe");
    std::fs::write(&exe, b"not the retail build").unwrap();
    let told = super::changed_copy(&exe);
    assert!(told.contains(&exe.display().to_string()) && told.contains("restore it"), "{told}");
    assert!(told.contains("3840x2160") && told.contains("SERIES S"), "{told}");
    assert!(!told.contains("DLSS off") && !told.contains("1080p class"), "{told}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn loader_lock_is_reentrant_and_exclusive() {
    let lock = Arc::new(super::LoaderLock::default());
    assert_eq!(lock.hold(|| lock.hold(|| 7)), 7);
    let order = Arc::new(Mutex::new(Vec::new()));
    let other = lock.hold(|| {
        let (theirs, their_order) = (lock.clone(), order.clone());
        let other = std::thread::spawn(move || {
            theirs.hold(|| their_order.lock().unwrap().push(2));
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        order.lock().unwrap().push(1);
        other
    });
    other.join().unwrap();
    assert_eq!(*order.lock().unwrap(), [1, 2]);
}

/// Without DLSS the title's own FidelityFX upscales: never at a Series X
/// output, and on Series S only from 1280x720 or 1920x1080.
#[test]
fn the_titles_own_upscaler_gets_only_sizes_it_takes() {
    use super::upscaler_mode;
    use victory_hle::streamline::Mode;
    let all = [Mode::Dlaa, Mode::Quality, Mode::Balanced, Mode::Performance, Mode::UltraPerformance];
    for mode in all {
        // Nothing needs the path: it is not patched in.
        for (dlss, series_s) in [(false, false), (true, false), (false, true), (true, true)] {
            assert_eq!(upscaler_mode(false, dlss, series_s, mode), (None, None));
        }
        // DLSS takes the upscalings: the scale asked, on both consoles.
        assert_eq!(upscaler_mode(true, true, false, mode), (Some(mode), None));
        assert_eq!(upscaler_mode(true, true, true, mode), (Some(mode), None));
        // Series X without DLSS: left out, and said why.
        let (x, why) = upscaler_mode(true, false, false, mode);
        assert_eq!(x, None);
        assert!(why.is_some_and(|w| w.contains("Series X")), "{why:?}");
        // Series S without DLSS: a scene its tables take.
        let (s, why) = upscaler_mode(true, false, true, mode);
        let s = s.expect("patched in on Series S");
        assert!(matches!(s, Mode::Dlaa | Mode::Quality), "{mode:?} -> {s:?}");
        assert!([[1920, 1080], [1280, 720]].contains(&s.render_size([1920, 1080])), "{s:?}");
        assert_eq!(why.is_some(), s != mode, "{mode:?}");
    }
}

#[test]
fn cpu_feature_check_matches_host() {
    let skip = std::env::var(super::SKIP_CPU_CHECK_ENV).ok();
    #[cfg(target_arch = "x86_64")]
    let expected_ok =
        std::arch::is_x86_feature_detected!("avx2") || skip.as_deref() == Some("1");
    #[cfg(not(target_arch = "x86_64"))]
    let expected_ok = true;
    assert_eq!(super::check_cpu_features().is_ok(), expected_ok);
}
