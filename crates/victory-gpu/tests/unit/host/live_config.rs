use super::*;

#[test]
fn parse_live_toml_extracts_dlss_fg_and_hud_fields() {
    let sample = r#"
language = "zh"
dlss_mode = "quality" # inline comment
dlss_preset = "k"
framegen_mult = 2

[hud]
enabled = true
position = "bottom-right"
cpu_mode = "physical"
show_fps = true
show_features = false
show_resolution = true
show_gpu = true
show_memory = true
show_engine = false
show_cpu_cores = true
"#;
    let patch = parse_live_toml(sample);
    assert_eq!(patch.dlss_mode.as_deref(), Some("quality"));
    assert_eq!(patch.dlss_preset.as_deref(), Some("k"));
    assert_eq!(patch.framegen_mult, Some(2));
    let hud = patch.hud.expect("hud section parsed");
    assert!(hud.enabled);
    assert_eq!(hud.position, HudPosition::BottomRight);
    assert_eq!(hud.cpu_mode, HudCpuMode::PhysicalGrid);
    assert!(hud.items.fps && !hud.items.features && hud.items.resolution);
    assert!(hud.items.gpu && hud.items.memory && !hud.items.engine && hud.items.cpu_cores);
}

#[test]
fn parse_live_toml_handles_off_states_and_single_quotes() {
    let sample = "dlss_mode = 'off'\ndlss_preset = ''\nframegen_mult = 0\n";
    let patch = parse_live_toml(sample);
    assert_eq!(patch.dlss_mode.as_deref(), Some("off"));
    assert_eq!(patch.dlss_preset.as_deref(), Some(""));
    assert_eq!(patch.framegen_mult, Some(0));
    assert!(patch.hud.is_none());
}

#[test]
fn dlss_bypass_blit_hlsl_compiles_and_live_toggle_flips_state() {
    let code = crate::host::compile(
        crate::streamline::DLSS_BYPASS_BLIT_HLSL,
        windows::core::s!("main"),
        windows::core::s!("cs_5_1"),
    )
    .expect("DLSS bypass bilinear compute shader must compile cleanly under cs_5_1");
    assert!(!code.is_empty());

    let prev = crate::streamline::dlss_live_enabled();
    crate::streamline::set_dlss_live(false, None, None);
    assert!(!crate::streamline::dlss_live_enabled());
    crate::streamline::set_dlss_live(true, Some(crate::streamline::Mode::Quality), Some(11));
    assert!(crate::streamline::dlss_live_enabled());
    crate::streamline::set_dlss_live(prev, None, None);
}
