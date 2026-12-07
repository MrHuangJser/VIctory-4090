use super::*;

#[test]
fn launcher_config_toml_round_trip() {
    let mut cfg = LauncherConfig {
        game_exe: r"D:\Games\title\sample_title.exe".to_owned(),
        dlss_mode: "balanced".to_owned(),
        framegen_mult: 2,
        ..Default::default()
    };
    cfg.hud.cpu_mode = "physical".to_owned();
    cfg.custom_env.push(EnvOverride {
        enabled: true,
        key: "VICTORY_LOG".to_owned(),
        value: "info".to_owned(),
    });
    let text = toml::to_string_pretty(&cfg).unwrap();
    let parsed: LauncherConfig = toml::from_str(&text).unwrap();
    assert_eq!(cfg, parsed);
}

#[test]
fn build_launch_env_respects_hwrt_dlss_hud_and_custom_overrides() {
    let mut cfg = LauncherConfig {
        res_preset: "2560x1440".to_owned(),
        dlss_mode: "quality".to_owned(),
        dlss_preset: "k".to_owned(),
        framegen_mult: 2,
        framegen_type: "dlss".to_owned(),
        rt_mode: RtMode::HwRt,
        ..Default::default()
    };
    cfg.hud.enabled = true;
    cfg.hud.position = "top-right".to_owned();
    cfg.hud.cpu_mode = "logical".to_owned();
    cfg.custom_env.push(EnvOverride {
        enabled: true,
        key: "VICTORY_AMBIENT_AIR".to_owned(),
        value: "2.0".to_owned(),
    });
    let env = cfg.build_launch_env(Some(Path::new(r"C:\sl")), None, None);
    assert_eq!(env.get("VICTORY_NATIVE_1440P").map(String::as_str), Some("1"));
    assert_eq!(env.get("VICTORY_NATIVE_SIZE").map(String::as_str), Some("2560x1440"));
    assert_eq!(env.get("VICTORY_HW_RT").map(String::as_str), Some("1"));
    assert_eq!(env.get("VICTORY_DLSS_MODE").map(String::as_str), Some("quality"));
    assert_eq!(env.get("VICTORY_DLSS_PRESET").map(String::as_str), Some("k"));
    assert_eq!(env.get("VICTORY_FRAMEGEN").map(String::as_str), Some("1"));
    assert_eq!(env.get("VICTORY_FRAMEGEN_X").map(String::as_str), Some("2"));
    assert_eq!(env.get("VICTORY_HUD").map(String::as_str), Some("1"));
    assert_eq!(env.get("VICTORY_HUD_POS").map(String::as_str), Some("top-right"));
    // Default HUD CPU mode (`logical`) and default all-6 items are omitted.
    assert_eq!(env.get("VICTORY_HUD_CPU_MODE"), None);
    assert_eq!(env.get("VICTORY_HUD_ITEMS"), None);
    // Built-in production defaults (`FAST_FLOAT=188`, `NAN_SCRUB=1`, `EARLY_DEPTH=1`,
    // `THIN=1`, `SUBMIT_SPLIT=1`, `OFF_TITLE_CCD=vcache_all`, `SEND_BAR=1`, `WC_BAR=1`,
    // `NARROW_BARRIERS=1`, `SHADOW_FILE=1`, `LEAVE_OUT`, `TEXTURE_NO_WAIT=1`,
    // `WC_NO_BACK=1`, `HW_RT_TUNE_FLAGS=1`) are omitted on default Rtx4090 preset.
    assert_eq!(env.get("VICTORY_CONSOLE"), None);
    assert_eq!(env.get("VICTORY_AMBIENT"), None);
    assert_eq!(env.get("VICTORY_FAST_FLOAT"), None);
    assert_eq!(env.get("VICTORY_NAN_SCRUB"), None);
    assert_eq!(env.get("VICTORY_EARLY_DEPTH"), None);
    assert_eq!(env.get("VICTORY_HW_RT_TUNE_FLAGS"), None);
    assert_eq!(env.get("VICTORY_PERF_SUMMARY"), None);
    assert_eq!(env.get("VICTORY_THIN"), None);
    assert_eq!(env.get("VICTORY_SUBMIT_SPLIT"), None);
    assert_eq!(env.get("VICTORY_WIDE_THREADS"), None);
    assert_eq!(env.get("VICTORY_PIPELINE_WORKERS"), None);
    assert!(env.len() <= 20, "slim launch env expected <=20 keys, got {}: {:?}", env.len(), env.keys().collect::<Vec<_>>());
    // Custom override beats GUI field.
    assert_eq!(env.get("VICTORY_AMBIENT_AIR").map(String::as_str), Some("2.0"));

    // Balanced preset explicitly opts out of split/ReBAR/shadow-file production defaults.
    cfg.tuning = EngineTuning::for_preset(PerfPreset::Balanced);
    let bal_env = cfg.build_launch_env(Some(Path::new(r"C:\sl")), None, None);
    assert_eq!(bal_env.get("VICTORY_THIN"), None);
    assert_eq!(bal_env.get("VICTORY_SUBMIT_SPLIT").map(String::as_str), Some("0"));
    assert_eq!(bal_env.get("VICTORY_OFF_TITLE_CCD").map(String::as_str), Some("0"));
    assert_eq!(bal_env.get("VICTORY_SEND_BAR").map(String::as_str), Some("0"));
    assert_eq!(bal_env.get("VICTORY_WC_BAR").map(String::as_str), Some("0"));
    assert_eq!(bal_env.get("VICTORY_SHADOW_FILE").map(String::as_str), Some("0"));

    // Safe preset explicitly disables fast-float and all aggressive engine defaults;
    // disabling nan_scrub emits `0`, and disabling leave_out_passes emits `0`.
    cfg.tuning = EngineTuning::for_preset(PerfPreset::Safe);
    cfg.tuning.leave_out_passes = false;
    cfg.nan_scrub = false;
    let safe_env = cfg.build_launch_env(Some(Path::new(r"C:\sl")), None, None);
    assert_eq!(safe_env.get("VICTORY_FAST_FLOAT").map(String::as_str), Some("0"));
    assert_eq!(safe_env.get("VICTORY_NAN_SCRUB").map(String::as_str), Some("0"));
    assert_eq!(safe_env.get("VICTORY_THIN").map(String::as_str), Some("0"));
    assert_eq!(safe_env.get("VICTORY_NARROW_BARRIERS").map(String::as_str), Some("0"));
    assert_eq!(safe_env.get("VICTORY_WC_NO_BACK").map(String::as_str), Some("0"));
    assert_eq!(safe_env.get("VICTORY_LEAVE_OUT").map(String::as_str), Some("0"));
}

#[test]
fn resolution_math_matches_dlss_modes() {
    let mut cfg = LauncherConfig {
        res_preset: "2560x1440".to_owned(),
        dlss_mode: "quality".to_owned(),
        ..Default::default()
    };
    let (ow, oh, rw, rh, _) = cfg.compute_resolutions();
    assert_eq!((ow, oh, rw, rh), (2560, 1440, 1707, 960));

    cfg.dlss_mode = "off".to_owned();
    let (ow, oh, rw, rh, _) = cfg.compute_resolutions();
    assert_eq!((ow, oh, rw, rh), (2560, 1440, 2560, 1440));
}

#[test]
fn framegen_with_dlss_off_auto_enables_dlss_on_series_x() {
    // 1440p + DLSS off + DLSS FG 2x -> auto-enables DLSS DLAA (100% native)
    let mut cfg = LauncherConfig {
        console: "series-x".to_owned(),
        res_preset: "2560x1440".to_owned(),
        dlss_mode: "off".to_owned(),
        framegen_mult: 2,
        framegen_type: "dlss".to_owned(),
        ..Default::default()
    };
    assert_eq!(cfg.effective_dlss_mode(), ("dlaa".to_owned(), true));
    let env = cfg.build_launch_env(Some(Path::new(r"C:\sl")), None, None);
    assert_eq!(env.get("VICTORY_DLSS").map(String::as_str), Some("1"));
    assert_eq!(env.get("VICTORY_DLSS_MODE").map(String::as_str), Some("dlaa"));
    assert_eq!(env.get("VICTORY_FRAMEGEN").map(String::as_str), Some("1"));
    assert_eq!(env.get("VICTORY_FRAMEGEN_X").map(String::as_str), Some("2"));
    assert_eq!(env.get("VICTORY_STREAMLINE_DIR").map(String::as_str), Some(r"C:\sl"));

    // 4K + DLSS off + DLSS FG 2x -> promotes to Quality (4K full-size exceeds RT heap)
    cfg.res_preset = "3840x2160".to_owned();
    assert_eq!(cfg.effective_dlss_mode(), ("quality".to_owned(), true));
    let env4k = cfg.build_launch_env(Some(Path::new(r"C:\sl")), None, None);
    assert_eq!(env4k.get("VICTORY_DLSS").map(String::as_str), Some("1"));
    assert_eq!(env4k.get("VICTORY_DLSS_MODE").map(String::as_str), Some("quality"));

    // 1440p + DLSS off + FSR 3 FG 2x -> promotes to Quality (FSR 3 FG requires upscaling)
    cfg.res_preset = "2560x1440".to_owned();
    cfg.framegen_type = "fsr".to_owned();
    assert_eq!(cfg.effective_dlss_mode(), ("quality".to_owned(), true));
    let env_fsr = cfg.build_launch_env(Some(Path::new(r"C:\sl")), Some(Path::new(r"C:\ffx")), None);
    assert_eq!(env_fsr.get("VICTORY_DLSS").map(String::as_str), Some("1"));
    assert_eq!(env_fsr.get("VICTORY_DLSS_MODE").map(String::as_str), Some("quality"));
    assert_eq!(env_fsr.get("VICTORY_FSR_FRAMEGEN").map(String::as_str), Some("1"));

    // Series S does NOT force DLSS when user leaves DLSS off
    cfg.console = "series-s".to_owned();
    cfg.framegen_type = "dlss".to_owned();
    assert_eq!(cfg.effective_dlss_mode(), ("off".to_owned(), false));
}
