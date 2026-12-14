//! Runtime helper utilities shared by the native Windows launcher GUI and
//! maintenance CLI commands (`get-dlss`, `get-fsr`, `get-d3d12`, `get-mfg`,
//! `clear-shaders`, `preload`, `run`).
//!
//! All interactive console launch prompts, legacy `victory-settings.txt`
//! parsers, and `VICTORY_MENU_*` restart helpers have been removed in favour
//! of `launcher.rs` and `victory-launcher.toml`.

use std::path::{Path, PathBuf};
use std::os::windows::process::CommandExt;

use anyhow::{Context, Result};

/// `scripts\get-nvidia-sdks.ps1`, run by Windows PowerShell.
pub(crate) const FETCH_DLSS: &str = include_str!("../../../scripts/get-nvidia-sdks.ps1");

/// `scripts\get-amd-fsr.ps1`, run by Windows PowerShell.
const FETCH_FSR: &str = include_str!("../../../scripts/get-amd-fsr.ps1");

/// `scripts\get-d3d12.ps1`, run by Windows PowerShell.
const FETCH_D3D12: &str = include_str!("../../../scripts/get-d3d12.ps1");

/// `scripts\get-mfg-unlocker.ps1`, run by Windows PowerShell.
pub(crate) const FETCH_MFG: &str = include_str!("../../../scripts/get-mfg-unlocker.ps1");

/// Default mouse-and-keyboard bindings shipped at the repository root.
const MNK_BINDINGS: &str = include_str!("../../../bindings.ini");

/// The two AMD files FSR 3 frame generation loads.
const FSR_FILES: [&str; 2] = [
    "amd_fidelityfx_loader_dx12.dll",
    "amd_fidelityfx_framegeneration_dx12.dll",
];

pub(crate) const MFG_DLL: &str = "MFGUnlocker.dll";
pub(crate) const NVIDIA: [&str; 8] = [
    "sl.interposer.dll", "sl.common.dll", "sl.dlss.dll", "sl.dlss_g.dll",
    "sl.reflex.dll", "sl.pcl.dll", "nvngx_dlss.dll", "nvngx_dlssg.dll",
];
const SHADER_FOLDERS: [&str; 2] = ["shaders", "pipelines"];
const LOG_PREFIX: &str = "victory-nvidia-";

/// User home folder for Victory (`VICTORY_HOME`, else `%LOCALAPPDATA%\victory`).
pub(crate) fn home() -> Result<PathBuf> {
    if let Some(dir) = victory_core::config::home_override() {
        return Ok(dir);
    }
    let base = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .context("cannot locate user data directory (set VICTORY_HOME or LOCALAPPDATA)")?;
    Ok(base.join("victory"))
}

pub(crate) fn nvidia_home() -> Result<PathBuf> {
    Ok(home()?.join("nvidia-sdk"))
}

pub(crate) fn amd_home() -> Result<PathBuf> {
    Ok(home()?.join("amd-sdk"))
}

pub(crate) fn mfg_home() -> Result<PathBuf> {
    Ok(home()?.join("mfg-unlocker"))
}

/// `D3D12` beside `victory.exe`: where Windows loads the D3D12 Agility SDK.
pub(crate) fn d3d12_dir() -> Result<PathBuf> {
    let program = std::env::current_exe().context("locating victory.exe")?;
    Ok(program
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
        .join("D3D12"))
}

fn has_streamline(dir: &Path) -> bool {
    dir.join("sl.interposer.dll").is_file() && dir.join("nvngx_dlss.dll").is_file()
}

fn complete_streamline(dir: &Path) -> bool {
    NVIDIA.iter().all(|name| dir.join(name).is_file())
}

/// A stale upscaling-only folder beside the program must not shadow a
/// complete installation acquired by the component manager.
fn best_streamline(candidates: Vec<PathBuf>) -> Option<PathBuf> {
    candidates.iter().find(|p| complete_streamline(p)).cloned()
        .or_else(|| candidates.into_iter().find(|p| has_streamline(p)))
}

fn has_fsr(dir: &Path) -> bool {
    FSR_FILES.iter().all(|f| dir.join(f).is_file())
}

/// Locates NVIDIA Streamline & DLSS DLLs (env override, beside `victory.exe`, or home).
pub(crate) fn streamline_dir(here: &Path, home_override: Option<&Path>) -> Option<PathBuf> {
    if let Some(env) = std::env::var_os("VICTORY_STREAMLINE_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        && has_streamline(&env)
    {
        return Some(env);
    }
    let mut candidates = vec![
        here.join("nvidia-sdk").join("Streamline").join("bin").join("x64"),
        here.join("streamline"),
        here.to_path_buf(),
    ];
    if let Some(h) = home_override {
        candidates.push(h.join("nvidia-sdk").join("Streamline").join("bin").join("x64"));
    }
    if let Ok(nh) = nvidia_home() {
        candidates.push(nh.join("Streamline").join("bin").join("x64"));
    }
    best_streamline(candidates)
}

/// Locates AMD FidelityFX FSR 3 DLLs (env override, beside `victory.exe`, or home).
pub(crate) fn fidelityfx_dir(here: &Path, home_override: Option<&Path>) -> Option<PathBuf> {
    if let Some(env) = std::env::var_os("VICTORY_FIDELITYFX_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        && has_fsr(&env)
    {
        return Some(env);
    }
    let mut candidates = vec![
        here.join("amd-sdk"),
        here.join("fidelityfx"),
        here.to_path_buf(),
    ];
    if let Some(h) = home_override {
        candidates.push(h.join("amd-sdk"));
    }
    if let Ok(ah) = amd_home() {
        candidates.push(ah);
    }
    candidates.into_iter().find(|d| has_fsr(d))
}

/// Ensures `bindings.ini` exists in `home_dir` and returns its path.
pub(crate) fn ensure_mnk_bindings(home_dir: &Path) -> Option<PathBuf> {
    let _ = std::fs::create_dir_all(home_dir);
    let file = home_dir.join("bindings.ini");
    if !file.is_file() {
        let _ = std::fs::write(&file, MNK_BINDINGS);
    }
    file.is_file().then_some(file)
}

/// Computes total byte size of shader + pipeline cache folders under `cache_dir`.
pub(crate) fn shader_cache_bytes(cache_dir: &Path) -> u64 {
    fn dir_bytes(dir: &Path) -> u64 {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        entries
            .flatten()
            .map(|e| match e.file_type() {
                Ok(t) if t.is_dir() => dir_bytes(&e.path()),
                Ok(t) if t.is_file() => e.metadata().map_or(0, |m| m.len()),
                _ => 0,
            })
            .sum()
    }
    SHADER_FOLDERS
        .iter()
        .map(|f| dir_bytes(&cache_dir.join(f)))
        .sum()
}

/// Deletes translated shaders and compiled host pipelines under `cache_dir`.
pub(crate) fn clear_shaders_in(cache_dir: &Path) -> std::io::Result<u64> {
    let freed = shader_cache_bytes(cache_dir);
    for folder in SHADER_FOLDERS {
        let dir = cache_dir.join(folder);
        if dir.is_dir() {
            std::fs::remove_dir_all(&dir)?;
        }
    }
    Ok(freed)
}

/// `victory clear-shaders`.
pub(crate) fn clear_shaders() -> Result<()> {
    let cfg = victory_core::Config::load()?;
    println!("Clearing the shader cache in {} ...", cfg.cache_dir.display());
    let freed = clear_shaders_in(&cfg.cache_dir).with_context(|| {
        format!(
            "clearing the shader cache in {} (is the game still running?)",
            cfg.cache_dir.display()
        )
    })?;
    println!(
        "Shader cache cleared: {:.0} MB freed. Shaders are built again as you play, or with `preload`.",
        freed as f64 / 1e6
    );
    Ok(())
}

/// What a preload does, printed before `victory preload` begins.
pub(crate) fn explain_preload() {
    println!();
    println!("Preloading shaders: translating shaders and warming pipelines into the host library.");
    println!("Progress is kept if interrupted: running preload again continues where it stopped.");
    println!();
}

/// Runs an embedded PowerShell fetcher script with `-To <dir>`.
fn run_fetcher(script_name: &str, body: &str, to: &Path) -> Result<()> {
    // GUI jobs do not start the downloader until the entire process tree is
    // covered by the cancellation job. CLI invocations do not use a gate.
    if std::env::var_os("VICTORY_FETCH_GATE").is_some() {
        use std::io::Read;
        let mut byte = [0];
        std::io::stdin().read_exact(&mut byte).context("waiting for the launcher")?;
        anyhow::ensure!(byte == [1], "fetch cancelled before launch");
    }
    if script_name != "victory-get-d3d12" {
        victory_core::ensure_outside_repo(to)?;
    }
    std::fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    let script = std::env::temp_dir().join(format!("{script_name}-{}.ps1", std::process::id()));
    use std::io::Write;
    std::fs::File::create_new(&script)?.write_all(body.as_bytes())?;
    let status = std::process::Command::new("powershell.exe")
        .creation_flags(0x0800_0000)
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&script)
        .arg("-To")
        .arg(to)
        .status();
    let _ = std::fs::remove_file(&script);
    let status = status.context("starting Windows PowerShell")?;
    anyhow::ensure!(status.success(), "{script_name} exited with {status}");
    Ok(())
}

/// `victory get-dlss`.
pub(crate) fn get_dlss() -> Result<()> {
    let to = nvidia_home()?;
    run_fetcher("victory-get-dlss", FETCH_DLSS, &to)?;
    anyhow::ensure!(
        complete_streamline(&to.join("Streamline").join("bin").join("x64")),
        "NVIDIA DLSS files did not arrive in {}",
        to.display()
    );
    Ok(())
}

/// `victory get-fsr`.
pub(crate) fn get_fsr() -> Result<()> {
    let to = amd_home()?;
    run_fetcher("victory-get-fsr", FETCH_FSR, &to)?;
    anyhow::ensure!(
        has_fsr(&to),
        "AMD FSR 3 files did not arrive in {}",
        to.display()
    );
    Ok(())
}

/// `victory get-d3d12`.
pub(crate) fn get_d3d12() -> Result<()> {
    let to = d3d12_dir()?;
    run_fetcher("victory-get-d3d12", FETCH_D3D12, &to)?;
    anyhow::ensure!(
        to.join("D3D12Core.dll").is_file(),
        "D3D12Core.dll did not arrive in {}",
        to.display()
    );
    Ok(())
}

/// `victory get-mfg`.
pub(crate) fn get_mfg() -> Result<()> {
    let to = mfg_home()?;
    run_fetcher("victory-get-mfg", FETCH_MFG, &to)?;
    checked_mfg(&to.join(MFG_DLL))?;
    Ok(())
}

/// Read pins from the same reviewed script used by the CLI. A version string
/// in a DLL is not proof of its identity.
pub(crate) fn pin<'a>(script: &'a str, key: &str) -> Option<&'a str> {
    script.lines().find_map(|line| {
        let (name, value) = line.trim().split_once('=')?;
        let name = name.trim_end();
        if name.strip_prefix("[string]").unwrap_or(name) != key { return None; }
        value.trim().strip_prefix('\'')?.split_once('\'').map(|v| v.0)
    })
}

fn sha256(bytes: &[u8]) -> Result<String> {
    use windows_sys::Win32::Security::Cryptography::CryptHashCertificate2;
    let mut out = [0u8; 32];
    let mut size = out.len() as u32;
    let len = u32::try_from(bytes.len())?;
    // SAFETY: CNG hashes exactly len bytes, writing at most size bytes to out.
    let ok = unsafe {
        CryptHashCertificate2(windows_sys::core::w!("SHA256"), 0, std::ptr::null(),
            bytes.as_ptr(), len, out.as_mut_ptr(), &mut size)
    };
    anyhow::ensure!(ok != 0 && size == 32, "SHA-256 unavailable");
    Ok(out.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Keep a read-only sharing handle through LoadLibrary. A missing or replaced
/// module must be repaired explicitly rather than loaded on the next play.
pub(crate) fn checked_mfg(path: &Path) -> Result<std::fs::File> {
    use std::io::Read;
    use std::os::windows::fs::OpenOptionsExt;
    victory_core::ensure_outside_repo(path)?;
    let expected = pin(FETCH_MFG, "$module").context("missing MFG pin")?;
    let mut file = std::fs::OpenOptions::new().read(true).share_mode(1).open(path)?;
    let size = file.metadata()?.len();
    anyhow::ensure!((1..=32 * 1024 * 1024).contains(&size), "unexpected MFG file size");
    let mut data = Vec::with_capacity(size as usize);
    file.read_to_end(&mut data)?;
    anyhow::ensure!(expected.eq_ignore_ascii_case(&sha256(&data)?), "MFG Unlocker SHA-256 mismatch");
    Ok(file)
}

/// Only the result for this specific component belongs in the launch receipt.
/// Preserve the raw CLI's explicit DLL override; profile launches strip it.
pub(crate) fn load_mfg_if_requested() {
    use crate::session;
    let custom = std::env::var_os("VICTORY_MFG_UNLOCKER_DLL")
        .filter(|v| !v.is_empty()).map(PathBuf::from);
    let on = |k: &str| std::env::var(k).is_ok_and(|v| v == "1");
    let pinned_target = custom.is_none();
    let file = if let Some(p) = custom {
        p
    } else if on("VICTORY_MFG_UNLOCKER") && on("VICTORY_FRAMEGEN") {
        let Ok(dir) = mfg_home() else {
            session::report(session::MISSING, 0);
            return;
        };
        dir.join(MFG_DLL)
    } else {
        session::report(session::SKIPPED, 0);
        return;
    };
    if !file.is_file() {
        session::report(session::MISSING, 0);
        eprintln!("MFG Unlocker: file missing; continuing without it.");
        return;
    }
    let _verified = if pinned_target {
        match checked_mfg(&file) {
            Ok(lock) => Some(lock),
            Err(e) => {
                session::report(session::REJECTED, 0);
                eprintln!("MFG Unlocker: {e}; continuing without it.");
                return;
            }
        }
    } else { None };
    match victory_hle::streamline::load_mfg(&file) {
        Ok(()) => session::report(session::LOADED, 0),
        Err(code) => {
            session::report(session::FAILED, code);
            eprintln!("MFG Unlocker did not load (Windows error {code}): continuing without it.");
        }
    }
}

/// Loads optional DLL mods from `<home>\mods`.
pub(crate) fn load_mods() {
    let Some(dir) = home().ok().map(|h| h.join("mods")) else {
        return;
    };
    let Ok(listed) = std::fs::read_dir(&dir) else {
        return;
    };
    let mut dlls: Vec<PathBuf> = listed
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e.eq_ignore_ascii_case("dll")))
        .collect();
    dlls.sort();
    for dll in dlls {
        let name = dll
            .file_stem()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if let Err(code) = victory_hle::streamline::load_mod(&format!("mod {name}"), &dll) {
            println!("Mod {name} did not load (Windows error {code}): continuing without it.");
        }
    }
}

/// Creates a fresh timestamped log path under `logs` and retains the 10 newest logs.
pub(crate) fn log_file(logs: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(logs).with_context(|| format!("creating {}", logs.display()))?;
    let mut old: Vec<PathBuf> = std::fs::read_dir(logs)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(LOG_PREFIX))
        })
        .collect();
    old.sort();
    for gone in old.iter().rev().skip(9) {
        let _ = std::fs::remove_file(gone);
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    Ok(logs.join(format!("{LOG_PREFIX}{}-{}.log", stamp(secs), std::process::id())))
}

fn stamp(seconds: u64) -> String {
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (
        doy - (153 * mp + 2) / 5 + 1,
        if mp < 10 { mp + 3 } else { mp - 9 },
    );
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// Applies `VICTORY_KEEP_RAM_GB=<n>` hard minimum working-set size when requested.
pub(crate) fn keep_ram() {
    let Some(gb) = std::env::var("VICTORY_KEEP_RAM_GB")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|gb| *gb > 0)
    else {
        return;
    };
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn SetProcessWorkingSetSizeEx(process: isize, min: usize, max: usize, flags: u32) -> i32;
    }
    const FLAGS: u32 = 0x1 | 0x8;
    let min = gb << 30;
    // SAFETY: our own process pseudo-handle and plain working-set sizes.
    unsafe {
        let _ = SetProcessWorkingSetSizeEx(GetCurrentProcess(), min, min.saturating_mul(2), FLAGS);
    }
}

/// Loads `VICTORY_PAD_BUTTONS` from `victory-launcher.toml` custom overrides for `victory pads`.
pub(crate) fn pad_settings() {
    let Ok(path) = victory_core::LauncherConfig::default_path() else {
        return;
    };
    let cfg = victory_core::LauncherConfig::load_or_default(&path);
    for item in cfg.custom_env {
        if item.enabled && item.key.trim() == "VICTORY_PAD_BUTTONS" && !item.value.is_empty() {
            // SAFETY: single-threaded CLI startup before monitoring pads.
            unsafe { std::env::set_var("VICTORY_PAD_BUTTONS", item.value) };
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/play.rs"]
mod tests;
