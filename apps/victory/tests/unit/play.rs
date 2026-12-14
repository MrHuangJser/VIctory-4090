use super::*;

#[test]
fn a_partial_sr_only_folder_does_not_hide_a_complete_download() {
    let dir = tempfile::tempdir().unwrap();
    let partial = dir.path().join("partial");
    let full = dir.path().join("full");
    std::fs::create_dir_all(&partial).unwrap();
    std::fs::create_dir_all(&full).unwrap();
    for name in ["sl.interposer.dll", "nvngx_dlss.dll"] {
        std::fs::write(partial.join(name), "synthetic").unwrap();
    }
    for name in NVIDIA {
        std::fs::write(full.join(name), "synthetic").unwrap();
    }
    assert!(has_streamline(&partial));
    assert!(!complete_streamline(&partial));
    assert!(complete_streamline(&full));
    assert_eq!(best_streamline(vec![partial.clone(), full.clone()]), Some(full));
    assert_eq!(best_streamline(vec![partial.clone()]), Some(partial));
}

#[test]
fn sha256_matches_known_test_vector_and_pins_ignore_comments() {
    assert_eq!(sha256(b"abc").unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    assert_eq!(pin("# $module = 'obsolete'\n$module = 'ok'", "$module"), Some("ok"));
    assert_eq!(pin("[string]$version = 'good',", "$version"), Some("good"));
    assert_eq!(pin("$different = 'x'", "$version"), None);
}
