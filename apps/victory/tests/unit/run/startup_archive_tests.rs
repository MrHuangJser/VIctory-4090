/// Series 1.0.2.1 is known with its startup archive, which is checked before the title
/// runs: an RPF9 one passes; another file, one too short and none at all are named.
#[test]
fn the_startup_archive_is_checked_before_the_title_runs() {
    let build = victory_game::identify("B99F876B74D4A77F03AF5F878223B27BD647B5C35A79D5DECD9F716504239E93").unwrap();
    assert_eq!((build.label, build.startup_archive), ("Xbox Series master", "appdata0.rpf"));
    let dir = std::env::temp_dir().join(format!("victory-startup-archive-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = |name: &str, bytes: &[u8]| {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    };
    assert!(super::check_startup_archive(&file("rpf9.rpf", b"9FPR\0\0\0\0")).is_ok());
    let cases = [
        (file("rpf7.rpf", b"RPF7\0\0\0\0"), "is not an RPF9 archive"),
        (file("short.rpf", b"9F"), "cannot read the startup archive"),
        (dir.join("missing.rpf"), "cannot read the startup archive"),
    ];
    for (path, says) in cases {
        let error = format!("{:#}", super::check_startup_archive(&path).unwrap_err());
        assert!(error.contains(says) && error.contains(&path.display().to_string()), "{error}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every `.rpf` beside the executable and under `pack` must start as RPF9: a zeroed one
/// (as Marvisak/VIctory#3492's), a short one and a foreign one are named, in order and
/// relative to the folder; other files and folders are not looked at.
#[test]
fn damaged_archives_of_the_package_are_named() {
    let dir = std::env::temp_dir().join(format!("victory-archives-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for sub in ["pack/story000_restofworld", "pack/story000/data", "backup"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
    let file = |name: &str, bytes: &[u8]| std::fs::write(dir.join(name), bytes).unwrap();
    file("appdata0.rpf", b"9FPR\0\0\0\0");
    file("levels.RPF", b"9FPR\0\0\0\0");
    file("audio.rpf", &[0; 64]);
    file("pack/story000/data/maps.rpf", b"9FPR\0\0\0\0");
    file("pack/story000_restofworld/story000_restofworld.rpf", &[0; 64]);
    file("pack/story000/data/short.rpf", b"9F");
    file("pack/story000/data/maps.ttpf", &[0; 64]);
    file("backup/appdata0.rpf", &[0; 64]);
    file("notes.txt", b"not an archive");
    let damaged: Vec<String> = super::damaged_archives(&dir)
        .iter()
        .map(|p| p.strip_prefix(&dir).unwrap().to_string_lossy().replace('\\', "/"))
        .collect();
    assert_eq!(
        damaged,
        ["audio.rpf", "pack/story000/data/short.rpf", "pack/story000_restofworld/story000_restofworld.rpf"]
    );
    let error = format!("{:#}", super::check_archives(&dir, &[]).unwrap_err());
    assert!(error.starts_with("3 of the game's archives") && error.contains("audio.rpf"), "{error}");
    let _ = std::fs::remove_dir_all(&dir);
    // a whole package passes
    let whole = std::env::temp_dir().join(format!("victory-archives-whole-{}", std::process::id()));
    std::fs::create_dir_all(whole.join("pack/a")).unwrap();
    std::fs::write(whole.join("common.rpf"), b"9FPR\0\0\0\0").unwrap();
    std::fs::write(whole.join("pack/a/b.rpf"), b"9FPR\0\0\0\0").unwrap();
    assert!(super::check_archives(&whole, &["common.rpf"]).is_ok());
    let _ = std::fs::remove_dir_all(&whole);
}

/// An archive of the known build missing beside the executable is named, with a download's
/// second copy beside it (`appdata0 (1).rpf`, as in #1190) offered as what it may be; the
/// build's own list names the twelve.
#[test]
fn missing_archives_are_named_with_their_look_alikes() {
    let build = victory_game::identify("b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93").unwrap();
    assert_eq!(build.archives.len(), 12);
    assert!(build.archives.contains(&build.startup_archive));
    let dir = std::env::temp_dir().join(format!("victory-archives-missing-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for name in build.archives.iter().filter(|n| !["appdata0.rpf", "levels.rpf", "data.rpf"].contains(n)) {
        std::fs::write(dir.join(name), b"9FPR\0\0\0\0").unwrap();
    }
    std::fs::write(dir.join("appdata0 (1).rpf"), b"9FPR\0\0\0\0").unwrap();
    std::fs::write(dir.join("levels(2).rpf"), b"9FPR\0\0\0\0").unwrap();
    std::fs::write(dir.join("notes.txt"), b"x").unwrap();
    let missing = super::missing_archives(&dir, build.archives);
    assert_eq!(
        missing,
        [
            ("appdata0.rpf".to_owned(), vec!["appdata0 (1).rpf".to_owned()]),
            ("data.rpf".to_owned(), vec![]),
            ("levels.rpf".to_owned(), vec!["levels(2).rpf".to_owned()]),
        ]
    );
    let error = format!("{:#}", super::check_archives(&dir, build.archives).unwrap_err());
    assert!(error.starts_with("3 of the game's archives are not beside"), "{error}");
    assert!(error.contains("appdata0.rpf (there is appdata0 (1).rpf: rename it"), "{error}");
    let _ = std::fs::remove_dir_all(&dir);
}
