use super::*;

#[test]
fn export_names_are_unique_per_dll_pattern() {
    for module in registry() {
        let mut names: Vec<_> = module.exports.iter().map(|e| e.name).collect();
        names.sort_unstable();
        let before = names.len();
        names.dedup();
        assert_eq!(
            before,
            names.len(),
            "duplicate export in module {}",
            module.name
        );
    }
}

#[test]
fn api_set_prefix_matching() {
    let m = HleModule {
        name: "t",
        dlls: &["api-ms-win-core-libraryloader-*"],
        exports: vec![],
    };
    assert!(m.serves("API-MS-WIN-CORE-LIBRARYLOADER-L1-2-0.dll"));
    assert!(!m.serves("api-ms-win-core-file-l1-1-0.dll"));
}
