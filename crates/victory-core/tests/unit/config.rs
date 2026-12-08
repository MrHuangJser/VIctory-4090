use super::*;
use std::ffi::OsString;

fn isolated_paths(dir: &Path) -> impl Fn(&str) -> Option<OsString> {
    move |key| match key {
        "VICTORY_CACHE_DIR" => Some(dir.join("cache").into_os_string()),
        "VICTORY_DATA_DIR" => Some(dir.join("data").into_os_string()),
        _ => None,
    }
}

#[test]
fn default_config_path_cannot_be_a_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("victory.toml");
    std::fs::create_dir(&path).unwrap();

    let error = Config::load_from(&path, |_| None).unwrap_err().to_string();
    assert!(error.contains("victory.toml"), "{error}");
    assert!(error.contains("not a regular file"), "{error}");
}

#[test]
fn explicit_config_path_cannot_be_a_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("custom.toml");
    std::fs::create_dir(&path).unwrap();
    let env = |k: &str| (k == "VICTORY_CONFIG").then(|| path.clone().into_os_string());

    let error = Config::load_from(&tmp.path().join("victory.toml"), env)
        .unwrap_err()
        .to_string();
    assert!(error.contains("custom.toml"), "{error}");
    assert!(error.contains("not a regular file"), "{error}");
}

#[test]
fn missing_default_config_is_optional() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("victory.toml");
    let cfg = Config::load_from(&path, isolated_paths(tmp.path())).unwrap();
    assert!(cfg.source.is_none());
}

#[test]
fn missing_explicit_config_does_not_fall_back_to_default() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("custom.toml");
    let default = tmp.path().join("victory.toml");
    std::fs::write(&default, "[paths]\n").unwrap();
    let env = |k: &str| (k == "VICTORY_CONFIG").then(|| path.clone().into_os_string());

    let error = Config::load_from(&default, env).unwrap_err().to_string();
    assert!(
        error.contains("VICTORY_CONFIG") && error.contains("custom.toml"),
        "{error}"
    );
    assert!(error.contains("does not exist"), "{error}");
}

#[cfg(unix)]
#[test]
fn default_config_can_link_to_a_regular_file() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("victory.toml");
    std::fs::write(
        tmp.path().join("shared.toml"),
        "[paths]\ngame_dir = 'my-game'\n",
    )
    .unwrap();
    std::os::unix::fs::symlink("shared.toml", &path).unwrap();

    let cfg = Config::load_from(&path, isolated_paths(tmp.path())).unwrap();
    assert_eq!(cfg.source, Some(path));
    assert_eq!(cfg.game_dir, Some(PathBuf::from("my-game")));
}

#[cfg(unix)]
#[test]
fn dangling_default_config_link_is_not_treated_as_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("victory.toml");
    std::os::unix::fs::symlink("missing.toml", &path).unwrap();

    let error = Config::load_from(&path, |_| None).unwrap_err().to_string();
    assert!(
        error.contains("resolving") && error.contains("victory.toml"),
        "{error}"
    );
}

#[test]
fn page_files_default_on_and_respect_the_override() {
    let resolve = |text: &str, switch: Option<&str>| {
        let file: FileConfig = toml::from_str(text).unwrap();
        Config::resolve(file.paths, None, |key| {
            (key == "VICTORY_FILE_BACKED_PAGES")
                .then(|| switch.map(OsString::from))
                .flatten()
        })
        .unwrap()
        .physical_pages_dir
    };
    let cache = "[paths]\ncache_dir = 'cache'";
    let disk = "[paths]\nphysical_pages_dir = 'pool'";
    assert_eq!(resolve(cache, None), Some(Path::new("cache").join("physical-pages")));
    assert_eq!(resolve(cache, Some("0")), None);
    assert_eq!(resolve(cache, Some("off")), None);
    assert_eq!(
        resolve(cache, Some("1")),
        Some(Path::new("cache").join("physical-pages"))
    );
    assert_eq!(resolve(disk, None), Some("pool".into()));
    assert_eq!(resolve(disk, Some("0")), None);
    assert_eq!(resolve(disk, Some("1")), Some("pool".into()));
    assert_eq!(resolve(cache, Some("native")), Some(Path::new("cache").join("physical-pages")));
    assert_eq!(resolve(disk, Some("native")), Some("pool".into()));
}

#[test]
fn page_file_directory_inside_repo_is_refused() {
    let cfg = Config {
        physical_pages_dir: Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("pages")),
        ..Default::default()
    };
    assert!(cfg.prepare_page_files().is_err());
}

#[test]
fn invalid_page_file_directory_fails_instead_of_falling_back() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("not-a-directory");
    std::fs::write(&file, []).unwrap();
    let cfg = Config {
        physical_pages_dir: Some(file),
        ..Default::default()
    };
    assert!(cfg.prepare_page_files().is_err());
}

#[test]
fn environment_overrides_file() {
    let file = FilePaths {
        game_dir: Some("from-file".into()),
        cache_dir: Some("cache-from-file".into()),
        ..Default::default()
    };
    let env = |k: &str| (k == "VICTORY_GAME_DIR").then(|| OsString::from("from-env"));
    let cfg = Config::resolve(file, None, env).unwrap();
    assert_eq!(cfg.game_dir.unwrap(), PathBuf::from("from-env"));
    assert_eq!(cfg.cache_dir, PathBuf::from("cache-from-file"));
}

#[test]
fn empty_env_values_are_ignored() {
    let file = FilePaths {
        game_dir: Some("from-file".into()),
        ..Default::default()
    };
    let env = |k: &str| (k == "VICTORY_GAME_DIR").then(OsString::new);
    let cfg = Config::resolve(file, None, env).unwrap();
    assert_eq!(cfg.game_dir.unwrap(), PathBuf::from("from-file"));
}

#[test]
fn empty_test_titles_env_is_ignored() {
    let file = FilePaths {
        test_titles: vec!["from-file".into()],
        ..Default::default()
    };
    let env = |k: &str| (k == "VICTORY_TEST_TITLES").then(OsString::new);
    let cfg = Config::resolve(file, None, env).unwrap();
    assert_eq!(cfg.test_titles, vec![PathBuf::from("from-file")]);
}

#[test]
fn test_titles_env_splits_paths() {
    let value = std::env::join_paths(["first", "second"]).unwrap();
    let file = FilePaths::default();
    let env = |k: &str| (k == "VICTORY_TEST_TITLES").then(|| value.clone());
    let cfg = Config::resolve(file, None, env).unwrap();
    assert_eq!(
        cfg.test_titles,
        vec![PathBuf::from("first"), PathBuf::from("second")]
    );
}

#[test]
fn empty_config_env_is_ignored() {
    let empty = |k: &str| (k == "VICTORY_CONFIG").then(OsString::new);
    assert_eq!(explicit_config_path(empty), None);
    let set = |k: &str| (k == "VICTORY_CONFIG").then(|| OsString::from("custom.toml"));
    assert_eq!(
        explicit_config_path(set),
        Some(PathBuf::from("custom.toml"))
    );
}

#[test]
fn example_config_parses() {
    let text = include_str!("../../../../victory.example.toml");
    let parsed: FileConfig = toml::from_str(text).unwrap();
    assert!(parsed.paths.game_dir.is_some());
}

#[test]
fn cache_inside_repo_is_refused() {
    let inside = Path::new(env!("CARGO_MANIFEST_DIR")).join("cache");
    let cfg = Config {
        cache_dir: inside,
        ..Default::default()
    };
    assert!(cfg.cache_subdir("x").is_err());
}

#[test]
fn data_inside_repo_is_refused() {
    let inside = Path::new(env!("CARGO_MANIFEST_DIR")).join("data");
    let cfg = Config {
        data_dir: inside,
        ..Default::default()
    };
    assert!(cfg.data_subdir("x").is_err());
}

fn resolve_dirs(cache: &Path, data: &Path) -> Result<Config> {
    let file = FilePaths {
        cache_dir: Some(cache.to_path_buf()),
        data_dir: Some(data.to_path_buf()),
        ..Default::default()
    };
    Config::resolve(file, None, |_| None)
}

#[test]
fn data_dir_equal_to_cache_dir_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(resolve_dirs(tmp.path(), tmp.path()).is_err());
}

#[test]
fn data_dir_inside_cache_dir_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("cache");
    assert!(resolve_dirs(&cache, &cache.join("data")).is_err());
    assert!(resolve_dirs(&cache, &cache.join("a/../data")).is_err());
}

#[test]
fn sibling_with_similar_prefix_and_cache_inside_data_are_allowed() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("cache");
    assert!(resolve_dirs(&cache, &tmp.path().join("cache-old")).is_ok());
    let data = tmp.path().join("data");
    assert!(resolve_dirs(&data.join("cache"), &data).is_ok());
}
