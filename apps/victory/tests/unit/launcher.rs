use super::*;
use std::collections::BTreeSet;
use victory_game::settings::{Category, find_setting};

#[test]
fn all_88_settings_have_complete_zh_en_metadata_and_choices() {
    assert_eq!(SETTINGS.len(), 88);
    assert_eq!(gfx_ui::GFX_ZH_META.len(), SETTINGS.len());

    let mut seen_meta = BTreeSet::new();
    for &(key, zh_label, zh_about) in gfx_ui::GFX_ZH_META {
        assert!(seen_meta.insert(key), "duplicate GFX_ZH_META key {key}");
        assert!(!zh_label.is_empty(), "empty zh label for {key}");
        assert!(!zh_about.is_empty(), "empty zh about for {key}");
        assert!(
            find_setting(key).is_some(),
            "stale GFX_ZH_META key {key} not in SETTINGS"
        );
    }

    for def in SETTINGS {
        assert!(
            gfx_ui::setting_zh_meta(def.key).is_some(),
            "missing Chinese metadata for {}",
            def.key
        );
        for lang in [UiLanguage::Zh, UiLanguage::En] {
            assert!(!gfx_ui::setting_label(def, lang).is_empty());
            assert!(!gfx_ui::setting_about(def, lang).is_empty());
            let labels = gfx_ui::choice_labels(def, lang);
            assert_eq!(labels.len(), def.choices.len() + 1);
            if def.inverted {
                assert!(
                    labels.iter().any(|s| s.contains("Ultra")),
                    "inverted setting {} should annotate 0 as Ultra in {lang:?}",
                    def.key
                );
            }
        }
    }
}

#[test]
fn filter_options_and_category_counts_cover_all_88_settings() {
    let ini = IniFile::default_template();
    let all = gfx_ui::filter_indices(GfxFilter::All, "", &ini);
    assert_eq!(all.len(), 88);
    assert_eq!(
        gfx_ui::filter_indices(GfxFilter::ModifiedOnly, "", &ini).len(),
        0
    );

    let mut covered_cats = Vec::new();
    let mut sum = 0usize;
    for filter in gfx_ui::FILTER_OPTIONS {
        let label_zh = gfx_ui::filter_option_label(filter, &ini, UiLanguage::Zh);
        let label_en = gfx_ui::filter_option_label(filter, &ini, UiLanguage::En);
        assert!(!label_zh.is_empty() && !label_en.is_empty());
        if let GfxFilter::Category(cat) = filter {
            covered_cats.push(cat);
            let n = gfx_ui::filter_indices(filter, "", &ini).len();
            assert!(n > 0, "category {cat:?} unexpectedly empty");
            sum += n;
        }
    }
    assert_eq!(covered_cats, Category::ALL);
    assert_eq!(sum, 88);
}

#[test]
fn search_matches_canonical_key_larp_alias_english_and_chinese() {
    let ini = IniFile::default_template();

    let by_key = gfx_ui::filter_indices(GfxFilter::All, "directional_shadow_quality", &ini);
    assert_eq!(by_key.len(), 1);
    assert_eq!(SETTINGS[by_key[0]].key, "directional_shadow_quality");

    // Legacy Larp alias `lod_scale` resolves to `object_detail_distance`.
    let by_alias = gfx_ui::filter_indices(GfxFilter::All, "lod_scale", &ini);
    assert!(
        by_alias
            .iter()
            .any(|&i| SETTINGS[i].key == "object_detail_distance"),
        "search by Larp alias `lod_scale` should match object_detail_distance"
    );

    // English label/description search.
    let by_en = gfx_ui::filter_indices(GfxFilter::All, "subsurface", &ini);
    assert!(
        by_en
            .iter()
            .any(|&i| SETTINGS[i].key == "subsurface_scatter_quality")
    );

    // Chinese label search.
    let by_zh_label = gfx_ui::filter_indices(GfxFilter::All, "太阳阴影", &ini);
    assert!(
        by_zh_label
            .iter()
            .any(|&i| SETTINGS[i].key == "directional_shadow_quality")
    );

    // Chinese description search for inverted settings (`反向参数`).
    let by_zh_inverted = gfx_ui::filter_indices(GfxFilter::All, "反向参数", &ini);
    let keys: Vec<&str> = by_zh_inverted.iter().map(|&i| SETTINGS[i].key).collect();
    assert!(keys.contains(&"decoration_texture_shift"));
    assert!(keys.contains(&"lens_flares_screen_res_div_exponent"));
    assert!(keys.contains(&"small_cull_threshold"));
}

#[test]
fn choice_index_and_modified_filter_track_ini_values_and_legacy_aliases() {
    let ini = IniFile::parse(
        "[picture]\nmotion_blur = off\n[untested]\ndirectional_shadow_quality = ultra\nlod_scale = 4\n",
    );
    let (_, shadow) = find_setting("directional_shadow_quality").unwrap();
    let (_, lod) = find_setting("object_detail_distance").unwrap();
    let (_, blur) = find_setting("motion_blur").unwrap();
    let (_, water) = find_setting("water_quality").unwrap();

    // `QUALITY` is [low, medium, high, ultra] -> ultra is index 3 -> combo index 4.
    assert_eq!(gfx_ui::current_choice_index(shadow, &ini), 4);
    assert_eq!(gfx_ui::current_value_text(shadow, &ini), "ultra");
    // `object_detail_distance` (via legacy `lod_scale = 4`) -> idx 6 -> combo 7.
    assert_eq!(gfx_ui::current_choice_index(lod, &ini), 7);
    assert_eq!(gfx_ui::current_value_text(lod, &ini), "4");
    // `motion_blur = off` -> idx 0 -> combo 1.
    assert_eq!(gfx_ui::current_choice_index(blur, &ini), 1);
    // Unset key stays at 0 (default).
    assert_eq!(gfx_ui::current_choice_index(water, &ini), 0);
    assert_eq!(gfx_ui::current_value_text(water, &ini), "default");

    let modified = gfx_ui::filter_indices(GfxFilter::ModifiedOnly, "", &ini);
    assert_eq!(modified.len(), 3);
}

#[test]
fn batch_preset_modifies_only_filtered_category_and_respects_inverted_fields() {
    let mut ini = IniFile::default_template();
    let tex_indices = gfx_ui::filter_indices(GfxFilter::Category(Category::TexturesLod), "", &ini);
    let written = gfx_ui::apply_preset_to_indices(&mut ini, &tex_indices, GfxPreset::Ultra);
    assert!(written > 0);
    // Inverted field inside TexturesLod must be set to "0" (Ultra), never max!
    assert_eq!(ini.get("decoration_texture_shift"), Some("0"));
    assert_eq!(ini.get("texture_quality"), Some("ultra"));
    // Settings outside TexturesLod must remain untouched.
    assert_eq!(ini.get("directional_shadow_quality"), Some("default"));
    assert_eq!(ini.get("water_quality"), Some("default"));

    // Resetting the filtered category returns those entries to default.
    let reset = gfx_ui::apply_preset_to_indices(&mut ini, &tex_indices, GfxPreset::Default);
    assert_eq!(reset, tex_indices.len());
    assert_eq!(ini.non_default_count(), 0);
}

#[test]
fn inspector_formatting_includes_aliases_offsets_and_inverted_warning() {
    let (idx_lod, lod) = find_setting("object_detail_distance").unwrap();
    let meta = gfx_ui::format_meta_line(lod);
    assert!(meta.contains("object_detail_distance"));
    assert!(meta.contains("Larp alias: lod_scale"));
    assert!(meta.contains("F32"));

    let (_, inv) = find_setting("decoration_texture_shift").unwrap();
    assert!(gfx_ui::format_timing_line(inv, UiLanguage::Zh).contains("反向参数"));
    assert!(gfx_ui::format_timing_line(inv, UiLanguage::En).contains("INVERTED"));

    let mut ini = IniFile::default_template();
    assert!(gfx_ui::format_list_row(idx_lod, &ini, UiLanguage::En).starts_with('○'));
    ini.set(lod.key, "4", lod.section);
    let row = gfx_ui::format_list_row(idx_lod, &ini, UiLanguage::En);
    assert!(row.starts_with('●'));
    assert!(row.contains("=  4"));
}

#[test]
fn gfx_preset_opts_parse_cleanly() {
    for &(val, zh, en) in GFX_PRESET_OPTS {
        assert!(!zh.is_empty() && !en.is_empty());
        assert!(GfxPreset::parse(val).is_some(), "unparseable preset opt {val:?}");
    }
}

#[test]
fn preload_menu_and_args_support_smart_and_all_pipelines() {
    assert_eq!(
        build_preload_args("X:\\title", PreloadScope::Smart),
        vec!["preload", "X:\\title"]
    );
    assert_eq!(
        build_preload_args("X:\\title", PreloadScope::All),
        vec!["preload", "X:\\title", "--all"]
    );

    assert_eq!(
        preload_scope_from_menu_id(ID_MENU_PRELOAD_SMART as i32),
        Some(PreloadScope::Smart)
    );
    assert_eq!(
        preload_scope_from_menu_id(ID_MENU_PRELOAD_ALL as i32),
        Some(PreloadScope::All)
    );
    assert_eq!(preload_scope_from_menu_id(0), None);
    assert_eq!(preload_scope_from_menu_id(-1), None);

    for lang in [UiLanguage::Zh, UiLanguage::En] {
        let items = preload_menu_items(lang);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].0, ID_MENU_PRELOAD_SMART);
        assert_eq!(items[1].0, ID_MENU_PRELOAD_ALL);
        assert!(!items[0].1.is_empty());
        assert!(
            items[1].1.contains("--all"),
            "full preload menu entry should mention --all in {lang:?}"
        );
    }
}
