//! Fingerprints the shader translator, so that cached translations
//! (`src/shader_cache.rs`) last until the translator itself changes and not
//! only until the next build of anything.
//!
//! Only the transitive `Cargo.lock` dependency closure rooted at
//! `"victory-shader"` enters `VICTORY_TRANSLATOR` (adapted from
//! `vodka-my-fork` `a3fb7bb8`), so adding or bumping unrelated workspace/app
//! dependencies (such as `mimalloc` or `fast-bcpack`) does not invalidate
//! users' shader caches.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

fn is_test_path(path: &Path) -> bool {
    if path.components().any(|c| {
        let s = c.as_os_str().to_string_lossy();
        s == "tests" || s.ends_with("_tests")
    }) {
        return true;
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == "tests.rs" || n.ends_with("_tests.rs"))
}

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if is_test_path(&path) {
            continue;
        }
        if path.is_dir() {
            files(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn lower_hex(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Canonical `Cargo.lock` v4 package records restricted to the transitive
/// dependency closure rooted at `root_pkg` (default `"victory-shader"`),
/// including resolved dependency edges so rewiring versions inside the
/// closure always changes the digest while unrelated packages do not.
pub fn translator_lock_for(text: &str, root_pkg: &str) -> Result<String, String> {
    fn quoted(s: &str) -> Result<&str, String> {
        s.strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .filter(|s| !s.is_empty() && !s.contains(['"', '\\']) && !s.contains(char::is_control))
            .ok_or_else(|| format!("invalid Cargo.lock string: {s}"))
    }

    fn valid_version(version: &str) -> bool {
        let number = |s: &str| {
            (s == "0" || !s.starts_with('0'))
                && s.bytes().all(|c| c.is_ascii_digit())
                && s.parse::<u64>().is_ok()
        };
        let identifiers = |s: &str, prerelease: bool| {
            s.split('.').all(|id| {
                !id.is_empty()
                    && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                    && !(prerelease
                        && id.len() > 1
                        && id.starts_with('0')
                        && id.bytes().all(|c| c.is_ascii_digit()))
            })
        };
        let (version, build) = version.split_once('+').unwrap_or((version, "0"));
        let (core, pre) = version.split_once('-').unwrap_or((version, "0"));
        core.split('.').count() == 3
            && core.split('.').all(number)
            && identifiers(pre, true)
            && identifiers(build, false)
    }

    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('#'))
        .peekable();
    if lines.next() != Some("version = 4") {
        return Err("expected Cargo.lock version 4".into());
    }
    let mut packages = BTreeMap::new();
    let mut references = BTreeMap::new();
    while let Some(header) = lines.next() {
        if header != "[[package]]" {
            return Err(format!("unexpected Cargo.lock line: {header}"));
        }
        let mut field = |prefix: &str| {
            lines
                .next_if(|s| s.starts_with(prefix))
                .map(|s| quoted(&s[prefix.len()..]))
                .transpose()
        };
        let name = field("name = ")?.ok_or("missing package name")?;
        let version = field("version = ")?.ok_or("missing package version")?;
        let source = field("source = ")?.unwrap_or("");
        let checksum = field("checksum = ")?.unwrap_or("");
        if !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
            || !valid_version(version)
            || source.contains(char::is_whitespace)
            || !(source.is_empty() || source.starts_with("git+") || source.starts_with("registry+"))
            || (source.starts_with("registry+") && checksum.is_empty())
            || (!checksum.is_empty() && (checksum.len() != 64 || !lower_hex(checksum)))
        {
            return Err(format!("invalid Cargo.lock package: {name} {version}"));
        }
        let mut dependencies = Vec::new();
        if lines.next_if_eq(&"dependencies = [").is_some() {
            loop {
                let line = lines.next().ok_or("unterminated dependencies")?;
                if line == "]" {
                    break;
                }
                dependencies.push(quoted(line.strip_suffix(',').ok_or("invalid dependency")?)?);
            }
        }
        let id = (name, version, source);
        if packages.insert(id, (checksum, dependencies)).is_some() {
            return Err(format!("duplicate Cargo.lock package: {id:?}"));
        }
        // Cargo adds qualifiers when other packages share a name or version.
        // Resolve every spelling to the same identity, marking collisions ambiguous.
        let mut register = |key| {
            references
                .entry(key)
                .and_modify(|v| *v = None)
                .or_insert(Some(id));
        };
        register(name.to_owned());
        register(format!("{name} {version}"));
        if !source.is_empty() {
            let origin = source.split_once('#').map_or(source, |(url, _)| url);
            register(format!("{name} {version} ({origin})"));
        }
    }

    let resolve = |key: &str| {
        references
            .get(key)
            .copied()
            .flatten()
            .ok_or_else(|| format!("missing or ambiguous Cargo.lock package: {key}"))
    };
    let root = resolve(root_pkg)?;
    if !root.2.is_empty() {
        return Err(format!("expected local {root_pkg} package"));
    }
    let mut graph = BTreeMap::new();
    for (id, (checksum, dependencies)) in packages {
        let mut edges = BTreeSet::new();
        for dep in dependencies {
            if !edges.insert(resolve(dep)?) {
                return Err(format!("duplicate dependency of {}: {dep}", id.0));
            }
        }
        graph.insert(id, (checksum, edges));
    }
    let mut pending = vec![root];
    let mut closure = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if closure.insert(id) {
            pending.extend(&graph[&id].1);
        }
    }

    // Include resolved edges as well as package contents so rewiring two
    // versions of a dependency changes the hash even if the node set is unchanged.
    let mut records = String::new();
    for id @ (name, version, source) in closure {
        let (checksum, edges) = &graph[&id];
        writeln!(records, "[[package]]\n{name}\t{version}\t{source}\t{checksum}").unwrap();
        for (dep_name, dep_version, dep_source) in edges {
            writeln!(records, "{dep_name}\t{dep_version}\t{dep_source}").unwrap();
        }
    }
    Ok(records)
}

pub fn translator_lock(text: &str) -> Result<String, String> {
    translator_lock_for(text, "victory-shader")
}

/// Computes the deterministic `VICTORY_TRANSLATOR` fingerprint for workspace
/// `root`, returning `(hex_digest, watched_paths)`.
///
/// Covers:
/// - `crates/victory-shader/src/**` (excluding test files)
/// - `crates/victory-shader/Cargo.toml`
/// - `crates/victory-gpu/src/shader_cache.rs`
/// - `Cargo.toml` (workspace root)
/// - `rust-toolchain.toml`
/// - `Cargo.lock` filtered strictly to the `"victory-shader"` dependency closure
pub fn compute_translator_fingerprint(root: &Path) -> Result<(String, Vec<PathBuf>), String> {
    let lock_path = root.join("Cargo.lock");
    let mut all = vec![
        root.join("crates/victory-shader/Cargo.toml"),
        root.join("crates/victory-gpu/src/shader_cache.rs"),
        root.join("Cargo.toml"),
        lock_path.clone(),
        root.join("rust-toolchain.toml"),
    ];
    let source = root.join("crates/victory-shader/src");
    files(&source, &mut all);
    all.sort();
    let mut hash = blake3::Hasher::new();
    for path in &all {
        let rel = path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let raw = std::fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
        let mut bytes: Vec<u8> = raw.into_iter().filter(|&b| b != 13).collect();
        if *path == lock_path {
            let text = std::str::from_utf8(&bytes)
                .map_err(|e| format!("invalid UTF-8 in {}: {e}", path.display()))?;
            bytes = translator_lock(text)?.into_bytes();
        }
        hash.update(rel.as_bytes());
        hash.update(&(bytes.len() as u64).to_le_bytes());
        hash.update(&bytes);
    }
    Ok((hash.finalize().to_hex().to_string(), all))
}

#[cfg(not(test))]
fn main() {
    let here = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let root = here.join("../..");
    let source = root.join("crates/victory-shader/src");
    println!("cargo:rerun-if-changed={}", source.display());
    let (digest, watched) = compute_translator_fingerprint(&root)
        .unwrap_or_else(|e| panic!("failed to fingerprint victory-shader translator: {e}"));
    for path in &watched {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    println!("cargo:rerun-if-changed=build.rs");
    // The build the F3 panel names: `VICTORY_BUILD_NAME` when set, else the
    // release tag it was built at (v2026.11.28.03), with the commits since
    // when it was built later (v2026.11.28.03-290), else the commit.
    println!("cargo:rerun-if-env-changed=VICTORY_BUILD_NAME");
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(&here)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    for path in ["HEAD", "logs/HEAD", "packed-refs", "refs/tags"] {
        if let Some(p) = git(&["rev-parse", "--path-format=absolute", "--git-path", path]) {
            println!("cargo:rerun-if-changed={p}");
        }
    }
    let build = std::env::var("VICTORY_BUILD_NAME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| {
            match git(&["describe", "--tags", "--match", "v20*", "--long", "HEAD"]) {
                // tag-commits-gHASH
                Some(d) => {
                    let mut parts = d.rsplitn(3, '-');
                    let (_, since, tag) = (
                        parts.next(),
                        parts.next().unwrap_or("0"),
                        parts.next().unwrap_or(&d),
                    );
                    if since == "0" {
                        tag.to_owned()
                    } else {
                        format!("{tag}-{since}")
                    }
                }
                None => git(&["rev-parse", "--short=8", "HEAD"]).unwrap_or_else(|| "unknown".to_owned()),
            }
        });
    println!("cargo:rustc-env=VICTORY_BUILD={build}");
    println!("cargo:rustc-env=VICTORY_TRANSLATOR={digest}");
}
