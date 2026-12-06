use super::*;

/// Two publishers staging the same destination at once both succeed,
/// and neither leaves a staging file behind.
#[test]
fn concurrent_publishers_do_not_share_a_staging_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("image.bin");
    let bytes = b"a prepared image".to_vec();
    let (first, second) = (path.clone(), path.clone());
    let (first_bytes, second_bytes) = (bytes.clone(), bytes.clone());
    let (one, two) = (
        std::thread::spawn(move || write_if_changed(&first, &first_bytes)),
        std::thread::spawn(move || write_if_changed(&second, &second_bytes)),
    );
    one.join().unwrap().unwrap();
    two.join().unwrap().unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path() != path)
        .collect();
    assert!(leftovers.is_empty(), "staging files were removed: {leftovers:?}");
}

#[test]
fn rename_race_accepts_destination_with_expected_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("staging");
    let destination = dir.path().join("destination");
    let bytes = b"published image";
    std::fs::write(&staging, b"local staging").unwrap();

    publish_staging(&staging, &destination, bytes, |_, _| {
        std::fs::write(&destination, bytes).unwrap();
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "destination was published first",
        ))
    })
    .unwrap();

    assert_eq!(std::fs::read(&destination).unwrap(), bytes);
    assert!(!staging.exists());
}

#[test]
fn rename_race_rejects_unexpected_destination_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("staging");
    let destination = dir.path().join("destination");
    std::fs::write(&staging, b"local staging").unwrap();

    let error = publish_staging(&staging, &destination, b"expected", |_, _| {
        std::fs::write(&destination, b"different").unwrap();
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "destination was published first",
        ))
    })
    .unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert_eq!(std::fs::read(&destination).unwrap(), b"different");
    assert!(!staging.exists());
}

#[test]
fn failed_rename_without_destination_returns_the_error() {
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("staging");
    let destination = dir.path().join("destination");
    std::fs::write(&staging, b"local staging").unwrap();

    let error = publish_staging(&staging, &destination, b"expected", |_, _| {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "rename failed",
        ))
    })
    .unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(!destination.exists());
    assert!(!staging.exists());
}

#[test]
fn a_failed_publication_removes_its_staging_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing-parent").join("image.bin");
    assert!(write_if_changed(&path, b"bytes").is_err());
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .collect();
    assert!(leftovers.is_empty(), "no staging file survives an error");
}
