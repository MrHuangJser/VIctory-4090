use super::*;

#[test]
fn known_builds_are_well_formed() {
    for build in KNOWN_BUILDS {
        assert_eq!(build.blake3.len(), 64);
        assert!(build.blake3.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(
            identify(&build.blake3.to_uppercase()).map(|b| b.label),
            Some(build.label)
        );
        for patch in build.patches {
            assert!(!patch.write.is_empty(), "{}", patch.name);
            assert_eq!(patch.expect.len(), patch.write.len(), "{}", patch.name);
        }
    }
    assert!(identify("00").is_none());
}

#[test]
fn required_files_are_relative_and_sized() {
    for build in KNOWN_BUILDS {
        for file in build.required_files {
            assert!(
                !file.path.starts_with('/')
                    && !file.path.contains('\\')
                    && !file.path.contains(".."),
                "{}",
                file.path
            );
            assert!(file.size > 0 && !file.without.is_empty(), "{}", file.path);
        }
    }
}

/// A package folder of our own making, with the build's required files
/// at the given sizes (`None`: left out).
fn package(name: &str, sizes: &[Option<u64>]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("victory-game-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (file, size) in KNOWN_BUILDS[0].required_files.iter().zip(sizes) {
        if let Some(size) = size {
            let path = file
                .path
                .split('/')
                .fold(dir.clone(), |p, part| p.join(part));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::File::create(&path)
                .unwrap()
                .set_len(*size)
                .unwrap();
        }
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_complete_package_passes() {
    let build = &KNOWN_BUILDS[0];
    let sizes: Vec<_> = build.required_files.iter().map(|f| Some(f.size)).collect();
    let dir = package("complete", &sizes);
    assert_eq!(check_package(build, &dir), PackageCheck::default());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_missing_or_resized_file_is_named() {
    let build = &KNOWN_BUILDS[0];
    let none: Vec<_> = build.required_files.iter().map(|_| None).collect();
    let dir = package("missing", &none);
    let check = check_package(build, &dir);
    assert_eq!(check.missing.len(), build.required_files.len());
    assert!(check.other_size.is_empty());
    let _ = std::fs::remove_dir_all(&dir);

    let short: Vec<_> = build
        .required_files
        .iter()
        .map(|f| Some(f.size / 2))
        .collect();
    let dir = package("short", &short);
    let check = check_package(build, &dir);
    assert!(check.missing.is_empty());
    assert_eq!(
        check
            .other_size
            .iter()
            .map(|(f, n)| (f.path, *n))
            .collect::<Vec<_>>(),
        build
            .required_files
            .iter()
            .map(|f| (f.path, f.size / 2))
            .collect::<Vec<_>>()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
