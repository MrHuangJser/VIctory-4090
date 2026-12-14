use super::*;

#[test]
fn profile_pins_accept_upstream_line_endings_only_with_exact_content() {
    let original = b"sample\r\nsecond\r\n";
    let expected = blake3::hash(original).to_hex();
    let profile = Profile {
        name: "profiles/fixture.json",
        bytes: original.len(),
        digest: "888bcf18357ca91255faac7122f4320cd4eb9fc2223d95b07ce3ac4fcfa91337",
    };
    assert_eq!(expected.as_str(), profile.digest);
    assert_eq!(profile.normalise(b"sample\nsecond\n".to_vec()).unwrap(), original);
    assert_eq!(profile.normalise(original.to_vec()).unwrap(), original);
    assert!(profile.normalise(b"sample\nsecond!".to_vec()).is_err());
    assert!(profile.normalise(vec![b'x'; original.len()+1]).is_err());
    assert!(profile.normalise(Vec::new()).is_err());
}

#[test]
fn offline_inventory_never_downloads_or_trusts_local_names() {
    let home = tempfile::tempdir().unwrap();
    assert!(resolve(home.path(), false).unwrap().is_none());
    assert!(!home.path().join("trainer").exists());
    for dir in ["trainer/v13", "vise-daily"] {
        let root = home.path().join(dir);
        std::fs::create_dir_all(root.join("profiles")).unwrap();
        for profile in PROFILES {
            std::fs::write(root.join(profile.name), vec![0; profile.bytes]).unwrap();
        }
    }
    assert!(resolve(home.path(), false).unwrap().is_none());
}
