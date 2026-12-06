use super::*;

fn folder(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("victory-save-share-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn put(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

const SLOT: &str = "saves/0009000000000001/00000000-0000-0000-0000-00007952987a/Player~333dc56ddffd8ea0/v34/0";

#[test]
fn a_failed_import_keeps_the_pending_save() {
    let data = tempfile::tempdir().unwrap();
    let share = tempfile::tempdir().unwrap();
    put(&share.path().join("first").join(SLOT), "first progress");
    put(&share.path().join("first/storage/cache"), "first storage");
    put(&share.path().join("second").join(SLOT), "second progress");
    let entries = [
        (SLOT.to_owned(), b"partial progress".to_vec()),
        (format!("{SLOT}/child"), b"cannot be extracted".to_vec()),
    ];
    let bytes = zip::write(&entries, (0, 0)).unwrap();
    std::fs::write(share.path().join("damaged.zip"), bytes).unwrap();

    stage(data.path(), share.path(), "first").unwrap();
    assert!(stage(data.path(), share.path(), "damaged.zip").is_err());
    assert!(staged(data.path()));
    let pending = data.path().join(PENDING);
    assert_eq!(read(&pending.join(SLOT)), "first progress");
    assert_eq!(read(&pending.join("storage/cache")), "first storage");

    stage(data.path(), share.path(), "second").unwrap();
    apply(data.path(), share.path(), "retry").unwrap().unwrap();
    assert_eq!(read(&data.path().join(SLOT)), "second progress");
    assert!(!data.path().join("storage/cache").exists());
}

#[test]
fn a_file_named_saves_is_not_a_save_folder() {
    let data = tempfile::tempdir().unwrap();
    let share = tempfile::tempdir().unwrap();
    let entries = [("saves".to_owned(), b"not a folder".to_vec())];
    let bytes = zip::write(&entries, (0, 0)).unwrap();
    std::fs::write(share.path().join("invalid.zip"), bytes).unwrap();

    let error = stage(data.path(), share.path(), "invalid.zip").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(!data.path().join(PENDING).exists());
}

#[cfg(windows)]
#[test]
fn a_locked_storage_directory_leaves_the_live_and_queued_saves_intact() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let data = tempfile::tempdir().unwrap();
    let share = tempfile::tempdir().unwrap();
    let settings = format!("saves/{USER}/{SCID}/{SETTINGS}~0123456789abcdef/v1/0");
    let live_storage = data.path().join("storage/cache");
    put(&data.path().join(SLOT), "current progress");
    put(&data.path().join(&settings), "current settings");
    put(&live_storage, "current storage");
    put(&share.path().join("replacement").join(SLOT), "replacement progress");
    put(&share.path().join("replacement/storage/cache"), "replacement storage");
    stage(data.path(), share.path(), "replacement").unwrap();

    let held = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(data.path().join("storage"))
        .unwrap();
    assert!(apply(data.path(), share.path(), "locked").is_err());
    assert_eq!(read(&data.path().join(SLOT)), "current progress");
    assert_eq!(read(&data.path().join(&settings)), "current settings");
    assert_eq!(read(&live_storage), "current storage");
    assert!(staged(data.path()));
    drop(held);

    put(&data.path().join(&settings), "updated settings");
    apply(data.path(), share.path(), "unlocked").unwrap().unwrap();
    assert_eq!(read(&data.path().join(SLOT)), "replacement progress");
    assert_eq!(read(&data.path().join(&settings)), "updated settings");
    assert_eq!(read(&live_storage), "replacement storage");
    assert!(!staged(data.path()));
}

#[test]
fn an_exported_zip_imports_on_another_pc_and_the_old_save_is_kept() {
    let (mine, theirs, share, third) = (folder("mine"), folder("theirs"), folder("share"), folder("third"));
    let big = "progress ".repeat(10_000); // packs small: deflated
    put(&mine.join(SLOT), &big);
    put(&mine.join("storage/settings/a"), "my storage");
    std::fs::create_dir_all(mine.join("saves/empty folder")).unwrap();
    put(&theirs.join(SLOT), "their progress");
    // Export: one zip, the save left as it was.
    let out = export(&mine, &share, "save 1").unwrap();
    assert_eq!(out, share.join("save 1.zip"));
    assert!(std::fs::metadata(&out).unwrap().len() < 10_000, "deflated");
    assert_eq!(read(&mine.join(SLOT)), big);
    assert!(export(&mine, &share, "save 1").is_err(), "an export never writes over another");
    assert_eq!(exports(&share), ["save 1.zip"]);
    // Import on the other PC: staged, put in place at the next start.
    stage(&theirs, &share, "save 1.zip").unwrap();
    assert!(staged(&theirs));
    assert_eq!(read(&theirs.join(SLOT)), "their progress", "nothing changes while the game runs");
    let backup = apply(&theirs, &share, "t1").unwrap().unwrap();
    assert_eq!(read(&theirs.join(SLOT)), big);
    assert_eq!(read(&theirs.join("storage/settings/a")), "my storage");
    assert!(theirs.join("saves/empty folder").is_dir());
    assert!(!staged(&theirs));
    assert_eq!(apply(&theirs, &share, "t2").unwrap(), None, "applied once");
    // The backup is a zip of the save it replaced.
    assert_eq!(backup, share.join("backup before import t1.zip"));
    stage(&third, &share, "backup before import t1.zip").unwrap();
    apply(&third, &share, "t3").unwrap();
    assert_eq!(read(&third.join(SLOT)), "their progress");
    for f in [mine, theirs, share, third] {
        let _ = std::fs::remove_dir_all(f);
    }
}

#[test]
fn a_zip_zipped_again_by_hand_imports_and_one_reaching_out_is_refused() {
    let (data, share) = (folder("byhand"), folder("share-byhand"));
    let t = (0, 0);
    // As Windows' "Compress to ZIP file" makes it: the export's folder around it.
    let wrapped = zip::write(
        &[
            ("save 1/".to_owned(), Vec::new()),
            (format!("save 1\\{}", SLOT.replace('/', "\\")), b"progress".to_vec()),
            ("save 1/readme.txt".to_owned(), b"hi".to_vec()),
        ],
        t,
    )
    .unwrap();
    std::fs::write(share.join("wrapped.zip"), wrapped).unwrap();
    stage(&data, &share, "wrapped.zip").unwrap();
    apply(&data, &share, "t").unwrap();
    assert_eq!(read(&data.join(SLOT)), "progress");
    assert!(!data.join("readme.txt").exists());
    // Names that would land outside the save are refused, and nothing is staged.
    for name in ["saves/../../evil.dll", "saves/C:/evil", "../saves/x"] {
        let zipped = zip::write(&[("saves/ok".to_owned(), b"1".to_vec()), (name.to_owned(), b"x".to_vec())], t).unwrap();
        std::fs::write(share.join("evil.zip"), zipped).unwrap();
        assert!(stage(&data, &share, "evil.zip").is_err(), "{name}");
        assert!(!staged(&data), "{name}");
    }
    // A damaged zip, and one with no save in it.
    let mut damaged = zip::write(&[("saves/a".to_owned(), b"some bytes here".to_vec())], t).unwrap();
    damaged[30 + "saves/a".len() + 2] ^= 0xff; // in the file's bytes, after its local header
    std::fs::write(share.join("damaged.zip"), damaged).unwrap();
    assert!(stage(&data, &share, "damaged.zip").is_err());
    std::fs::write(share.join("other.zip"), zip::write(&[("photo.png".to_owned(), vec![1])], t).unwrap()).unwrap();
    assert_eq!(stage(&data, &share, "other.zip").unwrap_err().kind(), io::ErrorKind::NotFound);
    std::fs::write(share.join("not a zip.zip"), b"hello").unwrap();
    assert!(stage(&data, &share, "not a zip.zip").is_err());
    assert!(!staged(&data));
    for f in [data, share] {
        let _ = std::fs::remove_dir_all(f);
    }
}

/// A zip whose parts are named in other letters (`Saves`, `STORAGE`, as a player may
/// name the folders they zip) imports, into the parts as the game names them.
#[test]
fn a_zip_with_its_parts_named_in_capitals_imports() {
    let (data, share) = (folder("capitals"), folder("share-capitals"));
    let slot = SLOT.strip_prefix("saves/").unwrap();
    let zipped = zip::write(
        &[
            (format!("my save/Saves/{slot}"), b"progress".to_vec()),
            ("my save/STORAGE/settings/a".to_owned(), b"storage".to_vec()),
        ],
        (0, 0),
    )
    .unwrap();
    std::fs::write(share.join("capitals.zip"), zipped).unwrap();
    stage(&data, &share, "capitals.zip").unwrap();
    assert!(staged(&data));
    apply(&data, &share, "t").unwrap();
    assert_eq!(read(&data.join(SLOT)), "progress");
    assert_eq!(read(&data.join("storage/settings/a")), "storage");
    let names: Vec<String> = std::fs::read_dir(&data).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    assert!(names.contains(&"saves".to_owned()) && names.contains(&"storage".to_owned()), "{names:?}");
    assert_eq!(place("Saves/a").unwrap(), Some(PathBuf::from("saves/a")));
    for f in [data, share] {
        let _ = std::fs::remove_dir_all(f);
    }
}

#[test]
fn a_zip_of_what_is_inside_the_saves_folder_imports() {
    let (data, share) = (folder("inside"), folder("share-inside"));
    let t = (0, 0);
    let slot = SLOT.strip_prefix("saves/").unwrap();
    let from_scid = slot.strip_prefix("0009000000000001/").unwrap();
    let from_container = from_scid.strip_prefix("00000000-0000-0000-0000-00007952987a/").unwrap();
    // Zipped from the player's folder (as one shared save was), from the title's, from the
    // containers themselves, and inside another folder of the zip's own.
    for (n, name) in [slot.to_owned(), from_scid.to_owned(), from_container.to_owned(), format!("mine/{slot}")].iter().enumerate() {
        let text = format!("progress {n}");
        let mut dirs: Vec<(String, Vec<u8>)> = Vec::new();
        let mut at = 0;
        while let Some(i) = name[at..].find('/') {
            at += i + 1;
            dirs.push((name[..at].to_owned(), Vec::new()));
        }
        dirs.push((name.clone(), text.clone().into_bytes()));
        dirs.push(("readme.txt".to_owned(), b"hi".to_vec()));
        std::fs::write(share.join("inside.zip"), zip::write(&dirs, t).unwrap()).unwrap();
        stage(&data, &share, "inside.zip").unwrap();
        apply(&data, &share, &format!("t{n}")).unwrap();
        assert_eq!(read(&data.join(SLOT)), text, "{name}");
        assert!(!data.join("readme.txt").exists() && !data.join("saves").join("readme.txt").exists());
    }
    for f in [data, share] {
        let _ = std::fs::remove_dir_all(f);
    }
}

#[test]
fn the_game_settings_are_never_shared_and_the_players_own_are_kept() {
    let (mine, theirs, share) = (folder("set-mine"), folder("set-theirs"), folder("set-share"));
    let user = "saves/0009000000000001/00000000-0000-0000-0000-00007952987a";
    let settings = format!("{user}/SettingsProfileSettings~0b4e25fca06268d0/v5/0");
    put(&mine.join(SLOT), "my progress");
    put(&mine.join(&settings), "my settings");
    put(&theirs.join(SLOT), "their progress");
    put(&theirs.join(&settings), "their settings");
    // Export: no settings in the zip.
    let out = export(&mine, &share, "save").unwrap();
    let names: Vec<String> = zip::read(&std::fs::read(&out).unwrap()).unwrap().into_iter().map(|e| e.0).collect();
    assert!(names.iter().any(|n| n == SLOT), "{names:?}");
    assert!(!names.iter().any(|n| n.contains("SettingsProfileSettings")), "{names:?}");
    // Import: their progress replaced, their settings kept.
    stage(&theirs, &share, "save.zip").unwrap();
    apply(&theirs, &share, "t").unwrap();
    assert_eq!(read(&theirs.join(SLOT)), "my progress");
    assert_eq!(read(&theirs.join(&settings)), "their settings");
    // A zip made before settings were left out: they are passed over on import.
    let older = zip::write(&[(SLOT.to_owned(), b"old progress".to_vec()), (settings.clone(), b"old settings".to_vec())], (0, 0)).unwrap();
    std::fs::write(share.join("older.zip"), older).unwrap();
    stage(&theirs, &share, "older.zip").unwrap();
    apply(&theirs, &share, "t2").unwrap();
    assert_eq!(read(&theirs.join(SLOT)), "old progress");
    assert_eq!(read(&theirs.join(&settings)), "their settings");
    for f in [mine, theirs, share] {
        let _ = std::fs::remove_dir_all(f);
    }
}

#[test]
fn nothing_to_export_or_import_is_refused() {
    let (data, share) = (folder("empty"), folder("share-empty"));
    assert!(export(&data, &share, "x").is_err());
    std::fs::create_dir_all(share.join("not a save")).unwrap();
    std::fs::write(share.join("notes.txt"), "x").unwrap();
    assert!(exports(&share).is_empty());
    assert!(stage(&data, &share, "not a save").is_err());
    assert!(!staged(&data));
    // A save folder put in Saves as it is (the first test build's exports) still imports.
    put(&share.join("old export").join(SLOT), "old");
    assert_eq!(exports(&share), ["old export"]);
    stage(&data, &share, "old export").unwrap();
    apply(&data, &share, "t").unwrap();
    assert_eq!(read(&data.join(SLOT)), "old");
    for f in [data, share] {
        let _ = std::fs::remove_dir_all(f);
    }
}
