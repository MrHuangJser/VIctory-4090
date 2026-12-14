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
fn inspector_formatting_includes_aliases_types_and_inverted_warning() {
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

fn local_profile() -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("local.toml");
    LauncherConfig {
        home_dir: dir.path().to_string_lossy().into_owned(),
        dlss_mode: "off".into(),
        ..Default::default()
    }
    .save(&file)
    .unwrap();
    let app = App::open(file).unwrap();
    (dir, app)
}

fn invoke(app: &mut App, action: Action) {
    // No OS dialogs or launches in this test. Each command exercises the same
    // mutation, validation and persistence path as the native control.
    app.perform(std::ptr::null_mut(), action, (0, 0)).unwrap();
}

#[test]
fn all_review_panels_fit_and_every_control_has_one_hit_target() {
    use super::layout::{Rect, Role};
    let (_dir, mut app) = local_profile();
    let pages = [Page::Home, Page::Graphics, Page::Trainer, Page::Input, Page::Components, Page::Settings];
    let tabs = [Tab::Display, Tab::Scaling, Tab::Frames, Tab::Quality, Tab::Config];
    for lang in [UiLanguage::Zh, UiLanguage::En] {
        app.cfg.language = lang;
        for &(width, height) in &[(784, 468), (934, 651), (1024, 770), (1280, 820)] {
            for page in pages {
                app.page = page;
                for tab in tabs {
                    app.tab = tab;
                    let v = app.screen(width, height);
                    for (i, widget) in v.widgets.iter().enumerate() {
                        let Rect(x, y, w, h) = widget.rect;
                        assert!(
                            x >= 0 && y >= 0 && w > 0 && h > 0 && x + w <= width && y + h <= height,
                            "{width} {height} {page:?} {tab:?} {:?}",
                            widget.rect
                        );
                        for other in &v.widgets[i + 1..] {
                            let Rect(l, t, c, d) = other.rect;
                            assert!(
                                x + w <= l || l + c <= x || y + h <= t || t + d <= y,
                                "overlap: {page:?} {tab:?} {:?} {:?}",
                                widget.role,
                                other.role
                            );
                        }
                    }
                    if height == 770 && page == Page::Home {
                        assert!(
                            v.widgets.iter().all(|w| !w.text.contains("脚本目录") && !w.text.contains("VISE"))
                        );
                        let buttons = v
                            .widgets
                            .iter()
                            .filter(|w| matches!(w.role, Role::Click(Action::Set(Field::Multiplier, _), _)))
                            .count();
                        assert_eq!(buttons, 6);
                    }
                    if page != Page::Graphics {
                        break;
                    }
                }
            }
        }
    }
}

#[test]
fn multiplier_selection_links_home_with_graphics_and_keeps_fsr_single_frame() {
    let (_dir, mut app) = local_profile();
    for (i, multiplier) in FG.iter().copied().enumerate() {
        invoke(&mut app, Action::Set(Field::Multiplier, i));
        invoke(&mut app, Action::Tab(Tab::Frames));
        assert_eq!(app.selected(Field::Multiplier), i);
        let cfg = LauncherConfig::load(&app.file).unwrap();
        assert_eq!(cfg.framegen_mult, multiplier);
        if multiplier != 0 {
            assert_eq!(cfg.effective_dlss_mode().0, "dlaa");
            invoke(&mut app, Action::Set(Field::Generator, 2));
            assert_eq!(app.cfg.framegen_mult, 2);
            assert_eq!(app.env()["VICTORY_FRAMEGEN_X"], "2");
            invoke(&mut app, Action::Set(Field::Generator, 3));
            assert_eq!(app.cfg.framegen_mult, 2);
            invoke(&mut app, Action::Set(Field::Generator, 0));
            assert_eq!(app.cfg.framegen_mult, multiplier);
        }
        invoke(&mut app, Action::Page(Page::Home));
    }
    app.cfg.adapter = "NVIDIA GeForce RTX 4090 D".into();
    assert_eq!(app.hardware_cap(), Some(2));
    app.cfg.adapter = "NVIDIA GeForce RTX 5090".into();
    assert_eq!(app.hardware_cap(), Some(6));
}

#[test]
fn catalog_editors_cover_all_values_and_preserve_user_ini_text() {
    let (_dir, mut app) = local_profile();
    let p = app.gfx.path.clone().unwrap();
    let mut ini = IniFile::parse("; keep this line\n[picture]\ngamma = 15\n[untested]\n");
    let mut n = 0;
    for (i, setting) in SETTINGS.iter().enumerate() {
        let choices = app.options(Field::Option(i));
        assert_eq!(choices.len(), setting.choices.len() + 1);
        for (choice, item) in setting.choices.iter().enumerate() {
            ini.set(setting.key, item.text, setting.section);
            assert_eq!(gfx_ui::current_choice_index(setting, &ini), choice + 1);
            n += 1;
        }
    }
    assert_eq!(n, 421);
    app.gfx.commit(ini).unwrap();
    assert!(std::fs::read_to_string(p).unwrap().starts_with("; keep this line"));
    invoke(&mut app, Action::Reload);
    assert_eq!(app.gfx.ini.non_default_count(), 88);
    let (i, _) = find_setting("gamma").unwrap();
    invoke(&mut app, Action::ResetOne(i));
    assert_eq!(app.gfx.ini.non_default_count(), 87);
    invoke(&mut app, Action::Undo);
    assert_eq!(app.gfx.ini.non_default_count(), 88);
}

#[test]
fn legacy_overrides_cannot_enable_an_unverified_addon_or_run_a_script() {
    let (_dir, mut app) = local_profile();
    for key in
        ["VICTORY_SCRIPT_RUNTIME_DIR", "victory_mfg_unlocker_dll", "VICTORY_TRAINER", "VICTORY_LAUNCH_SESSION"]
    {
        app.env_key = key.into();
        assert!(app.perform(std::ptr::null_mut(), Action::AddEnv, (0, 0)).is_err());
    }
    assert!(app.cfg.custom_env.is_empty());
    assert!(app.perform(std::ptr::null_mut(), Action::Flip(Flag::Addon), (0, 0)).is_err());
    assert!(!app.cfg.mfg_unlocker);
    app.env_key = "VICTORY_DLSS_LIVE".into();
    app.env_val = "0".into();
    invoke(&mut app, Action::AddEnv);
    assert_eq!(app.env()["VICTORY_DLSS_LIVE"], "0");
    invoke(&mut app, Action::ToggleEnv(0));
    assert!(!app.env().contains_key("VICTORY_DLSS_LIVE"));
}

#[test]
fn packaged_menu_lists_every_original_label_and_keeps_host_keys_separate() {
    use super::layout::Art;
    let (_dir, mut app) = local_profile();
    invoke(&mut app, Action::Page(Page::Trainer));
    assert_eq!(app.reload_key(), "F6");
    invoke(&mut app, Action::Flip(Flag::Trainer));
    assert_eq!(app.env()["VICTORY_TRAINER"], "1");
    assert!(!app.env().contains_key("VICTORY_SCRIPT_RUNTIME_DIR"));
    if !pack::BUNDLED {
        assert_eq!(app.training().menu_key, MenuKey::F5);
        assert_eq!(app.reload_key(), "F6");
        return;
    }
    assert_eq!(app.reload_key(), "F2");
    assert_eq!(app.training().menu_key, MenuKey::Insert);
    assert_eq!(app.options(Field::Hotkey), ["Insert", "Home"]);
    for lang in [UiLanguage::Zh, UiLanguage::En] {
        app.cfg.language = lang;
        for (i, rows) in pack::TABS.iter().enumerate() {
            invoke(&mut app, Action::TrainerTab(i));
            let view = app.screen(1024, 770);
            for &(zh, en) in *rows {
                let wanted = tr(lang, zh, en);
                assert!(view.art.iter().any(|a| matches!(a, Art::Text(_, s, ..) if s == wanted)), "{wanted}");
            }
            assert!(!view.widgets.iter().any(|w| w.text.contains("脚本目录")));
        }
    }
    invoke(&mut app, Action::TrainerTab(6));
    invoke(&mut app, Action::Set(Field::Hotkey, 1));
    assert_eq!(app.training().menu_key, MenuKey::Home);
    invoke(&mut app, Action::Flip(Flag::Trainer));
    assert_eq!(app.reload_key(), "F6");
    assert!(!app.env().contains_key("VICTORY_TRAINER"));
}
