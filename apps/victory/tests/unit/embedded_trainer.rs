use super::*;

const FIXTURE: &[(&str, &[u8])] = &[
    ("vise.ini", b"synthetic"),
    ("scripts/menu.luau", b"return 7"),
    ("scripts/lib/drawing.luau", b"return {}"),
    ("plugins/test.asi", b"not a plugin"),
    ("profiles/mock.json", b"{}"),
];

#[test]
fn private_cache_is_immutable_while_live_and_repair_preserves_only_local_state() {
    let home = tempfile::tempdir().unwrap();
    let pack = install(home.path(), FIXTURE).unwrap();
    let root = pack.root.clone();
    let code = root.join("scripts/menu.luau");
    assert!(fs::write(&code, "changed").is_err());
    assert!(install(home.path(), FIXTURE).is_err());
    assert!(!root.join(STORAGE).exists());
    let state = br#"{"ui_lang":"en","bookmark":12}"#;
    fs::write(root.join(STORAGE), state).unwrap();
    drop(pack);
    let cached = install(home.path(), FIXTURE).unwrap();
    assert_eq!(fs::read(cached.root.join(STORAGE)).unwrap(), state);
    drop(cached);
    fs::write(&code, "return 8").unwrap(); // same length; not the same contents
    let repaired = install(home.path(), FIXTURE).unwrap();
    assert_eq!(fs::read(&code).unwrap(), b"return 7");
    assert_eq!(fs::read(repaired.root.join(STORAGE)).unwrap(), state);
    drop(repaired);
    for extra in ["scripts/foreign.luau", "plugins/foreign.asi", "scripts/.data/foreign.json", "extra.dll"] {
        let path = root.join(extra);
        fs::write(&path, "not an input").unwrap();
        let fresh = install(home.path(), FIXTURE).unwrap();
        assert!(!path.exists());
        assert_eq!(fs::read(fresh.root.join(STORAGE)).unwrap(), state);
    }
    assert_eq!(fs::read_dir(home.path().join("trainer")).unwrap().flatten()
        .filter(|p| p.file_name().to_string_lossy().starts_with("saved-")).count(), 5);
}

#[test]
fn local_upgrade_preserves_bookmarks_once_but_never_imports_code_or_replaces_new_settings() {
    let home = tempfile::tempdir().unwrap();
    let legacy = home.path().join("vise-daily");
    fs::create_dir_all(legacy.join("scripts/.data")).unwrap();
    let old = br#"{"bm_12_saved":true,"ui_lang":"en","input_muted":true}"#;
    fs::write(legacy.join(STORAGE), old).unwrap();
    fs::write(legacy.join("scripts/unknown.luau"), "not part of the release").unwrap();
    fs::write(legacy.join(LOG), "old log").unwrap();
    let pack = install(home.path(), FIXTURE).unwrap();
    assert!(!pack.root.join(STORAGE).exists());
    assert!(copy_storage(&legacy, &pack.root).unwrap());
    assert_eq!(fs::read(pack.root.join(STORAGE)).unwrap(), old);
    assert!(!pack.root.join("scripts/unknown.luau").exists());
    assert!(!pack.root.join(LOG).exists());
    fs::write(pack.root.join(STORAGE), "{}").unwrap();
    assert!(!copy_storage(&legacy, &pack.root).unwrap());
    assert_eq!(fs::read(pack.root.join(STORAGE)).unwrap(), b"{}");
    assert_eq!(fs::read(legacy.join(STORAGE)).unwrap(), old);
}

#[test]
fn linked_preferences_cannot_redirect_writes_or_be_imported() {
    let home = tempfile::tempdir().unwrap();
    let root = install(home.path(), FIXTURE).unwrap().root;
    let protected = home.path().join("outside.txt");
    fs::write(&protected, b"keep this file").unwrap();
    fs::hard_link(&protected, root.join(STORAGE)).unwrap();
    assert!(install(home.path(), FIXTURE).is_err());
    assert_eq!(fs::read(protected).unwrap(), b"keep this file");
}

#[test]
fn no_install_in_a_checkout_or_from_a_missing_bundle() {
    let home = tempfile::tempdir().unwrap();
    assert!(install(home.path(), &[]).is_err());
    fs::write(home.path().join(".victory-root"), "marker").unwrap();
    assert!(install(home.path(), FIXTURE).is_err());
    assert!(!home.path().join("trainer").exists());
    assert!(prepare(false).is_err());
}

#[test]
fn bootstrap_is_not_a_menu_receipt() {
    let home = tempfile::tempdir().unwrap();
    let log = home.path().join(LOG);
    assert_eq!(receipt(home.path()), None);
    fs::write(&log, "plugin load complete").unwrap();
    assert_eq!(receipt(home.path()), None);
    fs::write(&log, "victory_trainer_menu: natives unavailable (offline host); idle").unwrap();
    assert_eq!(receipt(home.path()), Some(session::REJECTED));
    let init = "victory_trainer_menu: DX12 split-canvas mode ready (F5)";
    fs::write(&log, init).unwrap();
    assert_eq!(receipt(home.path()), None);
    fs::write(&log, format!("{init}\nvictory_trainer_menu: split-canvas pre-render OK")).unwrap();
    assert_eq!(receipt(home.path()), Some(session::LOADED));
}

#[test]
fn first_opt_in_launch_reuses_only_storage_and_ignores_previous_readiness() {
    if !BUNDLED {
        return;
    }
    const CHILD: &str = "VICTORY_TEST_TRAINER_LAUNCH";
    let Some(dir) = std::env::var_os(CHILD) else {
        let home = tempfile::tempdir().unwrap();
        let root = install(home.path(), FILES).unwrap().root;
        let legacy = home.path().join("vise-daily");
        fs::create_dir_all(legacy.join("scripts/.data")).unwrap();
        fs::write(legacy.join(STORAGE), br#"{"bm_12_saved":true,"ui_lang":"en"}"#).unwrap();
        fs::write(legacy.join("scripts/unrelated.luau"), "do not import").unwrap();
        fs::write(root.join(LOG), "victory_trainer_menu: DX12 split-canvas mode ready\nvictory_trainer_menu: split-canvas pre-render OK").unwrap();
        assert_eq!(receipt(&root), Some(session::LOADED));
        let link = session::Link::create(Default::default()).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "embedded_trainer::tests::first_opt_in_launch_reuses_only_storage_and_ignores_previous_readiness"])
            .env(CHILD, home.path())
            .env("VICTORY_HOME", home.path())
            .env("VICTORY_SCRIPT_RUNTIME_DIR", home.path().join("ignored"))
            .env("VICTORY_TRAINER", "1")
            .env(session::ENV, link.name())
            .output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
        assert_eq!(link.page().snapshot()[5], session::STARTED);
        assert_eq!(fs::read(legacy.join(STORAGE)).unwrap(), fs::read(root.join(STORAGE)).unwrap());
        assert!(!root.join("scripts/unrelated.luau").exists());
        return;
    };
    assert!(requested());
    let pack = if ON_DEMAND {
        // No network in unit tests. Exercise storage and receipt handling on
        // the embedded subset; real first-use preparation is release QA.
        let home = play::home().unwrap();
        assert!(verified_package(&home, false).unwrap().is_none());
        activate(&home, install(&home, FILES).unwrap()).unwrap()
    } else {
        prepare(true).unwrap()
    };
    assert_eq!(pack.root, PathBuf::from(dir).join("trainer/v13"));
    assert_eq!(receipt(&pack.root), None);
    assert!(!pack.root.join(LOG).exists());
    report(session::STARTED);
}

#[test]
fn packaged_build_contains_the_original_six_tabs_and_no_private_files() {
    if !BUNDLED {
        assert!(TABS.is_empty());
        return;
    }
    assert_eq!(TABS.iter().map(|r| r.len()).collect::<Vec<_>>(), [11, 10, 10, 10, 6, 3]);
    assert!(TABS.iter().flat_map(|rows| rows.iter()).all(|(z, e)| !z.is_empty() && !e.is_empty()));
    assert_eq!(FILES.iter().filter(|(n, _)| n.ends_with(".luau")).count(), 13);
    assert!(!FILES.iter().any(|(n, _)| n.contains(".data") || n.ends_with(".log") || n.ends_with(".ps1")));
    let home = tempfile::tempdir().unwrap();
    let pack = install(home.path(), FILES).unwrap();
    assert_eq!(verify(&pack.root, FILES).unwrap().len(), if ON_DEMAND { 21 } else { 23 });
    assert_eq!(FILES.iter().any(|(n, _)| n.starts_with("profiles/")), !ON_DEMAND);
}
