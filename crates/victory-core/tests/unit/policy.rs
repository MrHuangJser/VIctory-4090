use super::*;

#[test]
fn build_root_tag_recognises_the_canonical_checkout_without_a_prefix_match() {
    let root = compiled_workspace_root().canonicalize().unwrap();
    assert!(is_build_root(&root));
    assert!(!is_build_root(&root.join("nested")));
    let sibling = root.with_file_name("not-the-same-checkout");
    assert!(!is_build_root(&sibling));
    #[cfg(windows)]
    assert!(is_build_root(Path::new(&root.to_string_lossy().to_ascii_uppercase())));
}

#[test]
fn rejects_paths_inside_this_repo() {
    let inside = compiled_workspace_root().join("cache").join("textures");
    assert!(matches!(
        ensure_outside_repo(&inside),
        Err(PolicyError::InsideRepo { .. })
    ));
    let sneaky = std::env::temp_dir().join("..").join("x"); // sanity: no panic
    let _ = ensure_outside_repo(&sneaky);
}

#[test]
fn rejects_dotdot_escapes_back_into_repo() {
    let root = compiled_workspace_root();
    let path = root
        .join("crates")
        .join("..")
        .join("not-yet-created")
        .join("out");
    assert!(ensure_outside_repo(&path).is_err());
}

#[test]
fn rejects_other_clones_via_marker() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join(ROOT_MARKER), "").unwrap();
    assert!(ensure_outside_repo(&tmp.path().join("cache")).is_err());
}

#[test]
fn accepts_unrelated_directories() {
    let tmp = tempfile::tempdir().unwrap();
    ensure_outside_repo(&tmp.path().join("does").join("not").join("exist")).unwrap();
}

#[test]
fn resolves_dot_dot_in_a_path_that_does_not_exist_yet() {
    let base = std::env::temp_dir().join("victory-policy-no-such");
    let path = base.join("a").join("..").join("b");
    let resolved = resolve(&path).expect("a `..` in the missing tail must resolve lexically");
    assert_eq!(resolved, resolve(&base.join("b")).unwrap());
}
