//! One-file distribution of the reviewed, offline v13 trainer. The original
//! VISE loader takes a real directory, as do Luau's require and storage APIs.
//! Only the title child materialises that directory (or an explicit offline
//! check). A launcher never searches for a runtime next to the executable.
//!
//! Pin every reviewed file for the lifetime of the session. Reject junctions,
//! link aliases, additional scripts and plugins. Repair in a fresh directory;
//! never delete user files or copy executable content out of the old cache.
//! https://doc.rust-lang.org/std/os/windows/fs/trait.OpenOptionsExt.html#tymethod.share_mode
//! https://github.com/letilav0/VISE/releases/tag/v0.4.0

use anyhow::{Context, Result, ensure};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Release;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_READ, GetFileInformationByHandle,
};

use crate::{play, session};
use victory_core::ensure_outside_repo;

include!(concat!(env!("OUT_DIR"), "/trainer_files.rs"));

#[path = "trainer_profiles.rs"]
mod profiles;

pub(crate) const BUNDLED: bool = !FILES.is_empty();
const STORAGE: &str = "scripts/.data/victory_trainer_menu.json";
const DIRS: &[&str] = &["licenses", "plugins", "profiles", "scripts", "scripts/lib", "scripts/.data"];
const LOG: &str = "vise.log";

pub(crate) fn requested() -> bool {
    BUNDLED && std::env::var_os("VICTORY_TRAINER").is_some_and(|v| v == "1")
}

pub(crate) struct Package {
    pub root: PathBuf,
    _pins: Vec<File>,
    _exclusive: File,
}

fn plain(meta: &fs::Metadata) -> bool {
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
}

fn directory(path: &Path) -> Result<()> {
    let meta = path.symlink_metadata()?;
    ensure!(meta.is_dir() && plain(&meta), "refusing redirected trainer directory");
    ensure_outside_repo(path)?;
    Ok(())
}

fn regular(file: &File) -> Result<()> {
    let meta = file.metadata()?;
    ensure!(meta.is_file() && plain(&meta), "refusing redirected trainer file");
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file owns the live Windows handle and info is a valid output buffer.
    ensure!(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0,
        "cannot check trainer file identity");
    ensure!(info.nNumberOfLinks == 1, "refusing hard-linked trainer file");
    Ok(())
}

fn pin(path: &Path) -> Result<File> {
    let file = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path)?;
    regular(&file)?;
    Ok(file)
}

fn create(path: &Path, contents: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(contents)?;
    Ok(())
}

fn verify(root: &Path, files: &[(&str, &[u8])]) -> Result<Vec<File>> {
    directory(root)?;
    // VISE discovers plugins and scripts by enumeration, not only by name.
    // Check the entire layout, not just the existence of the expected DLL.
    for dir in std::iter::once("").chain(DIRS.iter().copied()) {
        let folder = root.join(dir);
        directory(&folder)?;
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let name = entry.file_name().into_string().map_err(|_| anyhow::anyhow!("invalid file name"))?;
            let rel = if dir.is_empty() { name } else { format!("{dir}/{name}") };
            if DIRS.contains(&rel.as_str()) {
                directory(&entry.path())?;
            } else if rel == STORAGE || rel == LOG {
                pin(&entry.path())?;
            } else {
                ensure!(files.iter().any(|(path, _)| *path == rel), "unexpected trainer file: {rel}");
            }
        }
    }
    let mut pinned = Vec::with_capacity(files.len());
    for &(name, expected) in files {
        let mut file = pin(&root.join(name)).with_context(|| format!("checking {name}"))?;
        ensure!(file.metadata()?.len() == expected.len() as u64, "incorrect size: {name}");
        let mut data = Vec::with_capacity(expected.len());
        file.read_to_end(&mut data)?;
        ensure!(data == expected, "trainer file mismatch: {name}");
        pinned.push(file);
    }
    Ok(pinned)
}

fn unique() -> String {
    use std::hash::{BuildHasher, RandomState};
    let seed = RandomState::new().hash_one((std::process::id(), std::time::Instant::now()));
    format!("{}-{seed:016x}", std::process::id())
}

// Only this one data file may follow a cache repair or an in-place upgrade.
// Never resolve a legacy configuration's script path. In particular the
// release check, a disabled trainer and a skipped launch never import it.
fn copy_storage(root: &Path, target: &Path) -> Result<bool> {
    if target.join(STORAGE).try_exists()? || !root.try_exists()? {
        return Ok(false);
    }
    directory(root)?;
    for part in ["scripts", "scripts/.data"] {
        let path = root.join(part);
        if !path.try_exists()? {
            return Ok(false);
        }
        directory(&path)?;
    }
    let path = root.join(STORAGE);
    if path.try_exists()? {
        let file = pin(&path)?;
        ensure!(file.metadata()?.len() <= 1024 * 1024, "oversized trainer preferences");
        let mut data = Vec::new();
        file.take(1024 * 1024 + 1).read_to_end(&mut data)?;
        ensure!(data.len() <= 1024 * 1024, "oversized trainer preferences");
        let text = std::str::from_utf8(&data)?.trim();
        ensure!(text.starts_with('{') && text.ends_with('}'), "not a trainer preferences object");
        create(&target.join(STORAGE), &data)?;
        return Ok(true);
    }
    Ok(false)
}

fn install(home: &Path, files: &[(&str, &[u8])]) -> Result<Package> {
    ensure!(!files.is_empty(), "source-only build: use the packaged victory.exe");
    let parent = std::path::absolute(home)?.join("trainer");
    ensure_outside_repo(&parent)?;
    fs::create_dir_all(&parent)?;
    directory(&parent)?;
    let exclusive = OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .share_mode(0).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(parent.join("v13.lock"))
        .context("trainer cache is in use or inaccessible")?;
    regular(&exclusive)?;
    let root = parent.join("v13");
    let pins = match verify(&root, files) {
        Ok(pins) => pins,
        Err(reason) => {
            let had_cache = root.try_exists()?;
            if had_cache {
                directory(&root)?;
                eprintln!("trainer: rebuilding private cache ({reason:#})");
            }
            let id = unique();
            let staging = parent.join(format!("new-{id}"));
            fs::create_dir(&staging)?;
            for dir in DIRS {
                fs::create_dir(staging.join(dir))?;
            }
            for &(name, bytes) in files {
                create(&staging.join(name), bytes)?;
            }
            if had_cache {
                copy_storage(&root, &staging)?;
            }
            drop(verify(&staging, files)?);
            let backup = parent.join(format!("saved-{id}"));
            if had_cache {
                fs::rename(&root, &backup).context("preserving previous trainer cache")?;
            }
            if let Err(e) = fs::rename(&staging, &root) {
                if had_cache {
                    fs::rename(&backup, &root).context("restoring previous trainer cache")?;
                }
                return Err(e).context("publishing verified trainer cache");
            }
            verify(&root, files)?
        }
    };
    Ok(Package { root, _pins: pins, _exclusive: exclusive })
}

pub(crate) fn report(status: u32) {
    if let Some(page) = session::child() {
        page.menu.store(status, Release);
    }
}

fn verified_package(home: &Path, online: bool) -> Result<Option<Package>> {
    let mut digest = blake3::Hasher::new();
    for &(name, bytes) in FILES {
        digest.update(name.as_bytes()).update(&[0]).update(&(bytes.len() as u64).to_le_bytes()).update(bytes);
    }
    ensure!(digest.finalize().to_hex().as_str() == DIGEST, "embedded trainer integrity check failed");
    if !ON_DEMAND {
        return install(home, FILES).map(Some);
    }
    ensure_outside_repo(home)?;
    let Some(data) = profiles::resolve(home, online)? else {
        // An offline inventory must not invalidate a partial cache, import
        // private preferences, or initiate a network request.
        return Ok(None);
    };
    let mut files = FILES.to_vec();
    for (profile, bytes) in profiles::PROFILES.iter().zip(&data) {
        files.push((profile.name, bytes.as_slice()));
    }
    install(home, &files).map(Some)
}

pub(crate) fn prepare(known_build: bool) -> Result<Package> {
    ensure!(known_build, "unknown title build; skip the trainer for this launch");
    let home = play::home()?;
    let pack = verified_package(&home, true)?.context("trainer version data unavailable")?;
    activate(&home, pack)
}

fn activate(home: &Path, pack: Package) -> Result<Package> {
    // The user has enabled the original menu for this launch. Retain local
    // preferences and bookmark slots without ever importing code or logs.
    match copy_storage(&home.join("vise-daily"), &pack.root) {
        Ok(true) => println!("trainer        previous local preferences and bookmarks imported"),
        Ok(false) => {}
        Err(_) => eprintln!("trainer        legacy preferences not imported; originals left intact"),
    }
    // Never interpret a line from an earlier launch as this session's receipt.
    let log = pack.root.join(LOG);
    if log.try_exists()? {
        let folder = pack.root.parent().context("trainer parent")?.join("logs");
        fs::create_dir_all(&folder)?;
        directory(&folder)?;
        fs::rename(log, folder.join(format!("{}.log", unique())))?;
    }
    victory_hle::modules::gameinput::bind_trainer_storage(&pack.root)
        .map_err(anyhow::Error::msg)?;
    Ok(pack)
}

/// A successful bootstrap means the framework started, not that the menu
/// registered. Read only this session's bounded startup log until it reports.
pub(crate) fn receipt(root: &Path) -> Option<u32> {
    let file = File::open(root.join(LOG)).ok()?;
    let mut text = Vec::new();
    file.take(256 * 1024).read_to_end(&mut text).ok()?;
    let text = String::from_utf8_lossy(&text);
    if text.contains("victory_trainer_menu: natives unavailable") {
        Some(session::REJECTED)
    } else if text.contains("victory_trainer_menu: DX12 split-canvas mode ready")
        && text.contains("victory_trainer_menu: split-canvas pre-render OK")
    {
        // Both script initialisation and its first tick, not just bootstrap.
        Some(session::LOADED)
    } else {
        None
    }
}

pub(crate) fn check(licenses: bool, prepare: bool) -> Result<()> {
    ensure!(BUNDLED, "no v13 trainer in this source build; use the packaged victory.exe");
    if licenses {
        for &(name, data) in FILES.iter().filter(|(name, _)| name.starts_with("licenses/")) {
            println!("{name}\n{}", String::from_utf8_lossy(data));
        }
        return Ok(());
    }
    let pack = verified_package(&play::home()?, prepare)?;
    for (name, exports) in [
        ("vise_core.dll", &["vise_core_bootstrap", "vise_core_shutdown"][..]),
        ("plugins/vise-luau.asi", &["vise_plugin_init"][..]),
    ] {
        let (_, bytes) = FILES.iter().find(|(path, _)| *path == name).context("missing runtime")?;
        let info = victory_pe::ImageInfo::parse(bytes)?;
        for symbol in exports {
            ensure!(info.exports.iter().any(|e| e.name.as_deref() == Some(symbol) && e.rva.is_some()),
                "missing trainer API: {symbol}");
        }
    }
    let scripts = FILES.iter().filter(|(name, _)| name.ends_with(".luau")).count();
    let counts: Vec<_> = TABS.iter().map(|tab| tab.len()).collect();
    if ON_DEMAND {
        println!("Public build: {} embedded files; 2 version profiles on demand", FILES.len());
    }
    let count = pack.as_ref().map_or(FILES.len(), |pack| pack._pins.len());
    println!("Trainer v13 | VISE 0.4.0 | {count} verified files | {scripts} Luau modules");
    println!("{} tabs | {} menu items {counts:?} | 12 bookmark slots", TABS.len(), counts.iter().sum::<usize>());
    if pack.is_none() {
        println!("Version data pending. Use victory.exe trainer-check --prepare or enable the trainer at launch.");
    } else {
        println!("Verified trainer cache ready for offline use.");
    }
    println!("Runtime and plugin exports verified; no game or plugin executed.");
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/embedded_trainer.rs"]
mod tests;
