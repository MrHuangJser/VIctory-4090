//! Tier 2 verification of `crates/victory-gpu/build.rs` `VICTORY_TRANSLATOR`
//! fingerprinting (`a3fb7bb8` adapted for `victory-shader`):
//! - hashes ONLY the `Cargo.lock` transitive dependency closure rooted at
//!   `"victory-shader"`, so adding/bumping unrelated packages (`mimalloc`,
//!   `fast-bcpack`, app versions) preserves the fingerprint;
//! - invalidates immediately when any direct or transitive dependency of
//!   `"victory-shader"` changes, or when `shader_cache.rs` / root `Cargo.toml`
//!   / `victory-shader/src/**` changes.

#[path = "../build.rs"]
mod build_script;

use std::fs;
use std::path::Path;

use build_script::{compute_translator_fingerprint, translator_lock};

fn write_minimal_workspace(root: &Path, lock: &str) {
    fs::create_dir_all(root.join("crates/victory-shader/src")).unwrap();
    fs::create_dir_all(root.join("crates/victory-gpu/src")).unwrap();
    fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
    fs::write(root.join("rust-toolchain.toml"), "[toolchain]\nchannel = \"1.98.1\"\n").unwrap();
    fs::write(
        root.join("crates/victory-shader/Cargo.toml"),
        "[package]\nname = \"victory-shader\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/victory-shader/src/lib.rs"),
        "pub fn emit() {}\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/victory-gpu/src/shader_cache.rs"),
        "pub const CACHE_VERSION: u32 = 1;\n",
    )
    .unwrap();
    fs::write(root.join("Cargo.lock"), lock).unwrap();
}

#[test]
fn real_workspace_lockfile_closure_ignores_unrelated_deps_and_tracks_shader_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let real_lock = include_str!("../../../Cargo.lock").replace("\r\n", "\n");
    write_minimal_workspace(tmp.path(), &real_lock);

    let (base, _) = compute_translator_fingerprint(tmp.path()).unwrap();

    // 1. Adding brand-new unrelated crates or bumping unrelated workspace deps
    //    (`victory` app version, `mimalloc`, `fast-bcpack`) MUST NOT change the
    //    fingerprint!
    let extra_pkgs = concat!(
        "\n[[package]]\n",
        "name = \"synthetic-unrelated-allocator\"\n",
        "version = \"0.1.52\"\n",
        "source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        "checksum = \"1111111111111111111111111111111111111111111111111111111111111111\"\n",
        "\n[[package]]\n",
        "name = \"synthetic-unrelated-codec\"\n",
        "version = \"0.2.0\"\n",
        "source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        "checksum = \"2222222222222222222222222222222222222222222222222222222222222222\"\n",
    );
    let mut with_unrelated = format!("{real_lock}{extra_pkgs}");
    // Also mutate real unrelated packages (`mimalloc`, `fast-bcpack`) if present.
    for unrelated_dep in ["mimalloc", "fast-bcpack"] {
        if let Some(start) = with_unrelated.find(&format!("name = \"{unrelated_dep}\"\n")) {
            let checksum_tag = "checksum = \"";
            if let Some(rel) = with_unrelated[start..].find(checksum_tag) {
                let at = start + rel + checksum_tag.len();
                let replacement = if with_unrelated.as_bytes()[at] == b'0' { "1" } else { "0" };
                with_unrelated.replace_range(at..at + 1, replacement);
            }
        }
    }
    // Also bump `victory` app version in Cargo.lock.
    let (prefix, rest) = with_unrelated.split_once("name = \"victory\"\nversion = \"").unwrap();
    let (_, tail) = rest.split_once('"').unwrap();
    with_unrelated = format!("{prefix}name = \"victory\"\nversion = \"9.9.9\"{tail}");
    fs::write(tmp.path().join("Cargo.lock"), &with_unrelated).unwrap();
    let (after_unrelated, _) = compute_translator_fingerprint(tmp.path()).unwrap();
    assert_eq!(
        base, after_unrelated,
        "adding/mutating unrelated deps or bumping app version must keep VICTORY_TRANSLATOR stable"
    );

    // 2. Changing a direct dependency (`blake3`) OR a transitive dependency (`arrayvec`)
    //    of `victory-shader` MUST change the fingerprint!
    for dep_name in ["blake3", "arrayvec"] {
        let start = real_lock
            .find(&format!("name = \"{dep_name}\"\n"))
            .unwrap_or_else(|| panic!("{dep_name} should exist in Cargo.lock"));
        let checksum_tag = "checksum = \"";
        let at = start + real_lock[start..].find(checksum_tag).unwrap() + checksum_tag.len();
        let mut mutated = real_lock.clone();
        let replacement = if mutated.as_bytes()[at] == b'0' { "1" } else { "0" };
        mutated.replace_range(at..at + 1, replacement);
        fs::write(tmp.path().join("Cargo.lock"), &mutated).unwrap();
        let (changed, _) = compute_translator_fingerprint(tmp.path()).unwrap();
        assert_ne!(
            base, changed,
            "mutating victory-shader closure package `{dep_name}` must change VICTORY_TRANSLATOR"
        );
    }

    // 3. Restore lockfile and verify `shader_cache.rs` & root `Cargo.toml` remain hashed.
    fs::write(tmp.path().join("Cargo.lock"), &real_lock).unwrap();
    assert_eq!(compute_translator_fingerprint(tmp.path()).unwrap().0, base);

    fs::write(
        tmp.path().join("crates/victory-gpu/src/shader_cache.rs"),
        "pub const CACHE_VERSION: u32 = 2;\n",
    )
    .unwrap();
    assert_ne!(
        compute_translator_fingerprint(tmp.path()).unwrap().0,
        base,
        "editing shader_cache.rs must change VICTORY_TRANSLATOR"
    );
    fs::write(
        tmp.path().join("crates/victory-gpu/src/shader_cache.rs"),
        "pub const CACHE_VERSION: u32 = 1;\n",
    )
    .unwrap();

    fs::write(
        tmp.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/victory-shader\"]\n",
    )
    .unwrap();
    assert_ne!(
        compute_translator_fingerprint(tmp.path()).unwrap().0,
        base,
        "editing root Cargo.toml must change VICTORY_TRANSLATOR"
    );
}

#[test]
fn lock_qualifiers_edges_and_malformed_inputs_are_handled_strictly() {
    let shader = "[[package]]\nname = \"victory-shader\"\nversion = \"0.1.0\"\n";
    let dep = "[[package]]\nname = \"dep\"\nversion = \"1.0.0\"\nsource = \"git+https://a#abc\"\n";
    let edge = |id: &str| format!("{shader}dependencies = [\n \"{id}\",\n]\n");

    let original = translator_lock(&format!("version = 4\n{}{dep}", edge("dep"))).unwrap();
    let second = dep.replace("1.0.0", "2.0.0");
    let lock = format!("version = 4\n{second}{dep}{}", edge("dep 1.0.0"));
    assert_eq!(original, translator_lock(&lock).unwrap());

    let other = dep.replace("https://a", "https://b");
    let qualified = format!("version = 4\n{other}{dep}{}", edge("dep 1.0.0 (git+https://a)"));
    assert_eq!(original, translator_lock(&qualified).unwrap());
    assert_ne!(
        original,
        translator_lock(&lock.replace("dep 1.0.0", "dep 2.0.0")).unwrap()
    );

    // Rewiring an edge between two reachable versions must change the digest.
    let both = format!(
        "version = 4\n{dep}{second}{shader}dependencies = [\n \"dep 1.0.0\",\n \"dep 2.0.0\",\n \"helper\",\n]\n"
    );
    let via_helper = |id| {
        let helper = edge(id).replace("victory-shader", "helper");
        translator_lock(&format!("{both}{helper}")).unwrap()
    };
    assert_ne!(via_helper("dep 1.0.0"), via_helper("dep 2.0.0"));

    // Reject malformed, ambiguous, or missing-root lockfiles.
    for invalid in [
        "invalid".to_owned(),
        "version = 4\n[[package]]\nname = \"other\"\nversion = \"1.0.0\"\n".to_owned(),
        lock.replace("dep 1.0.0", "dep"),
        lock.replace("dep 1.0.0", "missing"),
        lock.replace("dep 1.0.0", "dep 9.0.0"),
        lock.replace("1.0.0", "bad"),
        lock.replace("]\n", ""),
        format!("{lock}{dep}"),
        format!("{lock}unknown = 1\n"),
    ] {
        assert!(
            translator_lock(&invalid).is_err(),
            "malformed lockfile must fail strictly:\n{invalid}"
        );
    }
}
