use super::absent_title_dlls;

#[test]
fn title_dlls_missing_from_the_folder_are_named_once() {
    // The host provides kernel32, our runtime d3d12_xs; the rest are the
    // title's own (#930: the four DLLs beside the executable missing).
    let wanted = |dll: &str| {
        !["KERNEL32.dll", "d3d12_xs.dll"]
            .iter()
            .any(|h| h.eq_ignore_ascii_case(dll))
    };
    let imported = [
        "KERNEL32.dll",
        "d3d12_xs.dll",
        "XboxBvhBuilder.dll",
        "MSVCP140.dll",
        "Bink2Scarlett.dll",
        "xboxbvhbuilder.dll",
    ];
    let mapped = ["msvcp140.dll"];
    assert_eq!(
        absent_title_dlls(&imported, &mapped, &wanted),
        ["XboxBvhBuilder.dll", "Bink2Scarlett.dll"]
    );
}

#[test]
fn a_complete_package_has_nothing_absent() {
    let wanted = |dll: &str| dll.starts_with("Title");
    assert!(absent_title_dlls(&["Title.dll", "Host.dll"], &["TITLE.DLL"], &wanted).is_empty());
    assert!(absent_title_dlls(&[], &[], &wanted).is_empty());
}
