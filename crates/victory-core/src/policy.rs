//! Rule #1, enforced at runtime: game-derived data never lands in the repo.
//!
//! Everything VIctory produces from the user's files (converted assets,
//! prepared images, shader caches, crash dumps) is as much "from the game"
//! as the files themselves. Every tool that writes such output must call
//! [`ensure_outside_repo`] on the destination first. The static half of the
//! rule is `cargo xtask policy`, which checks what git tracks.

use std::path::{Component, Path, PathBuf};

/// Marker file at the root of the source tree.
pub const ROOT_MARKER: &str = ".victory-root";

/// Only the tests need to construct a path inside the real checkout.
#[cfg(test)]
fn compiled_workspace_root() -> PathBuf {
    // crates/victory-core -> workspace root
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

// env!("CARGO_MANIFEST_DIR") in runtime code embeds the builder's absolute
// path, even under --remap-path-prefix. Retain a compile-time root tag, not
// that string. This is an extra DENY condition only: no tag can allow a path
// past the canonical marker check. A collision can only refuse another path.
// https://doc.rust-lang.org/rustc/remap-source-paths.html
const fn root_tag(bytes: &[u8], end: usize) -> u64 {
    let mut tag = 0xcbf2_9ce4_8422_2325_u64;
    let mut i = 0;
    while i < end {
        let mut byte = bytes[i];
        if cfg!(windows) {
            byte = if byte == b'/' { b'\\' } else { byte.to_ascii_lowercase() };
        }
        tag = (tag ^ byte as u64).wrapping_mul(0x100_0000_01b3);
        i += 1;
    }
    tag
}

fn is_build_root(path: &Path) -> bool {
    const MANIFEST: &[u8] = env!("CARGO_MANIFEST_DIR").as_bytes();
    const LEN: usize = MANIFEST.len() - "/crates/victory-core".len();
    const TAG: u64 = root_tag(MANIFEST, LEN);
    let Some(s) = path.to_str() else { return false };
    #[cfg(windows)]
    let s = s.strip_prefix(r"\\?\").unwrap_or(s);
    s.len() == LEN && root_tag(s.as_bytes(), LEN) == TAG
}

#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error(
        "refusing to use {path} for game-derived data: it is inside the VIctory source tree \
         ({root}). Keep game files, caches and outputs outside the repository \
         (see docs/asset-policy.md)"
    )]
    InsideRepo { path: PathBuf, root: PathBuf },
    #[error("cannot resolve {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

/// Returns `Ok` only if `path` is outside every VIctory source tree.
///
/// `path` does not have to exist yet. Two checks are made:
/// 1. it is not below the source tree this binary was built from;
/// 2. none of its ancestors contains the [`ROOT_MARKER`] file (catches
///    other clones/copies of the repository).
pub fn ensure_outside_repo(path: &Path) -> Result<(), PolicyError> {
    let resolved = resolve(path)?;

    for ancestor in resolved.ancestors() {
        if is_build_root(ancestor) || ancestor.join(ROOT_MARKER).is_file() {
            return Err(PolicyError::InsideRepo {
                path: path.to_path_buf(),
                root: ancestor.to_path_buf(),
            });
        }
    }
    Ok(())
}

/// True if `path` is `root` or lies below it, after resolving symlinks and
/// `..` (neither path has to exist yet). Compares whole components, so
/// `cache-old` is not inside `cache`.
pub fn is_within(path: &Path, root: &Path) -> Result<bool, PolicyError> {
    Ok(resolve(path)?.starts_with(resolve(root)?))
}

/// Canonicalizes the longest existing prefix of `path` and re-appends the
/// rest, so that paths which do not exist yet can still be compared.
fn resolve(path: &Path) -> Result<PathBuf, PolicyError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|source| PolicyError::Io {
                path: path.to_path_buf(),
                source,
            })?
            .join(path)
    };

    let mut existing = absolute.as_path();
    let mut rest = Vec::new();
    loop {
        match std::fs::canonicalize(existing) {
            Ok(canon) => {
                let mut out = canon;
                for component in rest.iter().rev() {
                    out.push(component);
                }
                return Ok(normalize(&out));
            }
            Err(source) => match (existing.parent(), existing.file_name()) {
                (Some(parent), Some(name)) => {
                    rest.push(name.to_os_string());
                    existing = parent;
                }
                // `file_name()` is None for a trailing `..`; keep it so `normalize` resolves it.
                (Some(parent), None) if existing.ends_with("..") => {
                    rest.push("..".into());
                    existing = parent;
                }
                _ => {
                    return Err(PolicyError::Io {
                        path: path.to_path_buf(),
                        source,
                    });
                }
            },
        }
    }
}

/// Removes `.` and resolves `..` lexically (only used on the non-existing tail).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
#[path = "../tests/unit/policy.rs"]
mod tests;
