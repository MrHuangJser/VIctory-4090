use super::check;

#[test]
fn accepts_pure_production_code_and_linked_unit_tests() {
    let ok = r#"
pub fn add(a: i32, b: i32) -> i32 { a + b }

#[cfg(test)]
fn private_test_seam() -> i32 { 42 }

#[cfg(test)]
#[path = "../tests/unit/math.rs"]
mod tests;
"#;
    assert!(check("crates/foo/src/math.rs", ok.as_bytes()).is_empty());
}

#[test]
fn ignores_files_outside_src_and_shared_any_test_mods() {
    let test_file = "#[test]\nfn works() { assert_eq!(1, 1); }\n";
    assert!(check("crates/foo/tests/unit/math.rs", test_file.as_bytes()).is_empty());
    assert!(check("crates/foo/tests/integration.rs", test_file.as_bytes()).is_empty());

    let shared = "#[cfg(any(windows, test))]\nmod platform;\n";
    assert!(check("crates/foo/src/lib.rs", shared.as_bytes()).is_empty());
}

#[test]
fn ignores_test_attr_inside_comments_and_strings() {
    let src = r##"
// #[test]
/* #[cfg(test)] mod tests { #[test] fn fake() {} } */
const DOC: &str = "#[test] fn fake() {}";
const RAW: &str = r#"#[cfg(test)] mod tests {}"#;
"##;
    assert!(check("crates/foo/src/doc.rs", src.as_bytes()).is_empty());
}

#[test]
fn rejects_inline_test_fn_and_inline_test_module() {
    let bare = "#[test]\nfn nope() {}\n";
    assert!(!check("crates/foo/src/lib.rs", bare.as_bytes()).is_empty());

    let inline = "#[cfg(test)]\nmod tests {\n    #[test]\n    fn nope() {}\n}\n";
    let probs = check("crates/foo/src/lib.rs", inline.as_bytes());
    assert!(probs.len() >= 2, "expected both #[test] and inline mod errors: {probs:?}");
}

#[test]
fn rejects_test_files_and_unredirected_test_mods_in_src() {
    assert!(!check("crates/foo/src/tests.rs", b"").is_empty());
    assert!(!check("crates/foo/src/bar/baz_tests.rs", b"").is_empty());
    assert!(!check("crates/foo/src/tests/helper.rs", b"").is_empty());

    let missing_path = "#[cfg(test)]\nmod tests;\n";
    assert!(!check("crates/foo/src/bar.rs", missing_path.as_bytes()).is_empty());

    let wrong_path = "#[cfg(test)]\n#[path = \"bar/tests.rs\"]\nmod tests;\n";
    assert!(!check("crates/foo/src/bar.rs", wrong_path.as_bytes()).is_empty());

    assert!(!check("apps/victory/tests/unit/main.rs", b"").is_empty());
}

#[test]
fn rejects_tests_unit_main_rs_auto_discovery_trap() {
    assert!(!check("apps/victory/tests/unit/main.rs", b"").is_empty());
    assert!(check("apps/victory/tests/unit/app.rs", b"").is_empty());
}
