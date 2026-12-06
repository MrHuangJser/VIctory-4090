use super::check_package_files;

#[test]
fn a_missing_required_file_stops_the_run_unless_skipped() {
    let build = &victory_game::KNOWN_BUILDS[0];
    assert!(!build.required_files.is_empty());
    let dir = std::env::temp_dir().join(format!("victory-package-check-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let err = check_package_files(build, &dir, true, None).unwrap_err().to_string();
    assert!(err.contains("ttdb_graphics.ttpf") && err.contains("VICTORY_SKIP_FILE_CHECK=1"), "{err}");
    assert!(check_package_files(build, &dir, true, Some("1")).is_ok());
    assert!(check_package_files(build, &dir, false, None).is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}
