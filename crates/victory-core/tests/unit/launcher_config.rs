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
    // `WC_NO_BACK=1`, `HW_RT_TUNE_FLAGS=1`) are omitted on default `RunMode::Optimal`.
    assert_eq!(env.get("VICTORY_CONSOLE"), None);
    assert_eq!(env.get("VICTORY_AMBIENT"), None);
    assert_eq!(env.get("VICTORY_WATER_LIGHT"), None);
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

    // Turning RT off automatically supplies stand-in ambient defaults (`0.8` / `1.5`),
    // while `custom_env` still overrides them cleanly.
    cfg.rt_mode = RtMode::Off;
    let off_env = cfg.build_launch_env(Some(Path::new(r"C:\sl")), None, None);
    assert_eq!(off_env.get("VICTORY_BVH_MISS").map(String::as_str), Some("1"));
    assert_eq!(off_env.get("VICTORY_AMBIENT").map(String::as_str), Some("0.8"));
    assert_eq!(off_env.get("VICTORY_AMBIENT_AIR").map(String::as_str), Some("2.0"));

    // Safe run mode explicitly disables aggressive engine and float defaults.
    cfg.rt_mode = RtMode::HwRt;
    cfg.run_mode = RunMode::Safe;
    let safe_env = cfg.build_launch_env(Some(Path::new(r"C:\sl")), None, None);
    assert_eq!(safe_env.get("VICTORY_FAST_FLOAT").map(String::as_str), Some("0"));
    assert_eq!(safe_env.get("VICTORY_THIN").map(String::as_str), Some("0"));
    assert_eq!(safe_env.get("VICTORY_SUBMIT_SPLIT").map(String::as_str), Some("0"));
    assert_eq!(safe_env.get("VICTORY_OFF_TITLE_CCD").map(String::as_str), Some("0"));
    assert_eq!(safe_env.get("VICTORY_SEND_BAR").map(String::as_str), Some("0"));
    assert_eq!(safe_env.get("VICTORY_WC_BAR").map(String::as_str), Some("0"));
    assert_eq!(safe_env.get("VICTORY_NARROW_BARRIERS").map(String::as_str), Some("0"));
    assert_eq!(safe_env.get("VICTORY_WC_NO_BACK").map(String::as_str), Some("0"));
}

#[test]
fn legacy_toml_with_removed_rt_and_tuning_fields_loads_cleanly() {
    let legacy = r#"
console = "series-x"
res_preset = "2560x1440"
rt_mode = "hw-rt"
ambient = "0.8"
ambient_air = "1.5"
water_light = true
nan_scrub = true

[tuning]
preset = "rtx4090"
thin_lists = true
submit_split = true
rebar_direct = true
narrow_barriers = true
shadow_file = true
leave_out_passes = true
texture_no_wait = true
wc_no_back = true
"#;
    let parsed: LauncherConfig = toml::from_str(legacy).expect("legacy TOML must still deserialize");
    assert_eq!(parsed.rt_mode, RtMode::HwRt);
    assert_eq!(parsed.run_mode, RunMode::Optimal);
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

    // 4K + explicit DLAA -> keeps DLAA and expands RT heap + scene pool for true 3840x2160 render
    cfg.res_preset = "3840x2160".to_owned();
    cfg.dlss_mode = "dlaa".to_owned();
    assert_eq!(cfg.effective_dlss_mode(), ("dlaa".to_owned(), false));
    let env4k_dlaa = cfg.build_launch_env(Some(Path::new(r"C:\sl")), None, None);
    assert_eq!(env4k_dlaa.get("VICTORY_DLSS_MODE").map(String::as_str), Some("dlaa"));
    assert_eq!(env4k_dlaa.get("VICTORY_RT_HEAP_MB").map(String::as_str), Some("3840"));
    assert_eq!(env4k_dlaa.get("VICTORY_SCENE_POOL_MB").map(String::as_str), Some("2048"));

    // 4K + DLSS off + DLSS FG 2x -> promotes to Quality (4K full-size exceeds RT heap)
    cfg.dlss_mode = "off".to_owned();
    cfg.res_preset = "3840x2160".to_owned();
    assert_eq!(cfg.effective_dlss_mode(), ("quality".to_owned(), true));
    let env4k = cfg.build_launch_env(Some(Path::new(r"C:\sl")), None, None);
    assert_eq!(env4k.get("VICTORY_DLSS").map(String::as_str), Some("1"));
    assert_eq!(env4k.get("VICTORY_DLSS_MODE").map(String::as_str), Some("quality"));
    assert_eq!(env4k.get("VICTORY_RT_HEAP_MB"), None);
    assert_eq!(env4k.get("VICTORY_SCENE_POOL_MB"), None);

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

#[test]
fn ui_language_round_trip_and_aliases() {
    assert_eq!(LauncherConfig::default().language, UiLanguage::Zh);
    assert_eq!(UiLanguage::Zh.toggle(), UiLanguage::En);
    assert_eq!(UiLanguage::En.toggle(), UiLanguage::Zh);

    // Missing `language` in older TOML files defaults cleanly to Chinese.
    let legacy: LauncherConfig = toml::from_str("console = \"series-x\"\n").unwrap();
    assert_eq!(legacy.language, UiLanguage::Zh);

    // English serialization & alias parsing.
    let mut cfg = LauncherConfig {
        language: UiLanguage::En,
        ..Default::default()
    };
    let text = toml::to_string_pretty(&cfg).unwrap();
    assert!(text.contains("language = \"en\""));
    let parsed: LauncherConfig = toml::from_str(&text).unwrap();
    assert_eq!(parsed.language, UiLanguage::En);

    let alias: LauncherConfig = toml::from_str("language = \"en-US\"\n").unwrap();
    assert_eq!(alias.language, UiLanguage::En);

    // Language is UI-only and never leaks into VICTORY_* launch env.
    cfg.language = UiLanguage::En;
    let env = cfg.build_launch_env(None, None, None);
    assert!(env.len() <= 38);
}

#[test]
fn gfx_preset_emits_env_and_auto_expands_budgets_for_high_and_ultra() {
    let mut cfg = LauncherConfig::default();
    let base_env = cfg.build_launch_env(None, None, None);
    assert_eq!(base_env.get("VICTORY_GFX_PRESET"), None);
    assert_eq!(base_env.get("VICTORY_GFX_LIVE_RESET"), None);
    assert_eq!(base_env.get("VICTORY_RT_HEAP_MB"), None);

    cfg.gfx_preset = "ultra".to_owned();
    cfg.gfx_live_reset = true;
    let ultra_env = cfg.build_launch_env(None, None, None);
    assert_eq!(ultra_env.get("VICTORY_GFX_PRESET").map(String::as_str), Some("ultra"));
    assert_eq!(ultra_env.get("VICTORY_GFX_LIVE_RESET").map(String::as_str), Some("1"));
    assert_eq!(ultra_env.get("VICTORY_RT_HEAP_MB").map(String::as_str), Some("3840"));
    assert_eq!(ultra_env.get("VICTORY_SCENE_POOL_MB").map(String::as_str), Some("2048"));

    cfg.gfx_preset = "performance".to_owned();
    cfg.gfx_live_reset = false;
    let perf_env = cfg.build_launch_env(None, None, None);
    assert_eq!(perf_env.get("VICTORY_GFX_PRESET").map(String::as_str), Some("performance"));
    assert_eq!(perf_env.get("VICTORY_GFX_LIVE_RESET"), None);
    assert_eq!(perf_env.get("VICTORY_RT_HEAP_MB"), None);
}

#[test]
fn record_video_and_live_dlss_fg_standby_env_behaviour() {
    let mut cfg = LauncherConfig {
        home_dir: r"D:\victory-home".to_owned(),
        dlss_mode: "off".to_owned(),
        framegen_mult: 0,
        framegen_type: "dlss".to_owned(),
        record_video: false,
        ..Default::default()
    };
    // Default record_video is off -> no GPU record vars; with both DLSS and FG
    // OFF, Streamline is NOT armed so the title runs its own jitter-free native TAA.
    let env = cfg.build_launch_env(Some(Path::new(r"C:\sl")), None, None);
    assert_eq!(env.get("VICTORY_GPU_RECORD"), None);
    assert_eq!(env.get("VICTORY_DLSS"), None);
    assert_eq!(env.get("VICTORY_DLSS_START_OFF"), None);
    assert_eq!(env.get("VICTORY_FRAMEGEN"), None);

    // Enabling DLSS at launch still arms FG standby (`X=0`) for live FG toggling.
    cfg.dlss_mode = "quality".to_owned();
    let dlss_env = cfg.build_launch_env(Some(Path::new(r"C:\sl")), None, None);
    assert_eq!(dlss_env.get("VICTORY_DLSS").map(String::as_str), Some("1"));
    assert_eq!(dlss_env.get("VICTORY_FRAMEGEN").map(String::as_str), Some("1"));
    assert_eq!(dlss_env.get("VICTORY_FRAMEGEN_X").map(String::as_str), Some("0"));
    cfg.dlss_mode = "off".to_owned();

    // Enabling record_video emits CQ=20 HEVC NVENC recording into `<home>/videos`.
    cfg.record_video = true;
    let rec_env = cfg.build_launch_env(Some(Path::new(r"C:\sl")), None, None);
    assert_eq!(
        rec_env.get("VICTORY_GPU_RECORD").map(String::as_str),
        Some(r"D:\victory-home\videos")
    );
    assert_eq!(rec_env.get("VICTORY_GPU_RECORD_CODEC").map(String::as_str), Some("hevc"));
    assert_eq!(rec_env.get("VICTORY_GPU_RECORD_CQ").map(String::as_str), Some("20"));
    assert_eq!(rec_env.get("VICTORY_GPU_RECORD_FPS").map(String::as_str), Some("60"));

    // Explicit `VICTORY_DLSS_LIVE=1` opts into Streamline standby even when starting OFF.
    cfg.custom_env.push(EnvOverride {
        enabled: true,
        key: "VICTORY_DLSS_LIVE".to_owned(),
        value: "1".to_owned(),
    });
    let live_env = cfg.build_launch_env(Some(Path::new(r"C:\sl")), None, None);
    assert_eq!(live_env.get("VICTORY_DLSS").map(String::as_str), Some("1"));
    assert_eq!(live_env.get("VICTORY_DLSS_START_OFF").map(String::as_str), Some("1"));
    assert_eq!(live_env.get("VICTORY_FRAMEGEN").map(String::as_str), Some("1"));
    assert_eq!(live_env.get("VICTORY_FRAMEGEN_X").map(String::as_str), Some("0"));
}

#[test]
fn skip_intro_defaults_true_round_trips_and_emits_only_title_args() {
    let mut cfg = LauncherConfig::default();
    assert!(cfg.skip_intro);
    assert_eq!(cfg.title_args(), vec!["-skipToIIS".to_owned()]);
    // Must NOT emit `VICTORY_SKIP_BINK`: stubbing non-looping Bink movies breaks
    // in-game cutscenes and phone video planes with uninitialized VRAM static.
    let env = cfg.build_launch_env(None, None, None);
    assert_eq!(env.get("VICTORY_SKIP_BINK"), None);

    // Legacy TOML omitting `skip_intro` defaults to true.
    let legacy: LauncherConfig = toml::from_str("console = \"series-x\"\n").unwrap();
    assert!(legacy.skip_intro);

    // Disabling `skip_intro` round-trips cleanly and clears `title_args()`.
    cfg.skip_intro = false;
    let text = toml::to_string_pretty(&cfg).unwrap();
    assert!(text.contains("skip_intro = false"));
    let parsed: LauncherConfig = toml::from_str(&text).unwrap();
    assert!(!parsed.skip_intro);
    assert!(parsed.title_args().is_empty());
    let off_env = parsed.build_launch_env(None, None, None);
    assert_eq!(off_env.get("VICTORY_SKIP_BINK"), None);
}

#[test]
fn dlc_entitlement_toggles_round_trip_and_emit_victory_owned() {
    let mut cfg = LauncherConfig::default();
    assert!(!cfg.ultimate_edition);
    assert!(!cfg.vice_city_pack);
    assert_eq!(cfg.build_launch_env(None, None, None).get("VICTORY_OWNED"), None);

    cfg.ultimate_edition = true;
    assert_eq!(
        cfg.build_launch_env(None, None, None).get("VICTORY_OWNED").map(String::as_str),
        Some("9PN4LLBR8RCH")
    );

    cfg.ultimate_edition = false;
    cfg.vice_city_pack = true;
    assert_eq!(
        cfg.build_launch_env(None, None, None).get("VICTORY_OWNED").map(String::as_str),
        Some("9PLVSSH8849X")
    );

    cfg.ultimate_edition = true;
    cfg.vice_city_pack = true;
    let text = toml::to_string_pretty(&cfg).unwrap();
    let parsed: LauncherConfig = toml::from_str(&text).unwrap();
    assert!(parsed.ultimate_edition);
    assert!(parsed.vice_city_pack);
    assert_eq!(
        parsed.build_launch_env(None, None, None).get("VICTORY_OWNED").map(String::as_str),
        Some("9PN4LLBR8RCH,9PLVSSH8849X")
    );

    // Explicit `custom_env` override wins over GUI toggles.
    cfg.custom_env.push(EnvOverride {
        enabled: true,
        key: "VICTORY_OWNED".to_owned(),
        value: "9CUSTOMID0000".to_owned(),
    });
    assert_eq!(
        cfg.build_launch_env(None, None, None).get("VICTORY_OWNED").map(String::as_str),
        Some("9CUSTOMID0000")
    );
}

#[test]
fn built_in_trainer_does_not_inherit_legacy_scripts_or_override_keys() {
    let old = "[script_runtime]\nenabled=true\ndir='obsolete'\n";
    let mut cfg: LauncherConfig = toml::from_str(old).unwrap();
    assert!(cfg.legacy_runtime.as_ref().unwrap().enabled);
    assert!(!cfg.trainer.enabled);
    for key in
        ["victory_script_runtime_dir", "VICTORY_TRAINER", "VICTORY_LAUNCH_SESSION", "VICTORY_MFG_UNLOCKER_DLL"]
    {
        cfg.custom_env.push(EnvOverride { key: key.into(), value: "obsolete".into(), enabled: true });
    }
    let env = cfg.build_launch_env(None, None, None);
    assert!(!env.keys().any(|k| reserved_override(k)));
    cfg.trainer.enabled = true;
    cfg.trainer.menu_key = MenuKey::Home;
    cfg.theme = Theme::Dark;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sample.toml");
    std::fs::write(&path, old).unwrap();
    assert!(LauncherConfig::open_for_gui(&path).unwrap().legacy_runtime.is_some());
    assert_eq!(std::fs::read_to_string(path.with_extension("toml.pre-night-0.bak")).unwrap(), old);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), old);
    std::fs::write(&path, "broken = [").unwrap();
    assert!(LauncherConfig::open_for_gui(&path).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "broken = [");
    cfg.save(&path).unwrap();
    cfg.save(&path).unwrap();
    assert!(!std::fs::read_to_string(&path).unwrap().contains("obsolete"));
    let loaded = LauncherConfig::load(&path).unwrap();
    assert_eq!(loaded.trainer, cfg.trainer);
    assert_eq!(loaded.theme, cfg.theme);
    assert!(loaded.legacy_runtime.is_none());
    assert_eq!(loaded.build_launch_env(None, None, None)["VICTORY_TRAINER"], "1");
}

#[test]
fn addon_opt_in_is_independent_of_the_multiplier_and_absent_on_fsr() {
    let mut cfg = LauncherConfig { mfg_unlocker: true, ..Default::default() };
    for backend in ["auto", "dlss", "fsr", "fsr4"] {
        for factor in [0, 2, 3, 4, 5, 6] {
            cfg.framegen_type = backend.into();
            cfg.framegen_mult = factor;
            let env = cfg.build_launch_env(None, None, None);
            let nvidia = matches!(backend, "auto" | "dlss");
            assert_eq!(env.contains_key("VICTORY_MFG_UNLOCKER"), nvidia && factor != 0);
            if factor > 0 {
                assert_eq!(env["VICTORY_FRAMEGEN_X"], if nvidia { factor } else { 2 }.to_string());
            }
        }
    }
}

/// `P1-A13`: Safe mode explicitly forces `VICTORY_HEAP_HOOKS=0` while Optimal
/// mode leaves heap hooks unset (opt-in default off).
#[test]
fn w1_safe_run_mode_disables_heap_hooks() {
    let optimal = LauncherConfig {
        run_mode: RunMode::Optimal,
        ..Default::default()
    };
    assert_eq!(optimal.build_launch_env(None, None, None).get("VICTORY_HEAP_HOOKS"), None);

    let safe = LauncherConfig {
        run_mode: RunMode::Safe,
        ..Default::default()
    };
    assert_eq!(
        safe.build_launch_env(None, None, None).get("VICTORY_HEAP_HOOKS").map(String::as_str),
        Some("0")
    );
}
