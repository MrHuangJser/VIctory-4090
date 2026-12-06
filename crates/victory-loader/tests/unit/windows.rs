use super::is_simple_title_dll_name;

#[test]
fn accepts_a_normal_title_dll_name() {
    assert!(is_simple_title_dll_name("title.dll"));
}

#[test]
fn rejects_parent_components_in_title_dll_names() {
    for name in ["../outside.dll", r"..\outside.dll"] {
        assert!(!is_simple_title_dll_name(name), "{name:?}");
    }
}

#[test]
fn rejects_subdirectories_in_title_dll_names() {
    for name in ["subdir/title.dll", r"subdir\title.dll"] {
        assert!(!is_simple_title_dll_name(name), "{name:?}");
    }
}

#[test]
fn rejects_alternate_streams_and_embedded_nul() {
    for name in ["title.dll:stream", "title.dll\0"] {
        assert!(!is_simple_title_dll_name(name), "{name:?}");
    }
}

#[test]
fn rejects_absolute_and_prefixed_title_dll_names() {
    for name in [
        r"\outside.dll",
        r"C:\outside.dll",
        "C:/outside.dll",
        r"\\server\share\outside.dll",
        r"\\?\C:\outside.dll",
    ] {
        assert!(!is_simple_title_dll_name(name), "{name:?}");
    }
}
