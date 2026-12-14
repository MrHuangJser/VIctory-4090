use super::*;

#[test]
fn external_change_cannot_be_silently_replaced_and_undo_survives() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = LauncherConfig { data_dir: dir.path().to_string_lossy().into_owned(), ..Default::default() };
    let mut g = Graphics::new(&cfg);
    let p = g.path.clone().unwrap();
    assert!(!p.exists());
    let i = g.matches()[0];
    g.set(i, 2).unwrap();
    assert_eq!(gfx_ui::current_choice_index(&SETTINGS[i], &g.ini), 2);
    let bytes = std::fs::read(&p).unwrap();
    std::fs::write(&p, "; edited elsewhere").unwrap();
    assert!(g.undo().is_err());
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "; edited elsewhere");
    std::fs::write(&p, bytes).unwrap();
    g.undo().unwrap();
    assert!(!g.can_undo());
    assert_eq!(g.ini.non_default_count(), 0);
}

#[test]
fn every_filter_uses_the_real_setting_descriptors() {
    let mut g = Graphics::new(&LauncherConfig::default());
    g.reset_view(None);
    assert_eq!(g.matches().len(), 88);
    assert_eq!(SETTINGS.iter().map(|x| x.choices.len()).sum::<usize>(), 421);
    for (kind, expect) in [(1, 71), (2, 17), (3, 3)] {
        g.filter = kind;
        assert_eq!(g.matches().len(), expect);
    }
    g.reset_view(Some(Category::Shadows));
    g.query = "object_detail_distance".into();
    assert_eq!(g.matches().len(), 1);
    let i = g.matches()[0];
    assert_eq!(g.value(i, GfxPreset::Ultra, UiLanguage::En), "Auto · 4");
}
