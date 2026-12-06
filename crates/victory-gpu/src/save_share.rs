//! Sharing game saves through the F1 menu (EXPORT SAVE, IMPORT SAVE).
//!
//! A save is the title's data folder's `saves` (the game's save containers)
//! and `storage` (its persistent local storage), under `<data>\<title id>`.
//! Export writes them into one zip file in `Saves` beside the game's
//! executable, to send as it is; another player puts that zip into their own
//! `Saves` and picks it in the menu's list. An import is staged
//! (`import-pending` in the data folder) and put in place at the next start,
//! before the title runs: the running game holds its saves and would write
//! over an import with its next autosave. The save it replaces is zipped into
//! `Saves` first ("backup before import ..."), so nothing is lost.
//!
//! A zip zipped again by hand (Windows' "Compress to ZIP file", with the
//! export's folder around it) imports too, and so does a save folder put in
//! `Saves` as it is (as the first test build exported them).

use std::io;
use std::path::{Path, PathBuf};

/// The folders of `<data>\<title id>` that make a save.
pub const PARTS: [&str; 2] = ["saves", "storage"];
/// An import must have this part.
const NEEDED: &str = "saves";
/// Where an import waits for the next start, in `<data>\<title id>`.
const PENDING: &str = "import-pending";
/// Backups go here when the game folder cannot be written.
const BACKUPS: &str = "save-backups";
/// The game keeps its own settings (picture, controls, sound) in a save container of this name
/// (`SettingsProfileSettings~<id>`): never exported nor imported, and the player's own is kept
/// when an import replaces the save (an import overwrote the player's settings, 2026-11-28).
const SETTINGS: &str = "SettingsProfileSettings";

fn is_settings(name: &str) -> bool {
    name.starts_with(SETTINGS)
}

/// Inside `saves`: the folder of the one player (`{:016X}` of the HLE's XUID), then the
/// title's (`<scid>`), then the save containers (`<name>~<16 hex digits>`). Zips shared by
/// hand often start at one of these instead of at `saves` (one did, 2026-11-28).
const USER: &str = "0009000000000001";
const SCID: &str = "00000000-0000-0000-0000-00007952987a";

fn is_container(name: &str) -> bool {
    name.split_once('~').is_some_and(|(kind, id)| {
        !kind.is_empty() && id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

/// Where a zip that starts inside `saves` puts the entry `parts`, if it does.
fn inside_saves(parts: &[&str]) -> Option<PathBuf> {
    let found = |is: &dyn Fn(&str) -> bool| parts.iter().take(3).position(|p| is(p));
    let mut to = PathBuf::from(NEEDED);
    let at = if let Some(at) = found(&|p| p.eq_ignore_ascii_case(USER)) {
        at
    } else if let Some(at) = found(&|p| p.eq_ignore_ascii_case(SCID)) {
        to.push(USER);
        at
    } else {
        let at = found(&is_container)?;
        to.push(USER);
        to.push(SCID);
        at
    };
    Some(to.join(parts[at..].iter().collect::<PathBuf>()))
}

fn env(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// `<data>\<title id>`: where the running title's saves are (`VICTORY_SAVE_DATA`, set by [`start`]).
pub fn data() -> Option<PathBuf> {
    env("VICTORY_SAVE_DATA")
}

/// `Saves` beside the game's executable (`VICTORY_SAVE_SHARE`, set by [`start`]).
pub fn share() -> Option<PathBuf> {
    env("VICTORY_SAVE_SHARE")
}

fn now() -> windows_sys::Win32::Foundation::SYSTEMTIME {
    let mut t: windows_sys::Win32::Foundation::SYSTEMTIME = unsafe { std::mem::zeroed() };
    // SAFETY: fills a plain structure of ours.
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t) };
    t
}

/// The local time as a file name can hold it: `2026-11-27 23-45-10`.
pub fn stamp() -> String {
    let t = now();
    format!("{:04}-{:02}-{:02} {:02}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

fn bad(text: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, text.into())
}

/// Zip files: written with deflate (stored where that is no smaller), read
/// stored or deflated. No zip64, no encryption: a save is a few megabytes.
mod zip {
    use super::bad;
    use std::io;

    /// The most a zip may unpack to (all its files together).
    pub const MOST: u64 = 1 << 30;
    const LOCAL: u32 = 0x0403_4b50;
    const CENTRAL: u32 = 0x0201_4b50;
    const END: u32 = 0x0605_4b50;

    /// `(name, bytes)`; a name ending in `/` is a folder.
    pub type Entry = (String, Vec<u8>);

    fn deflate(data: &[u8]) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; zlib_rs::compress_bound(data.len())];
        let config = zlib_rs::DeflateConfig { window_bits: -15, ..zlib_rs::DeflateConfig::new(6) };
        let (packed, rc) = zlib_rs::compress_slice(&mut buf, data, config);
        (rc == zlib_rs::ReturnCode::Ok && packed.len() < data.len()).then(|| packed.to_vec())
    }

    fn inflate(packed: &[u8], size: usize) -> Option<Vec<u8>> {
        if size == 0 {
            return Some(Vec::new());
        }
        let mut out = vec![0u8; size];
        let (got, rc) = zlib_rs::decompress_slice(&mut out, packed, zlib_rs::InflateConfig { window_bits: -15 });
        let n = got.len();
        (rc == zlib_rs::ReturnCode::Ok && n == size).then_some(out)
    }

    /// The zip of `entries`, dated `(time, date)` (MS-DOS form).
    pub fn write(entries: &[Entry], (time, date): (u16, u16)) -> io::Result<Vec<u8>> {
        if entries.len() >= 0xffff {
            return Err(bad("too many files for a zip"));
        }
        let (mut out, mut central) = (Vec::new(), Vec::new());
        for (name, data) in entries {
            let packed = if name.ends_with('/') { None } else { deflate(data) };
            let (method, body): (u16, &[u8]) = match &packed {
                Some(p) => (8, p),
                None => (0, data),
            };
            let offset = u32::try_from(out.len()).map_err(|_| bad("zip over 4 GB"))?;
            let crc = zlib_rs::crc32::crc32(0, data);
            let head = |sig: u32| {
                let mut h = Vec::with_capacity(46 + name.len());
                h.extend_from_slice(&sig.to_le_bytes());
                if sig == CENTRAL {
                    h.extend_from_slice(&20u16.to_le_bytes()); // made by: MS-DOS, 2.0
                }
                for v in [20u16, 0x0800, method, time, date] {
                    h.extend_from_slice(&v.to_le_bytes()); // 0x0800: the name is UTF-8
                }
                for v in [crc, body.len() as u32, data.len() as u32] {
                    h.extend_from_slice(&v.to_le_bytes());
                }
                h.extend_from_slice(&(name.len() as u16).to_le_bytes());
                h.extend_from_slice(&0u16.to_le_bytes()); // extra
                if sig == CENTRAL {
                    let attributes: u32 = if name.ends_with('/') { 0x10 } else { 0x20 };
                    for v in [0u16, 0, 0] {
                        h.extend_from_slice(&v.to_le_bytes()); // comment, disk, internal
                    }
                    h.extend_from_slice(&attributes.to_le_bytes());
                    h.extend_from_slice(&offset.to_le_bytes());
                }
                h.extend_from_slice(name.as_bytes());
                h
            };
            out.extend_from_slice(&head(LOCAL));
            out.extend_from_slice(body);
            central.extend_from_slice(&head(CENTRAL));
        }
        let at = u32::try_from(out.len()).map_err(|_| bad("zip over 4 GB"))?;
        out.extend_from_slice(&central);
        out.extend_from_slice(&END.to_le_bytes());
        for v in [0u16, 0, entries.len() as u16, entries.len() as u16] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&at.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        Ok(out)
    }

    fn u16_at(b: &[u8], at: usize) -> io::Result<u16> {
        b.get(at..at + 2).map(|s| u16::from_le_bytes([s[0], s[1]])).ok_or_else(|| bad("the zip is cut short"))
    }

    fn u32_at(b: &[u8], at: usize) -> io::Result<u32> {
        b.get(at..at + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]])).ok_or_else(|| bad("the zip is cut short"))
    }

    /// The entries of the zip `b`, unpacked and checked.
    pub fn read(b: &[u8]) -> io::Result<Vec<Entry>> {
        let lowest = b.len().saturating_sub(22 + 0xffff);
        let end = (lowest..=b.len().saturating_sub(22))
            .rev()
            .find(|&i| u32_at(b, i).is_ok_and(|s| s == END))
            .ok_or_else(|| bad("not a zip file"))?;
        let count = u16_at(b, end + 10)? as usize;
        let mut at = u32_at(b, end + 16)? as usize;
        let (mut out, mut total) = (Vec::with_capacity(count), 0u64);
        for _ in 0..count {
            if u32_at(b, at)? != CENTRAL {
                return Err(bad("the zip's list of files is damaged"));
            }
            let (flags, method) = (u16_at(b, at + 8)?, u16_at(b, at + 10)?);
            let crc = u32_at(b, at + 16)?;
            let (packed, size) = (u32_at(b, at + 20)? as usize, u32_at(b, at + 24)? as usize);
            let (name_len, extra, comment) = (u16_at(b, at + 28)? as usize, u16_at(b, at + 30)? as usize, u16_at(b, at + 32)? as usize);
            let local = u32_at(b, at + 42)? as usize;
            let name = b.get(at + 46..at + 46 + name_len).ok_or_else(|| bad("the zip is cut short"))?;
            let name = String::from_utf8_lossy(name).replace('\\', "/");
            at += 46 + name_len + extra + comment;
            if flags & 1 != 0 {
                return Err(bad("the zip has a password"));
            }
            if packed == 0xffff_ffff || size == 0xffff_ffff {
                return Err(bad("zip64 files are not read"));
            }
            total += size as u64;
            if total > MOST {
                return Err(bad("the zip unpacks to more than a save can be"));
            }
            if u32_at(b, local)? != LOCAL {
                return Err(bad("the zip is damaged"));
            }
            let start = local + 30 + u16_at(b, local + 26)? as usize + u16_at(b, local + 28)? as usize;
            let body = b.get(start..start + packed).ok_or_else(|| bad("the zip is cut short"))?;
            let data = match method {
                0 if packed == size => body.to_vec(),
                8 => inflate(body, size).ok_or_else(|| bad(format!("{name}: damaged in the zip")))?,
                _ => return Err(bad(format!("{name}: packed in a way that is not read (method {method})"))),
            };
            if zlib_rs::crc32::crc32(0, &data) != crc {
                return Err(bad(format!("{name}: damaged in the zip")));
            }
            out.push((name, data));
        }
        Ok(out)
    }
}

/// `(time, date)` now, as a zip holds them.
fn dos_now() -> (u16, u16) {
    let t = now();
    let time = (t.wHour << 11) | (t.wMinute << 5) | (t.wSecond / 2);
    let date = (t.wYear.saturating_sub(1980) << 9) | (t.wMonth << 5) | t.wDay;
    (time, date)
}

/// Every folder and file in `dir`, named `prefix/...` with `/` between parts.
fn gather(dir: &Path, prefix: &str, out: &mut Vec<zip::Entry>) -> io::Result<()> {
    out.push((format!("{prefix}/"), Vec::new()));
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<io::Result<_>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = format!("{prefix}/{}", entry.file_name().to_string_lossy());
        if entry.file_type()?.is_dir() && is_settings(&entry.file_name().to_string_lossy()) {
            continue;
        }
        if entry.file_type()?.is_dir() {
            gather(&entry.path(), &name, out)?;
        } else {
            out.push((name, std::fs::read(entry.path())?));
        }
    }
    Ok(())
}

/// Where an entry of a zip goes in `<data>\<title id>`: `saves/...` or
/// `storage/...`, with at most one folder around them. `None`: not part of
/// a save (a readme, say). A name that could reach out of the folder is refused.
fn place(name: &str) -> io::Result<Option<PathBuf>> {
    let parts: Vec<&str> = name.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    for p in &parts {
        if *p == ".." || p.chars().any(|c| c.is_control() || r#"<>:"|?*"#.contains(c)) || p.ends_with([' ', '.']) {
            return Err(bad(format!("{name}: not a name a save has")));
        }
    }
    // (The game's settings, in zips made before they were left out: the player keeps theirs.)
    if parts.iter().any(|p| is_settings(p)) {
        return Ok(None);
    }
    // The part as [`PARTS`] names it: a zip's `Saves` was found here, but [`unzip`] looks
    // for the import's `saves` by its exact name and refused it ("no save in that zip").
    let part = parts.iter().take(2).enumerate().find_map(|(at, p)| PARTS.iter().find(|k| p.eq_ignore_ascii_case(k)).map(|k| (at, *k)));
    match part {
        Some((at, part)) => Ok(Some(std::iter::once(part).chain(parts[at + 1..].iter().copied()).collect::<PathBuf>())),
        None => Ok(inside_saves(&parts)),
    }
}

/// Writes the save in `data` into a new zip `<name>.zip` in `share`. The zip.
pub fn export(data: &Path, share: &Path, name: &str) -> io::Result<PathBuf> {
    if !data.join(NEEDED).is_dir() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no save yet"));
    }
    let to = share.join(format!("{name}.zip"));
    if to.exists() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{} exists", to.display())));
    }
    let mut entries = Vec::new();
    for part in PARTS {
        let from = data.join(part);
        if from.is_dir() {
            gather(&from, part, &mut entries)?;
        }
    }
    let bytes = zip::write(&entries, dos_now())?;
    std::fs::create_dir_all(share)?;
    // Written whole under another name first: a zip is never seen half written.
    let part = share.join(format!("{name}.zip.part"));
    std::fs::write(&part, bytes)?;
    std::fs::rename(&part, &to).inspect_err(|_| drop(std::fs::remove_file(&part)))?;
    Ok(to)
}

/// What `share` holds to import, newest first: its zip files, and save
/// folders (with a `saves` folder) put there as they are.
pub fn exports(share: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(share) else { return Vec::new() };
    let mut found: Vec<(std::time::SystemTime, String)> = entries
        .flatten()
        .filter(|e| {
            let path = e.path();
            if path.is_dir() {
                path.join(NEEDED).is_dir()
            } else {
                path.extension().is_some_and(|x| x.eq_ignore_ascii_case("zip"))
            }
        })
        .filter_map(|e| {
            let when = e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
            Some((when, e.file_name().into_string().ok()?))
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    found.into_iter().map(|(_, name)| name).collect()
}

/// Copies the folder `from` into `to` (made), with everything in it (`settings`: also the
/// game's settings containers).
fn copy_dir(from: &Path, to: &Path, settings: bool) -> io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            if !settings && is_settings(&entry.file_name().to_string_lossy()) {
                continue;
            }
            copy_dir(&entry.path(), &target, settings)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Unpacks the save in the zip `bytes` into `to`. Nothing is written unless the whole zip reads.
fn unzip(bytes: &[u8], to: &Path) -> io::Result<()> {
    let mut placed = Vec::new();
    for (name, data) in zip::read(bytes)? {
        if let Some(at) = place(&name)? {
            let folder = name.ends_with('/');
            if !folder && at.components().count() == 1 {
                return Err(bad(format!("{name}: expected a save directory")));
            }
            placed.push((folder, at, data));
        }
    }
    if !placed.iter().any(|(_, at, _)| at.starts_with(NEEDED)) {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no save in that zip (no saves folder)"));
    }
    for (folder, at, data) in placed {
        let path = to.join(at);
        if folder {
            std::fs::create_dir_all(&path)?;
        } else {
            if let Some(up) = path.parent() {
                std::fs::create_dir_all(up)?;
            }
            std::fs::write(&path, data)?;
        }
    }
    Ok(())
}

/// Stages the save `name` of `share` (a zip, or a save folder) to be put in
/// place at the next start ([`start`]).
pub fn stage(data: &Path, share: &Path, name: &str) -> io::Result<()> {
    let from = share.join(name);
    let is_zip = from.is_file();
    if !is_zip && !from.join(NEEDED).is_dir() {
        return Err(io::Error::new(io::ErrorKind::NotFound, format!("{} has no save", from.display())));
    }

    // Prepare the replacement alongside the pending import so promotion can use a rename.
    std::fs::create_dir_all(data)?;
    let scratch = tempfile::Builder::new().prefix("import-staging-").tempdir_in(data)?;
    let replacement = scratch.path().join("replacement");
    if is_zip {
        unzip(&std::fs::read(&from)?, &replacement)?;
    } else {
        for part in PARTS {
            let source = from.join(part);
            if part == NEEDED || source.is_dir() {
                copy_dir(&source, &replacement.join(part), false)?;
            }
        }
    }

    let pending = data.join(PENDING);
    let previous = scratch.path().join("previous");
    let had_previous = match std::fs::rename(&pending, &previous) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    if let Err(error) = std::fs::rename(&replacement, &pending) {
        if had_previous && let Err(restore_error) = std::fs::rename(&previous, &pending) {
            let preserved = scratch.keep().join("previous");
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "could not stage replacement ({error}). Could not restore the previous import ({restore_error}). It is kept at {}",
                    preserved.display(),
                ),
            ));
        }
        return Err(error);
    }
    Ok(())
}

/// Copies the game's settings containers in `old` (the save being replaced) to the same places
/// in `new` (the import, which has none), so the player's settings outlast the import.
fn keep_settings(old: &Path, new: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(old)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let target = new.join(entry.file_name());
        if is_settings(&entry.file_name().to_string_lossy()) {
            if !target.exists() {
                copy_dir(&entry.path(), &target, true)?;
            }
        } else {
            keep_settings(&entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Whether an import waits for the next start.
pub fn staged(data: &Path) -> bool {
    data.join(PENDING).join(NEEDED).is_dir()
}

/// Puts a staged import in place: the save there now is zipped first (into
/// `share`, else `<data>\save-backups`), then each part of the import takes
/// the place of the one it replaces (a part the import lacks is kept). The
/// backup, or `None` when nothing was staged.
pub fn apply(data: &Path, share: &Path, stamp: &str) -> io::Result<Option<PathBuf>> {
    let pending = data.join(PENDING);
    if !staged(data) {
        return Ok(None);
    }

    let parts: Vec<_> = PARTS
        .into_iter()
        .filter(|&part| part == NEEDED || pending.join(part).is_dir())
        .collect();
    let work = tempfile::Builder::new().prefix("import-apply-").tempdir_in(data)?;
    let prepared = work.path().join("prepared");
    let previous = work.path().join("previous");
    std::fs::create_dir(&previous)?;
    let mut originals = Vec::with_capacity(parts.len());
    for &part in &parts {
        let old = data.join(part);
        let next = prepared.join(part);
        copy_dir(&pending.join(part), &next, false)?;
        match std::fs::metadata(&old) {
            Ok(metadata) if metadata.is_dir() => {
                keep_settings(&old, &next)?;
                originals.push(part);
            }
            Ok(_) => return Err(bad(format!("{}: expected a save directory", old.display()))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }

    let name = format!("backup before import {stamp}");
    let backup = if data.join(NEEDED).is_dir() {
        match export(data, share, &name) {
            Ok(to) => Some(to),
            // (A game folder that cannot be written, such as one under Program Files.)
            Err(_) => Some(export(data, &data.join(BACKUPS), &name)?),
        }
    } else {
        None
    };

    // Retain the original directories and the queued import until every
    // replacement is in place. Reverse only the renames that succeeded.
    let mut moves = Vec::with_capacity(2 * parts.len() + 1);
    let mut move_path = |from: PathBuf, to: PathBuf| -> io::Result<()> {
        std::fs::rename(&from, &to)?;
        moves.push((from, to));
        Ok(())
    };
    let applied = (|| {
        for part in originals {
            move_path(data.join(part), previous.join(part))?;
        }
        for part in parts {
            move_path(prepared.join(part), data.join(part))?;
        }
        move_path(pending, work.path().join("queued"))
    })();
    if let Err(error) = applied {
        let mut restore_error = None;
        for (from, to) in moves.into_iter().rev() {
            if let Err(error) = std::fs::rename(to, from) {
                let _ = restore_error.get_or_insert(error);
            }
        }
        if let Some(restore_error) = restore_error {
            let recovery = work.keep();
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "could not apply the import ({error}). Could not restore a directory ({restore_error}). Recovery files are at {}",
                    recovery.display(),
                ),
            ));
        }
        return Err(error);
    }
    Ok(Some(backup.unwrap_or_else(|| data.join(PARTS[0]))))
}

/// At start, before the title runs: the folders the menu uses (`data`,
/// `<data>\<title id>`; `Saves` in `game`, the executable's folder), and a
/// staged import put in place. A line for the console, if one was.
pub fn start(data: &Path, game: &Path) -> Option<String> {
    let share = game.join("Saves");
    // SAFETY: set once at start, before the title's and our threads read them.
    unsafe {
        std::env::set_var("VICTORY_SAVE_DATA", data);
        std::env::set_var("VICTORY_SAVE_SHARE", &share);
    }
    match apply(data, &share, &stamp()) {
        Ok(None) => None,
        Ok(Some(backup)) => {
            tracing::info!(backup = %backup.display(), "save import: put in place; the save it replaced was zipped first");
            Some(format!("save imported (the save it replaced was zipped to {})", backup.display()))
        }
        Err(e) => {
            tracing::warn!(error = %e, "save import could not be applied");
            Some(format!("the save import failed ({e})"))
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/save_share.rs"]
mod tests;
