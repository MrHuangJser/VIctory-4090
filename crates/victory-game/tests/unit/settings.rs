use super::ini::{IniFile, default_text};
use super::runtime::{
    applying, asking, counters, has_active_overrides, hooks_installed, load, read_field,
    reload_from_disk, reset_for_test, write_field,
};
use super::{
    ApplyWhen, BLOCK_SIZE, Category, FieldKind, GfxPreset, LAUNCHER_MANAGED_KEYS, LEGACY_ALIASES,
    SETTINGS, canonical_key, find_setting, is_launcher_managed, legacy_alias_for, preset_value_for,
};
use crate::{HookFunction, SettingsManagerHooks};
use std::collections::BTreeSet;
use std::sync::Mutex;

/// Serialises tests that touch the process-global settings runtime state.
static RUNTIME_TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn all_88_fields_fit_inside_block_without_overlap_and_proper_alignment() {
    assert_eq!(SETTINGS.len(), 88);
    let mut keys = BTreeSet::new();
    let mut occupied = [None::<&'static str>; BLOCK_SIZE];
    for s in SETTINGS {
        assert!(keys.insert(s.key), "duplicate setting key {}", s.key);
        assert!(!s.choices.is_empty(), "{} has no choices", s.key);
        let width = s.kind.byte_len();
        assert!(
            s.offset + width <= BLOCK_SIZE,
            "{} (+{:#x}, len {width}) exceeds BLOCK_SIZE ({BLOCK_SIZE:#x})",
            s.key,
            s.offset
        );
        if width == 4 {
            assert_eq!(
                s.offset % 4,
                0,
                "4-byte field {} at +{:#x} is not 4-byte aligned",
                s.key,
                s.offset
            );
        }
        for b in 0..width {
            let at = s.offset + b;
            assert!(
                occupied[at].is_none(),
                "byte +{at:#x} claimed by both {} and {}",
                occupied[at].unwrap(),
                s.key
            );
            occupied[at] = Some(s.key);
        }
        // None of the hidden graphics fields may overlap native_1440p's UI/output
        // fields (+0x638..+0x644, +0x654..+0x65C) or frame_rate (+0x660..+0x664).
        let end = s.offset + width;
        assert!(
            end <= 0x638 || s.offset >= 0x664,
            "{} (+{:#x}..+{end:#x}) overlaps launcher-owned video fields",
            s.key,
            s.offset
        );
    }
}

#[test]
fn legacy_aliases_resolve_to_distinct_canonical_settings() {
    assert_eq!(LEGACY_ALIASES.len(), 21);
    for &(old, new) in LEGACY_ALIASES {
        assert_ne!(old, new);
        assert!(
            SETTINGS.iter().all(|s| s.key != old),
            "legacy alias {old} must not duplicate a canonical key"
        );
        let (_, target) = find_setting(old).expect("legacy alias resolves");
        assert_eq!(target.key, new);
        assert_eq!(canonical_key(old), new);
        assert_eq!(legacy_alias_for(new), Some(old));
        assert!(!is_launcher_managed(old));
    }
    assert_eq!(legacy_alias_for("water_quality"), None);
    assert_eq!(Category::ALL.len(), 9);
    assert_eq!(
        preset_value_for(GfxPreset::Ultra, "decoration_texture_shift"),
        Some("0")
    );
    assert_eq!(preset_value_for(GfxPreset::Default, "water_quality"), None);
    for &managed in LAUNCHER_MANAGED_KEYS {
        assert!(is_launcher_managed(managed));
        assert!(
            find_setting(managed).is_none(),
            "launcher-managed key {managed} must not duplicate a block setting"
        );
    }
}

#[test]
fn all_presets_use_valid_keys_values_and_invert_semantics_correctly() {
    for preset in [
        GfxPreset::Default,
        GfxPreset::Performance,
        GfxPreset::High,
        GfxPreset::Ultra,
    ] {
        let mut seen = BTreeSet::new();
        for &(key, val) in preset.overrides() {
            assert!(seen.insert(key), "duplicate key {key} in preset {preset:?}");
            let (_, def) = find_setting(key).unwrap_or_else(|| panic!("unknown preset key {key}"));
            let parsed = def
                .parse_value(val)
                .unwrap_or_else(|| panic!("invalid preset value {key}={val}"));
            assert!(
                parsed.is_some(),
                "preset {preset:?} entry {key}={val} should not be default"
            );
        }
    }
    // Ultra preset MUST set the three inverted fields to 0 (highest quality) and
    // leave risky/host-noop switches (`map_msaa`, `vrs_enabled`, `taa`,
    // `async_compute_enabled`, `transfer_queues_enabled`) untouched.
    let ultra = GfxPreset::Ultra.overrides();
    for inverted_key in [
        "decoration_texture_shift",
        "lens_flares_screen_res_div_exponent",
        "small_cull_threshold",
    ] {
        let (_, def) = find_setting(inverted_key).unwrap();
        assert!(def.inverted, "{inverted_key} must be marked inverted");
        assert!(
            ultra.iter().any(|&(k, v)| k == inverted_key && v == "0"),
            "Ultra preset must set inverted key {inverted_key} = 0"
        );
    }
    for untouched in [
        "map_msaa",
        "vrs_enabled",
        "taa",
        "async_compute_enabled",
        "transfer_queues_enabled",
        "volumetrics_quality",
        "water_quality",
    ] {
        assert!(
            ultra.iter().all(|&(k, _)| k != untouched),
            "Ultra preset must leave {untouched} at default"
        );
    }
    // Live hardware bisection guards: keep unclamped volumetric raymarch off
    // (avoids geometry stretching / character blackout) and GI at high (avoids
    // flat turquoise water & 2-frame storefront GI flicker).
    assert_eq!(
        preset_value_for(GfxPreset::Ultra, "volumetrics_raymarch_resolution_unclamped"),
        Some("off")
    );
    assert_eq!(
        preset_value_for(GfxPreset::Ultra, "global_illumination_quality"),
        Some("high")
    );
    // High preset must never downgrade fields whose Series X stock is already `ultra`
    // (`people_texture_limit`, `people_props_texture_limit`, `vehicle_texture_limit`)
    // or `custom` = 4 (`volumetrics_quality`, `water_quality`).
    for stock_ultra in [
        "people_texture_limit",
        "people_props_texture_limit",
        "vehicle_texture_limit",
    ] {
        assert_eq!(
            preset_value_for(GfxPreset::High, stock_ultra),
            Some("ultra"),
            "High preset must not downgrade stock-ultra {stock_ultra}"
        );
    }
    for stock_custom in ["volumetrics_quality", "water_quality"] {
        let (_, def) = find_setting(stock_custom).unwrap();
        assert_eq!(def.format_number(4.0), "custom");
        assert!(def.parse_value("custom").is_some_and(|p| p.is_some()));
        assert!(def.parse_value("4").is_some_and(|p| p.is_some()));
        assert_eq!(preset_value_for(GfxPreset::High, stock_custom), None);
        assert_eq!(preset_value_for(GfxPreset::Ultra, stock_custom), None);
    }
}

#[test]
fn ini_parser_handles_bom_legacy_keys_inline_comments_and_round_trip() {
    let sample = "\u{FEFF}; header\n[picture]\nresolution = 2560x1440\nupscaler = dlss-rr\nmotion_blur = off ; crisp\n\n[untested]\nlod_scale = 4 # far\ndecoration_resolution_shift = 0\nped_max_texture_quality = ultra\nmanual_mip_bias = -0.5\n";
    let parsed = IniFile::parse(sample);
    assert_eq!(parsed.stray_lines().count(), 0);
    assert_eq!(parsed.get("object_detail_distance"), Some("4"));
    assert_eq!(parsed.get("lod_scale"), Some("4"));
    assert_eq!(parsed.get("decoration_texture_shift"), Some("0"));
    assert_eq!(parsed.get("people_texture_limit"), Some("ultra"));
    assert_eq!(parsed.get("texture_level_bias"), Some("-0.5"));

    let mut dst = IniFile::default_template();
    assert_eq!(dst.non_default_count(), 0);
    let (imported, launcher_ignored, unknown) = dst.import_from(&parsed);
    assert_eq!(imported, 5);
    assert_eq!(launcher_ignored, vec!["resolution", "upscaler"]);
    assert!(unknown.is_empty());
    assert_eq!(dst.non_default_count(), 5);
    assert_eq!(dst.get("object_detail_distance"), Some("4"));
    assert_eq!(dst.get("motion_blur"), Some("off"));

    // Updating a line preserves inline comments.
    let mut with_comment = IniFile::parse("[picture]\nmotion_blur = off ; keep me\n");
    with_comment.set("motion_blur", "on", super::IniSection::Picture);
    assert!(with_comment.to_text().contains("motion_blur = on ; keep me"));
}

#[test]
fn default_template_contains_all_88_keys_and_no_strays() {
    let text = default_text();
    let parsed = IniFile::parse(&text);
    assert_eq!(parsed.stray_lines().count(), 0);
    assert_eq!(parsed.non_default_count(), 0);
    for s in SETTINGS {
        assert_eq!(
            parsed.get(s.key),
            Some("default"),
            "missing default entry for {}",
            s.key
        );
    }
}

#[test]
fn runtime_applying_captures_stock_and_writes_overrides_into_block() {
    let _guard = RUNTIME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_for_test();
    let dir = std::env::temp_dir().join(format!("victory-gfx-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let ini_path = dir.join("settings.ini");
    std::fs::write(
        &ini_path,
        "[picture]\nmotion_blur = off\ngamma = 18\n[untested]\ndirectional_shadow_quality = ultra\nlod_scale = 4\n",
    )
    .unwrap();

    let report = load(ini_path.clone(), GfxPreset::Default);
    assert_eq!(report.active_overrides, 4);
    assert_eq!(report.reset_overrides, 2); // motion_blur + directional_shadow_quality
    assert!(report.needs_expanded_budget());
    assert!(has_active_overrides());

    let mut block = vec![0u8; BLOCK_SIZE];
    let (_, shadow) = find_setting("directional_shadow_quality").unwrap();
    let (_, lod) = find_setting("object_detail_distance").unwrap();
    let (_, blur) = find_setting("motion_blur").unwrap();
    let (_, gamma) = find_setting("gamma").unwrap();
    let (_, untouched) = find_setting("water_quality").unwrap();

    // SAFETY: `block` is a valid owned `BLOCK_SIZE`-byte buffer.
    unsafe {
        write_field(block.as_mut_ptr(), shadow.offset, shadow.kind, 1.0); // stock medium
        write_field(block.as_mut_ptr(), lod.offset, lod.kind, 1.0);
        write_field(block.as_mut_ptr(), blur.offset, blur.kind, 1.0);
        write_field(block.as_mut_ptr(), gamma.offset, gamma.kind, 15.0);
        write_field(block.as_mut_ptr(), untouched.offset, untouched.kind, 2.0);

        applying(block.as_mut_ptr());

        assert_eq!(read_field(block.as_ptr(), shadow.offset, shadow.kind), 3.0);
        assert_eq!(read_field(block.as_ptr(), lod.offset, lod.kind), 4.0);
        assert_eq!(read_field(block.as_ptr(), blur.offset, blur.kind), 0.0);
        assert_eq!(read_field(block.as_ptr(), gamma.offset, gamma.kind), 18.0);
        // Unmodified settings stay at the title's stock value.
        assert_eq!(read_field(block.as_ptr(), untouched.offset, untouched.kind), 2.0);
    }

    let _ = std::fs::remove_dir_all(&dir);
    reset_for_test();
}

static FAKE_SET_RECEIVED_GAMMA: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

extern "system" fn fake_settings_set(_manager: usize, block: usize) -> u8 {
    let (_, gamma) = find_setting("gamma").unwrap();
    // SAFETY: `asking` passes an owned `BLOCK_SIZE`-byte buffer.
    let v = unsafe { read_field(block as *const u8, gamma.offset, FieldKind::U32) };
    FAKE_SET_RECEIVED_GAMMA.store(v as u32, std::sync::atomic::Ordering::Release);
    1
}

#[test]
fn runtime_live_reload_queues_now_fields_and_defers_reset_fields_by_default() {
    let _guard = RUNTIME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_for_test();
    FAKE_SET_RECEIVED_GAMMA.store(0, std::sync::atomic::Ordering::Release);

    let dir = std::env::temp_dir().join(format!("victory-gfx-live-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let ini_path = dir.join("settings.ini");
    std::fs::write(&ini_path, "[picture]\ngamma = 15\n").unwrap();

    let _ = load(ini_path.clone(), GfxPreset::Default);

    #[repr(C)]
    struct FakeManager {
        vtable: *const usize,
        _pad0: [u8; 0x840],
        current: [u8; BLOCK_SIZE],
        _pad1: [u8; 0x2488 - (0x848 + BLOCK_SIZE)],
        pending_flag: u8,
        _pad2: [u8; 2],
        restart_flag: u8,
    }
    assert_eq!(std::mem::offset_of!(FakeManager, current), 0x848);
    assert_eq!(std::mem::offset_of!(FakeManager, pending_flag), 0x2488);
    assert_eq!(std::mem::offset_of!(FakeManager, restart_flag), 0x248B);

    static HOOKS: SettingsManagerHooks = SettingsManagerHooks {
        apply: HookFunction { rva: 0, entry: &[], rip_relative: &[] },
        update: HookFunction { rva: 0, entry: &[], rip_relative: &[] },
        needs_update: HookFunction { rva: 0, entry: &[], rip_relative: &[] },
        current_at: 0x848,
        pending_flag_at: 0x2488,
        restart_flag_at: 0x248B,
        set_slot: 0x40,
    };
    hooks_installed(&HOOKS, true);

    let mut vtable = [0usize; 16];
    vtable[0x40 / std::mem::size_of::<usize>()] = fake_settings_set as *const () as usize;
    let mut mgr = Box::new(FakeManager {
        vtable: vtable.as_ptr(),
        _pad0: [0; 0x840],
        current: [0; BLOCK_SIZE],
        _pad1: [0; 0x2488 - (0x848 + BLOCK_SIZE)],
        pending_flag: 0,
        _pad2: [0; 2],
        restart_flag: 0,
    });

    // Simulate first apply then editing settings.ini with 1 Now + 1 Reset change.
    // SAFETY: `mgr.current` is a `BLOCK_SIZE`-byte buffer.
    unsafe { applying(mgr.current.as_mut_ptr()) };
    std::fs::write(
        &ini_path,
        "[picture]\ngamma = 22\n[untested]\ndirectional_shadow_quality = ultra\n",
    )
    .unwrap();

    let (queued, deferred) = reload_from_disk();
    assert_eq!(queued, 1);
    assert_eq!(deferred, 1);
    assert_eq!(
        find_setting("directional_shadow_quality").unwrap().1.when,
        ApplyWhen::Reset
    );

    // While pending_flag is busy, asking must hold the change without calling set.
    mgr.pending_flag = 1;
    // SAFETY: `mgr` matches `HOOKS` layout.
    unsafe { asking((&raw mut *mgr) as usize) };
    assert_eq!(
        FAKE_SET_RECEIVED_GAMMA.load(std::sync::atomic::Ordering::Acquire),
        0
    );

    // Once idle, asking dispatches vtable[+0x40] with gamma = 22.
    mgr.pending_flag = 0;
    let (_, _, before_live) = counters();
    // SAFETY: `mgr` matches `HOOKS` layout.
    unsafe { asking((&raw mut *mgr) as usize) };
    assert_eq!(
        FAKE_SET_RECEIVED_GAMMA.load(std::sync::atomic::Ordering::Acquire),
        22
    );
    assert_eq!(counters().2, before_live + 1);

    // Night Drive shares this exact queue; temporary choices never rewrite
    // the user's file. F6 updates what will be restored under the override.
    assert!(!super::runtime::session_picture(Some(35), None));
    assert!(super::runtime::session_picture(Some(13), Some(50)));
    // SAFETY: same synthetic manager and validated layout as above.
    unsafe { asking((&raw mut *mgr) as usize) };
    assert_eq!(FAKE_SET_RECEIVED_GAMMA.load(std::sync::atomic::Ordering::Acquire), 13);
    std::fs::write(&ini_path, "[picture]\ngamma = 18\n").unwrap();
    let _ = reload_from_disk();
    assert!(super::runtime::session_picture(None, None));
    // SAFETY: same synthetic manager, before any teardown.
    unsafe { asking((&raw mut *mgr) as usize) };
    assert_eq!(FAKE_SET_RECEIVED_GAMMA.load(std::sync::atomic::Ordering::Acquire), 18);
    assert_eq!(std::fs::read_to_string(&ini_path).unwrap(), "[picture]\ngamma = 18\n");

    let _ = std::fs::remove_dir_all(&dir);
    reset_for_test();
}
