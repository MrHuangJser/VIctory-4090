use std::path::Path;

use anyhow::{Context, Result};

use crate::{Console, Unimplemented};

#[path = "native_1440p.rs"]
mod native_1440p;

#[path = "heap_budget.rs"]
mod heap_budget;

/// The image folder `images` with `suffix` added to its name, made if it is
/// missing: an image patched further goes beside the others.
fn image_folder_with(images: &Path, suffix: &str) -> Result<std::path::PathBuf> {
    let name = images.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let dir = images.with_file_name(format!("{name}-{suffix}"));
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

#[cfg(any(windows, test))]
const SKIP_CPU_CHECK_ENV: &str = "VICTORY_SKIP_CPU_CHECK";

#[cfg(any(windows, test))]
fn skip_cpu_check(value: Option<&str>) -> bool {
    value == Some("1")
}

#[cfg(any(windows, test))]
fn check_cpu_features_with(has_avx2: bool, skip_env: Option<&str>) -> Result<()> {
    if has_avx2 || skip_cpu_check(skip_env) {
        return Ok(());
    }
    anyhow::bail!(
        "this CPU does not support AVX2, which Xbox Series titles require; \
         set {SKIP_CPU_CHECK_ENV}=1 to bypass this check (for example under CPU emulation such as Intel SDE)"
    );
}

/// Pre-flight check of a known build's startup archive (`KnownBuild::startup_archive`):
/// there, readable, and an RPF9 archive ("9FPR"), else an error that names the file.
/// Ported from Marvisak/VIctory a3acc87 (Peter Bonanni).
#[cfg(windows)]
fn check_startup_archive(path: &Path) -> Result<()> {
    use std::io::Read;
    let mut magic = [0; 4];
    std::fs::File::open(path).and_then(|mut file| file.read_exact(&mut magic)).with_context(|| {
        format!(
            "cannot read the startup archive {}: the title stops at its start without it. \
             Check that this file from your package is there and readable",
            path.display()
        )
    })?;
    anyhow::ensure!(
        magic == *b"9FPR",
        "{} is not an RPF9 archive (it starts with {magic:02X?}): the title stops at its start with it. \
         Restore it from your package",
        path.display()
    );
    Ok(())
}

/// `VICTORY_ARCHIVE_CHECK=0`: [`check_archives`] is not done.
#[cfg(windows)]
const ARCHIVE_CHECK_ENV: &str = "VICTORY_ARCHIVE_CHECK";

/// The package's archives that do not start as RPF9 ones ("9FPR"): every `.rpf` beside the
/// executable and under its `pack` folder. All 22 of Series 1.0.2.1's are RPF9 (counted by
/// superboynick in Marvisak/VIctory#12), so one that is not is damaged. In
/// Marvisak/VIctory#3492 a resumed download had left a file of the right size with its first
/// 16 MiB zeroed (`pack\story000_restofworld\story000_restofworld.rpf`), and the title
/// trapped at +0x29defb1 one to four minutes into the start, which names nothing. Blocks
/// zeroed further in are not seen here.
#[cfg(windows)]
fn damaged_archives(title_dir: &Path) -> Vec<std::path::PathBuf> {
    use std::io::Read;
    let is_rpf = |p: &Path| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("rpf"));
    let beside = std::fs::read_dir(title_dir).into_iter().flatten().flatten().map(|e| e.path());
    let pack = walkdir::WalkDir::new(title_dir.join("pack")).into_iter().flatten().map(|e| e.into_path());
    let mut damaged: Vec<std::path::PathBuf> = beside
        .chain(pack)
        .filter(|p| is_rpf(p) && p.is_file())
        .filter(|p| {
            let mut magic = [0; 4];
            !std::fs::File::open(p).and_then(|mut f| f.read_exact(&mut magic)).is_ok_and(|()| magic == *b"9FPR")
        })
        .collect();
    damaged.sort();
    damaged
}

/// The archives of `names` not beside the executable, each with the files there whose name
/// begins as its own and ends in `.rpf`: a second copy of a download is saved as
/// `appdata0 (1).rpf`, which the title never opens (#1190: its stop was the one a missing
/// `appdata0.rpf` gives, until the files were renamed).
#[cfg(windows)]
fn missing_archives(title_dir: &Path, names: &[&str]) -> Vec<(String, Vec<String>)> {
    let present: Vec<String> = std::fs::read_dir(title_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_file())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names
        .iter()
        .filter(|name| !title_dir.join(name).is_file())
        .map(|name| {
            let stem = name.strip_suffix(".rpf").unwrap_or(name).to_ascii_lowercase();
            let mut alike: Vec<String> = present
                .iter()
                .filter(|p| {
                    let p = p.to_ascii_lowercase();
                    p.starts_with(&stem) && p.ends_with(".rpf")
                })
                .cloned()
                .collect();
            alike.sort();
            ((*name).to_owned(), alike)
        })
        .collect()
}

/// Before a known build runs: its archives are beside the executable by their names
/// ([`missing_archives`]) and start as RPF9 ones ([`damaged_archives`]), else an error that
/// names them, unless `VICTORY_ARCHIVE_CHECK=0`.
#[cfg(windows)]
fn check_archives(title_dir: &Path, names: &[&str]) -> Result<()> {
    if std::env::var(ARCHIVE_CHECK_ENV).is_ok_and(|v| v.trim() == "0") {
        return Ok(());
    }
    let missing: Vec<String> = missing_archives(title_dir, names)
        .into_iter()
        .map(|(name, alike)| match alike.as_slice() {
            [] => name,
            _ => format!("{name} (there is {}: rename it if it is that archive)", alike.join(", ")),
        })
        .collect();
    anyhow::ensure!(
        missing.is_empty(),
        "{} of the game's archives are not beside {}: {}. The title stops without them. Put the \
         package's archives in the folder of game_scarlett_master.exe (`--set {ARCHIVE_CHECK_ENV}=0` \
         starts anyway)",
        missing.len(),
        title_dir.display(),
        missing.join("; ")
    );
    let damaged = damaged_archives(title_dir);
    let names: Vec<String> =
        damaged.iter().map(|p| p.strip_prefix(title_dir).unwrap_or(p).display().to_string()).collect();
    anyhow::ensure!(
        names.is_empty(),
        "{} of the game's archives do not start as RPF9 archives, so they are damaged (often blocks \
         zeroed by an interrupted or resumed download): {}. The title stops on them later, at an \
         address that names nothing. Restore them from your package (`--set {ARCHIVE_CHECK_ENV}=0` \
         starts anyway)",
        names.len(),
        names.join(", ")
    );
    Ok(())
}

/// Pre-flight check before executing title code: Xbox Series binaries are
/// compiled for Zen 2 and require AVX2.
#[cfg(windows)]
fn check_cpu_features() -> Result<()> {
    #[cfg(target_arch = "x86_64")]
    let has_avx2 = std::arch::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let has_avx2 = true;
    let skip = std::env::var(SKIP_CPU_CHECK_ENV).ok();
    check_cpu_features_with(has_avx2, skip.as_deref())
}

#[cfg(any(windows, test))]
const SKIP_FILE_CHECK_ENV: &str = "VICTORY_SKIP_FILE_CHECK";

/// A known build's required files (`victory_game::RequiredFile`) in the
/// package folder `dir`. One that is not there stops the run before the
/// title does, naming it, unless `skip` is `1` or nothing is executed. The
/// title would stop later, with nothing saying why. One of another size is
/// only told: there may be packagings that run with it.
#[cfg(any(windows, test))]
fn check_package_files(
    build: &'static victory_game::KnownBuild,
    dir: &Path,
    execute: bool,
    skip: Option<&str>,
) -> Result<()> {
    let check = victory_game::check_package(build, dir);
    let shown = |path: &str| {
        path.split('/')
            .fold(dir.to_path_buf(), |p, part| p.join(part))
            .display()
            .to_string()
    };
    for (file, size) in &check.other_size {
        println!(
            "package files  {} is {size} bytes, not {} as in a copy that runs: if the title stops while loading, check this file",
            shown(file.path),
            file.size
        );
    }
    if check.missing.is_empty() {
        return Ok(());
    }
    let list: Vec<String> = check
        .missing
        .iter()
        .map(|f| format!("{} is not there: without it {}", shown(f.path), f.without))
        .collect();
    let message = format!(
        "the game's files are incomplete, or from another packaging than this executable: {}. \
         Verify the game's files, or copy them again",
        list.join("; ")
    );
    println!("missing files  {message}");
    if execute && skip != Some("1") {
        anyhow::bail!("{message} ({SKIP_FILE_CHECK_ENV}=1 runs it anyway)");
    }
    Ok(())
}

/// The executable a run was pointed at: the file itself, or, given a folder, the one
/// executable in it (of several, the one whose name begins with `game`).
/// What to tell when the executable is not the retail build that the 1440p
/// and DLSS patches know: often it is that build, changed in place by
/// another tool (an FPS unlock changed 6 bytes and kept the stock file as
/// `.exe.bak`: issue #6 of the public repository). A file beside it whose
/// name begins as the executable's, of the same size, that hashes to the
/// retail build is named.
fn changed_copy(exe: &Path) -> String {
    let len = std::fs::metadata(exe).map_or(0, |m| m.len());
    let stem = exe.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_ascii_lowercase();
    let stock = exe
        .parent()
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|p| {
            p.as_path() != exe
                && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.to_ascii_lowercase().starts_with(&stem))
                && std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() == len)
        })
        .find(|p| std::fs::read(p).is_ok_and(|bytes| blake3::hash(&bytes).to_hex().as_str() == native_1440p::RETAIL_BUILD));
    match stock {
        Some(stock) => format!(
            "{} is not the unchanged retail executable: it was changed in place (for example by an FPS patch). The unchanged one is {}: copy it back over the changed one. {WITHOUT_THE_1440P_PATCH} (For more than 30 fps, F1's FRAME RATE CAP needs no patch.)",
            exe.display(),
            stock.display()
        ),
        None => format!(
            "{} is not the unchanged retail executable of version 1.0.2.1 (another build, or changed in place, for example by an FPS patch): restore it. {WITHOUT_THE_1440P_PATCH}",
            exe.display()
        ),
    }
}

/// What starts with an executable the 1440p patch does not know ([`changed_copy`]): that patch
/// is what the Series X 2560x1440 picture (`1440`, `1080to1440`) needs, with DLSS on or off,
/// so "DLSS off", as this said before, did not help (#1300).
const WITHOUT_THE_1440P_PATCH: &str = "The 2560x1440 picture needs that file, with DLSS on or off. Without it, \
     set output resolution to 3840x2160 or console to SERIES S in the launcher GUI: \
     those start with this file, though DLSS may then leave the game's own upscaling in place.";

fn title_executable(given: &Path) -> Result<std::path::PathBuf> {
    if !given.is_dir() {
        anyhow::ensure!(given.exists(), "{} does not exist: give the title's executable, or the folder it is in", given.display());
        return Ok(given.to_path_buf());
    }
    let mut exes: Vec<std::path::PathBuf> = std::fs::read_dir(given)
        .with_context(|| format!("listing {}", given.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x.eq_ignore_ascii_case("exe")))
        .collect();
    exes.sort();
    let game = |p: &std::path::PathBuf| {
        p.file_name().is_some_and(|n| n.to_string_lossy().to_ascii_lowercase().starts_with("game"))
    };
    if exes.len() > 1 && exes.iter().filter(|p| game(p)).count() == 1 {
        exes.retain(game);
    }
    match exes.as_slice() {
        [one] => Ok(one.clone()),
        [] => anyhow::bail!(
            "{} is a folder with no executable in it: give the title's executable, or the folder it is in",
            given.display()
        ),
        _ => anyhow::bail!("{} is a folder with {} executables in it: give the title's own", given.display(), exes.len()),
    }
}

/// The scene scale to patch the title's FidelityFX path in at
/// (`native_1440p::prepare_upscaler`), if at all, and what to say of a
/// change to what was asked.
///
/// `wanted`: something needs that path (DLSS, either frame generation, or
/// `VICTORY_FSR_PATH=1`). With DLSS taking the upscalings
/// (`dlss_available`) any scale goes. Without it the title's own FidelityFX
/// upscales, and its shipping FSR4 carries the Series S tables only (1280x720
/// or 1920x1080 in, 1920x1080 out): at another size its context is not made
/// and the title, which does not look, divides by zero at its first upscaling
/// (0xc0000094). So without DLSS the path is left out on Series X (a 1440p or
/// 4K output), and on Series S (a 1920x1080 output) the scene is at 1280x720
/// unless it is the output's own size.
#[cfg(windows)]
fn upscaler_mode(
    wanted: bool,
    dlss_available: bool,
    series_s: bool,
    asked: victory_hle::streamline::Mode,
) -> (Option<victory_hle::streamline::Mode>, Option<&'static str>) {
    use victory_hle::streamline::Mode;
    match (wanted, dlss_available, series_s) {
        (false, _, _) => (None, None),
        (true, true, _) => (Some(asked), None),
        (true, false, false) => (
            None,
            Some(
                "the title's FidelityFX path is left out: without DLSS the title's own FidelityFX upscales, which takes the Series S sizes only (1920x1080 out), and at this output the title stops at its first upscaling; frame generation and VICTORY_FSR_PATH need DLSS on Series X",
            ),
        ),
        (true, false, true) if matches!(asked, Mode::Dlaa | Mode::Quality) => (Some(asked), None),
        (true, false, true) => (
            Some(Mode::Quality),
            Some(
                "scene at 1280x720 (quality): without DLSS the title's own FidelityFX upscales, which takes 1280x720 or 1920x1080 in only",
            ),
        ),
    }
}

#[cfg(windows)]
pub fn run(
    exe: &Path,
    unimplemented: Unimplemented,
    strict: bool,
    execute: bool,
    console: Console,
) -> Result<()> {
    use std::sync::Arc;
    use victory_hle::{HleResolver, HostPolicy};
    use victory_loader::{BindReport, UnimplementedPolicy, WithTitleDlls};

    if execute {
        check_cpu_features()?;
    }
    // A title that relaunched itself: the old process must be gone first.
    victory_hle::modules::lifecycle::wait_for_previous();
    let cfg = victory_core::Config::load()?;
    if execute && std::env::var_os("VICTORY_SHADOW_FILE").is_none_or(|v| v != "0") {
        victory_hle::modules::d3d12x::use_shadow_file_dir(cfg.cache_subdir("shadow-files")?);
    }
    if let Some(dir) = cfg.prepare_page_files()? {
        victory_hle::modules::xmem::use_page_files(dir);
    }
    // DLSS and frame generation (`VICTORY_DLSS`, `VICTORY_FRAMEGEN`): Streamline
    // is loaded before anything of the title or the host GPU, and fails soft;
    // only if it offers one of them does the title render through its
    // FidelityFX path, which DLSS takes over (`native_1440p::prepare_upscaler`).
    let mut asked = victory_hle::streamline::Asked::from_env().map_err(anyhow::Error::msg)?;
    asked.series_s = matches!(console, Console::SeriesS);
    // No DLAA on Series S (`Mode::on_console`): the scene stays the title's own 1280x720,
    // also when frame generation alone would keep it at the picture's size.
    if asked.fit_console() {
        println!("upscaling      no DLAA on Series S: its 1920x1080 scene stops the game at the start; the game's 1280x720 (quality) instead");
    }
    // A full-size scene fits on Series X with the 1440p output, or at 2160p
    // when both `VICTORY_RT_HEAP_MB` and `VICTORY_SCENE_POOL_MB` expand the
    // title's built-in 1440p render-target heap and scene pool (`heap_budget`).
    let output_1440p = ["VICTORY_RENDER_1080P", "VICTORY_NATIVE_1440P"].iter().any(|v| std::env::var(v).as_deref() == Ok("1"));
    let expanded_4k = heap_budget::has_explicit_series_x_budget();
    let full_size_fits = matches!(console, Console::SeriesX) && (output_1440p || expanded_4k);
    let mode = asked.mode.for_scene(full_size_fits);
    if mode != asked.mode {
        println!(
            "upscaling      {} needs a scene the size of the output, which the title has no room for here (Series X 1440p, or 4K with VICTORY_RT_HEAP_MB=3840 and VICTORY_SCENE_POOL_MB=2048): {} instead",
            asked.mode.name(),
            mode.name()
        );
        asked.mode = mode;
    }
    let available = victory_hle::streamline::init(&asked);
    let pc_fsr = execute
        && !available.dlss
        && std::env::var("VICTORY_PC_FSR").as_deref() == Ok("1")
        && victory_hle::modules::fidelityfx::init_pc(&asked.fidelityfx_dir);
    let pc_fg4 = pc_fsr && asked.fsr_framegen
        && victory_hle::streamline::enable_host_fsr4(&asked.fidelityfx_dir);
    // `VICTORY_FSR_PATH=1`: the title's FidelityFX path at VICTORY_DLSS_MODE's
    // scale with its own FidelityFX upscaling (no Streamline): DLSS's
    // comparison (Series S only: see `upscaler_mode`).
    let fsr_path = std::env::var_os("VICTORY_FSR_PATH").is_some_and(|v| v == "1");
    // (FSR 3 frame generation reads the upscaling's inputs as DLSS Frame
    // Generation does: the title renders through its FidelityFX path too.)
    // Series S keeps its established title dimensions. Series X uses the
    // existing startup scale patch only when the host upscaler passed preflight.
    let pc_mode = pc_fsr && matches!(console, Console::SeriesX);
    let (upscaler, changed) = upscaler_mode(
        available.dlss || available.framegen || available.fsr_framegen || pc_mode || fsr_path,
        available.dlss,
        asked.series_s,
        asked.mode,
    );
    if pc_fsr {
        println!("upscaling      PC FidelityFX; experimental FSR 4 frame generation {}", if pc_fg4 { "requested" } else { "off" });
    }
    if let Some(why) = changed {
        println!("upscaling      {why}");
        victory_hle::start_notice::add(&[why]);
    }
    // What this card does for frame generation (also on the picture for the first seconds).
    for (i, line) in victory_hle::streamline::notice_at_start().iter().enumerate() {
        println!("{}{line}", if i == 0 { "frame gen      " } else { "               " });
    }
    // Without a playback device the title freezes at the story's loading screen (issue #305).
    if victory_hle::modules::audio::output::has_playback_device() == Some(false) {
        use victory_hle::modules::audio::output::NO_OUTPUT_NOTICE;
        for (i, line) in NO_OUTPUT_NOTICE.iter().enumerate() {
            println!("{}{line}", if i == 0 { "audio          " } else { "               " });
        }
        victory_hle::start_notice::add(&NO_OUTPUT_NOTICE);
    }
    if let Some(mode) = upscaler.filter(|_| fsr_path && !asked.any()) {
        println!("upscaling      the title's own FidelityFX at the {} scale (VICTORY_FSR_PATH=1)", mode.name());
    }
    if asked.any() {
        println!(
            "upscaling      DLSS {}, frame generation {}{}",
            if available.dlss { "on" } else if asked.dlss { "asked, not available" } else { "off" },
            if available.framegen { "on" } else if asked.framegen { "asked, not available" } else { "off" },
            upscaler.map(|m| format!(", scene at the {} scale ({})", m.name(), m.scale())).unwrap_or_default()
        );
    }
    // A folder in place of the executable: the title's executable in it (reading a folder
    // as a file fails with "Access is denied", which says nothing of the mistake).
    let found = title_executable(exe)?;
    let exe = found.as_path();
    let original = std::fs::read(exe).with_context(|| format!("reading {}", exe.display()))?;
    let mut prepared = victory_loader::prepare(&original)?;
    let hash = prepared.original_hash.to_hex();
    let build = victory_game::identify(&hash);
    #[cfg(windows)]
    let trainer_pack = if execute && crate::embedded_trainer::requested() {
        let result = crate::embedded_trainer::prepare(build.is_some());
        if result.is_err() {
            crate::embedded_trainer::report(if build.is_none() {
                crate::session::REJECTED
            } else {
                crate::session::FAILED
            });
        }
        Some(result.context("preparing built-in trainer v13")?)
    } else {
        None
    };
    match build {
        Some(build) => {
            println!("build          {} ({hash})", build.label);
            // The archive the title opens first: without it, or with another file in its
            // place, the title stops in its package mounts at a breakpoint (+0x2237178)
            // before any window, which names nothing (Marvisak/VIctory#8 and #12).
            if execute {
                let title_dir = exe.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
                // Every archive of the package first, by name (a look-alike named) and by its
                // start (`missing_archives`, `damaged_archives`), then upstream's check.
                check_archives(title_dir, build.archives)?;
                check_startup_archive(&title_dir.join(build.startup_archive))?;
            }
        }
        None => println!("build          unknown ({hash})"),
    }
    if let Some(build) = build {
        let skip = std::env::var(SKIP_FILE_CHECK_ENV).ok();
        check_package_files(build, exe.parent().unwrap_or(Path::new(".")), execute, skip.as_deref())?;
    }
    // (Not with the title's FidelityFX path asked for: DLSS, frame
    // generation and `VICTORY_FSR_PATH` take the title's FidelityFX
    // upscaler, which the known build's patches turn off.)
    apply_title_patches(&mut prepared, build, upscaler.is_none())?;

    // A 1440p output instead of the Series X's 4K one (`native_1440p`): the
    // patched image goes to a folder of its own, beside the stock one.
    let render_1080p = std::env::var("VICTORY_RENDER_1080P").as_deref() == Ok("1");
    let native_1440p = render_1080p || std::env::var("VICTORY_NATIVE_1440P").as_deref() == Ok("1");
    let images = if native_1440p {
        anyhow::ensure!(matches!(console, Console::SeriesX), "1440p output needs the Series X profile");
        if upscaler.is_some() && render_1080p {
            println!("display        VICTORY_RENDER_1080P is left out: VICTORY_DLSS_MODE sets the scene's size");
        }
        let (w, h) = native_1440p::prepare(&mut prepared, render_1080p && upscaler.is_none())
            .map_err(|e| if build.is_some() { e } else { e.context(changed_copy(exe)) })?;
        // The display mode reported to the title stays the 3840x2160 default
        // (`dxgi::display_size`), as on Series S: the output is 1440p from the
        // title's own settings (`native_1440p::prepare`).
        // SAFETY: nothing else runs yet; the title reads this later.
        unsafe {
            std::env::set_var("VICTORY_NATIVE_1440P", "1");
        }
        match upscaler.map(|mode| (mode, native_1440p::prepare_upscaler(&mut prepared, mode))) {
            Some((mode, Ok(()))) => {
                let [rw, rh] = mode.render_size([native_1440p::width(), native_1440p::height()]);
                println!(
                    "display        {}x{} SDR, scene {rw}x{rh} through the title's FidelityFX path ({})",
                    native_1440p::width(),
                    native_1440p::height(),
                    mode.name()
                );
                cfg.cache_subdir(&format!("images/native-{}x{}-upscaler-{}-sdr", native_1440p::width(), native_1440p::height(), mode.name()))?
            }
            other => {
                if let Some((_, Err(e))) = other {
                    println!("upscaling      the title's FidelityFX path was not patched in: {e:#}");
                }
                println!("display        {}x{} SDR, scene {w}x{h}", native_1440p::width(), native_1440p::height());
                cfg.cache_subdir(&format!("images/{}-{}x{}-sdr", if render_1080p { "1080p-to" } else { "native" }, native_1440p::width(), native_1440p::height()))?
            }
        }
    } else if let Some(mode) = upscaler {
        match native_1440p::prepare_upscaler(&mut prepared, mode) {
            Ok(()) => {
                println!("display        the title's output, scene at {} of it through its FidelityFX path ({})", mode.scale(), mode.name());
                cfg.cache_subdir(&format!("images/upscaler-{}", mode.name()))?
            }
            Err(e) => {
                println!("upscaling      the title's FidelityFX path was not patched in: {e:#}");
                cfg.cache_subdir("images")?
            }
        }
    } else if std::env::var("VICTORY_RENDERER_TEMPORAL").as_deref() == Ok("1") {
        match native_1440p::prepare_temporal(&mut prepared) {
            Ok(()) => {
                println!("display        the title's own temporal pass (renderer 6), not its FidelityFX path (VICTORY_RENDERER_TEMPORAL=1)");
                cfg.cache_subdir("images/renderer-temporal")?
            }
            Err(e) => {
                println!("display        the renderer was not patched: {e:#}");
                cfg.cache_subdir("images")?
            }
        }
    } else if std::env::var("VICTORY_NATIVE_4K").as_deref() == Ok("1") && matches!(console, Console::SeriesX) {
        // The scene at the output's size with no upscaler at all: the stock
        // path, its temporal pass at scale 1 (`prepare_native_scene`). With
        // DLSS on, `VICTORY_DLSS_MODE=dlaa` above is the full-size scene.
        match native_1440p::prepare_native_scene(&mut prepared) {
            Ok(()) => {
                println!("display        the title's output, scene at its full size through the title's own temporal pass (no upscaler)");
                cfg.cache_subdir("images/native-scene")?
            }
            Err(e) => {
                println!("display        the full-size scene was not patched in: {e:#}");
                cfg.cache_subdir("images")?
            }
        }
    } else {
        cfg.cache_subdir("images")?
    };
    // Resolve the title manifest and persistent storage directory early so
    // hidden engine graphics settings (`settings.ini`) can inform heap/pool
    // expansion before the patched executable image is written and mapped.
    let title_dir = exe.parent().unwrap_or(Path::new("."));
    // A missing manifest leaves id 0 and no storage quota.
    let manifest =
        std::fs::read_to_string(title_dir.join("MicrosoftGame.config")).unwrap_or_default();
    let title = victory_hle::runtime::Title::from_manifest(&manifest);
    let storage = cfg.data_subdir(&format!("{:08X}/storage", title.id))?;
    let gfx_settings_path = victory_game::settings::runtime::resolve_settings_path(&storage);
    let gfx_preset = victory_game::settings::runtime::asked_preset();
    let gfx_report = victory_game::settings::runtime::load(gfx_settings_path, gfx_preset);
    if gfx_report.created_default {
        println!(
            "gfx settings   {} created with stock defaults (preset {})",
            gfx_report.path.display(),
            gfx_report.preset.as_str()
        );
    } else if gfx_report.active_overrides == 0 {
        println!(
            "gfx settings   {}: all 88 hidden settings at stock default",
            gfx_report.path.display()
        );
    } else {
        println!(
            "gfx settings   {}: {} of {} hidden settings active (preset {}, {} reset-tier)",
            gfx_report.path.display(),
            gfx_report.active_overrides,
            victory_game::settings::SETTINGS.len(),
            gfx_report.preset.as_str(),
            gfx_report.reset_overrides
        );
    }
    if !gfx_report.launcher_managed_ignored.is_empty() {
        println!(
            "gfx settings   ignored {} launcher-managed Larp key(s) (configure in VIctory Launcher): {}",
            gfx_report.launcher_managed_ignored.len(),
            gfx_report.launcher_managed_ignored.join(", ")
        );
    }
    for bad in &gfx_report.bad_values {
        eprintln!("VIctory: gfx settings: ignored invalid value ({bad})");
    }
    for unknown in &gfx_report.unknown_keys {
        eprintln!("VIctory: gfx settings: ignored unknown key ({unknown})");
    }
    for warn in &gfx_report.warnings {
        eprintln!("VIctory: gfx settings: {warn}");
    }

    // Room for a full-size scene or Ultra hidden graphics settings (`heap_budget`):
    // expand the title's render-target (WC) heap and scene/alias pool before
    // mapping. Auto-expands whenever non-default high/ultra hidden settings are
    // loaded (opt out with `VICTORY_GFX_AUTO_BUDGET=0`).
    let series_s = matches!(console, Console::SeriesS);
    let auto_budget = gfx_report.needs_expanded_budget()
        && std::env::var("VICTORY_GFX_AUTO_BUDGET").as_deref() != Ok("0");
    let stock_rt_mb = if series_s { 1277 } else { 2199 };
    let stock_pool_mb = if series_s { 297 } else { 710 };
    let rt_heap_bytes = heap_budget::rt_heap_asked(series_s)
        .or_else(|| auto_budget.then_some(heap_budget::SAFE_MAX_RT_HEAP_BYTES));
    let images = match rt_heap_bytes {
        Some(bytes) => match heap_budget::prepare_rt_heap_for(&mut prepared, bytes, series_s) {
            Ok(()) => {
                println!(
                    "memory         render-target heap {} MB (stock {stock_rt_mb} MB{})",
                    bytes >> 20,
                    if auto_budget && std::env::var_os("VICTORY_RT_HEAP_MB").is_none() {
                        ", auto for hidden gfx settings"
                    } else {
                        ""
                    }
                );
                image_folder_with(&images, &format!("rtheap{}{}", bytes >> 20, if series_s { "s" } else { "" }))?
            }
            Err(e) => {
                println!("memory         the render-target heap was not made bigger: {e:#}");
                images
            }
        },
        None => images,
    };
    let scene_pool_units = heap_budget::scene_pool_asked(series_s)
        .or_else(|| auto_budget.then_some(heap_budget::AUTO_SCENE_POOL_UNITS));
    let images = match scene_pool_units {
        Some(units) => match heap_budget::prepare_scene_pool_for(&mut prepared, units, series_s) {
            Ok(array) => {
                println!(
                    "memory         scene pool {} MB (stock {stock_pool_mb} MB{}), its array of units in a new section at +{array:#x}",
                    units / 16,
                    if auto_budget && std::env::var_os("VICTORY_SCENE_POOL_MB").is_none() {
                        ", auto for hidden gfx settings"
                    } else {
                        ""
                    }
                );
                image_folder_with(&images, &format!("scenepool{}{}", units / 16, if series_s { "s" } else { "" }))?
            }
            Err(e) => {
                println!("memory         the scene pool was not made bigger: {e:#}");
                images
            }
        },
        None => images,
    };
    victory_hle::modules::d3d12x::use_shader_cache(cfg.cache_subdir("shaders")?);
    let image = victory_loader::load(&prepared, &images)?;
    // The program is mapped from the copy `load` wrote: the file's bytes
    // and their patched copy are not read again, and were held for the
    // whole run (two blocks of 114.7 MB each for the title, in
    // physical memory: run 65's memory map).
    let image_name = prepared.file_name();
    drop(prepared);
    drop(original);
    victory_hle::runtime::set_main_image(image.base());
    victory_hle::runtime::set_image_path(image.base(), exe);
    println!(
        "mapped at      {:#x} (preferred {:#x})",
        image.base(),
        image.info().image_base
    );
    let resolver = HleResolver::new(if strict {
        HostPolicy::none()
    } else {
        HostPolicy::default()
    });
    let wanted = |dll: &str| title_dll(&resolver.host, dll);
    println!(
        "title          {:08X}, storage {} ({} MB)",
        title.id,
        storage.display(),
        title.storage_bytes >> 20
    );
    // The console's fixed drives: the package as `G:`, temporary files `T:`.
    victory_hle::modules::files::mount_at('G', title_dir);
    let temp = cfg.data_subdir(&format!("{:08X}/temp", title.id))?;
    victory_hle::modules::files::mount_at('T', &temp);
    // The F1 menu's save sharing, and an import it staged put in place before the title runs.
    if let Some(data) = storage.parent()
        && let Some(line) = victory_hle::save_share::start(data, title_dir)
    {
        println!("saves          {line}");
    }
    victory_hle::runtime::set_title(victory_hle::runtime::Title { storage, ..title });
    victory_hle::console::set(match console {
        Console::SeriesX => victory_hle::console::Console::SeriesX,
        Console::SeriesS => victory_hle::console::Console::SeriesS,
    });
    println!("console        {}", victory_hle::console::current().name());
    let dlls = victory_loader::load_title_dlls(image.info(), title_dir, &images, &wanted)?;
    for (name, dll) in &dlls {
        println!("title dll      {name} at {:#x}", dll.base());
        victory_hle::runtime::set_image_path(dll.base(), &title_dir.join(name));
    }
    let imported: Vec<&str> = image
        .info()
        .imports
        .iter()
        .map(|m| m.dll.as_str())
        .collect();
    let mapped: Vec<&str> = dlls.iter().map(|(name, _)| name.as_str()).collect();
    let absent = absent_title_dlls(&imported, &mapped, &wanted);
    if !absent.is_empty() {
        let message = format!(
            "{} not in {}, and neither the host nor VIctory provides {}: the package is \
             incomplete; copy every file of the package next to the executable",
            absent.join(", "),
            title_dir.display(),
            if absent.len() == 1 { "it" } else { "them" },
        );
        println!("missing dlls   {message}");
        // None of their imports can be bound, so the title stops at its first
        // call into one (the game, build 1.0.2.1, at +0x2237178 during
        // System Init, #930) with nothing saying why. Stubs only if asked for.
        if execute && matches!(unimplemented, Unimplemented::Trap) {
            anyhow::bail!(
                "the title's own DLLs are missing: {message} (`--unimplemented zero` runs it anyway)"
            );
        }
    }

    let policy = match unimplemented {
        Unimplemented::Trap => UnimplementedPolicy::Trap,
        Unimplemented::Zero => UnimplementedPolicy::ReturnZero,
    };
    let with_dlls = WithTitleDlls {
        inner: &resolver,
        dlls: &dlls,
    };
    // The title's Bink exports go through the movie skipper when
    // VICTORY_SKIP_BINK asks for it (bound as before otherwise); beneath
    // the FidelityFX interposer, which only looks at its own DLL.
    let with_dlls = victory_hle::modules::bink::SkipMovies { inner: &with_dlls };
    // The builder's two methods get wrappers when compacted sizes are
    // answered; every other import binds as before.
    #[cfg(windows)]
    let with_dlls = BuilderWatch(&with_dlls);
    let show = |name: &str, report: BindReport| {
        println!(
            "bound          {name}: {} hle, {} host, {} title, {} missing",
            report.hle,
            report.host,
            report.title,
            report.missing.len()
        );
        for m in &report.missing {
            println!("  missing      {}!{}", m.dll, m.symbol);
        }
    };
    for (name, dll) in &dlls {
        show(name, dll.bind_imports(&with_dlls, policy)?);
    }
    let exe_name = exe.file_name().unwrap_or_default().to_string_lossy();
    // The title's FidelityFX calls go through ours when DLSS or frame
    // generation is on (bound as before otherwise).
    let interposed = victory_hle::modules::fidelityfx::Interpose { inner: &with_dlls };
    show(&exe_name, image.bind_imports(&interposed, policy)?);
    // Prompts follow the settings only, nothing is detected: keyboard keys
    // when CONTROLS is KEYBOARD or MOUSE AND KEYBOARD is on, the title's own
    // Xbox pictures otherwise. (Keys used to be drawn unless
    // VICTORY_PROMPTS said otherwise, so players on a pad saw keys.)
    if execute && keyboard_selected() {
        show_keys_in_prompts(&image, build);
    } else if execute {
        println!("prompts        gamepad pictures: CONTROLS is not KEYBOARD and MOUSE AND KEYBOARD is off");
    }
    if execute {
        let size = image.info().size_of_image as usize;
        // SAFETY: the image stays mapped, and nothing of it has run yet.
        unsafe { victory_loader::write_sites::apply_asked(&image_name, image.base(), size) };
        install_wc_heap_demand_hooks(&image, build);
        install_gfx_settings_hooks(&image, build);
    }
    // Descriptor heap hooks (VICTORY_HEAP_HOOKS=1): every store of the title's
    // into its view heap goes through our view of its pages and notes its
    // slots, so a round of the heaps' records reads those slots and no others
    // (`victory-gpu`'s `heap_hooks`). All of them or none: a site whose bytes
    // differ leaves the title as it is, and says which.
    #[cfg(windows)]
    if execute && victory_hle::heap_hooks::on() {
        use victory_loader::heap_sites::{ApplyError, apply, sites};
        let size = image.info().size_of_image as usize;
        let sites = sites();
        // SAFETY: the image stays mapped, nothing of it has run yet, and the
        // cells and the call are statics of `victory-gpu`.
        match unsafe { apply(image.base(), size, victory_hle::heap_hooks::cells_address(), victory_hle::heap_hooks::resolve_address(), &sites) } {
            Ok((hooked, mirror)) => {
                println!("heap hooks: {} places of the title's stores into its view heap hooked", hooked.len());
                victory_hle::heap_hooks::hooked(image.base(), size, hooked.iter().map(|h| (h.span, h.stub, h.len)).collect(), mirror);
                // The trace of the writers no hook took, beside the crash log.
                victory_hle::heap_hooks::trace_to(temp.with_file_name("heap-writers.tsv"));
            }
            Err(ApplyError::Refused(why)) => {
                println!("heap hooks: off for this executable: {why}");
                victory_hle::heap_hooks::refused(&why);
            }
            Err(err @ ApplyError::PartialPatch { .. }) => {
                eprintln!(
                    "heap hooks: fatal: installation failed after partially patching the title image; aborting launch: {err}"
                );
                anyhow::bail!("heap hooks installation failed after partial patch (cannot start title): {err}");
            }
        }
    }
    // The frame rate. VICTORY_FRAME_INTERVAL_MS, or else
    // VICTORY_FRAME_INTERVAL_US (the launcher's no-cap default of 1000):
    // our frame clock ticks at that interval (victory-gpu), and the title
    // is given the matching rate in place of its setting's 30
    // (VICTORY_TITLE_FPS overrides it; `off` leaves the title alone).
    // The US switch used to move only our clock. The title then kept its
    // 30, and a frame that ran past 33.3 ms waited for the next tick of
    // that clock: the present locked at 66.7 ms while the frame was ~30 ms
    // of work.
    #[cfg(windows)]
    if execute {
        use victory_loader::frame_rate::{
            Patched, SITES, apply, asked_interval_ms, asked_interval_us, title_interval_us, title_rate,
        };
        let coupled = asked_interval_ms();
        let clock = coupled
            .map(|ms| (ms, "VICTORY_FRAME_INTERVAL_MS"))
            .or_else(|| asked_interval_us().map(|us| (us as f64 / 1000.0, "VICTORY_FRAME_INTERVAL_US")));
        if let Some((ms, from)) = clock {
            let asked = std::env::var("VICTORY_TITLE_FPS").ok();
            if let Some(rate) = title_rate(ms, asked.as_deref()) {
                let size = image.info().size_of_image as usize;
                // SAFETY: the image stays mapped and nothing of it has run yet.
                let done = unsafe { apply(image.base(), size, rate, &SITES) };
                if done.iter().all(|&status| status == Patched::Done) {
                    println!("frame rate: our clock {ms} ms ({from}); the title's rate {rate} ({} reads patched; it asks for {} us at 60 Hz)", done.len(), title_interval_us(rate, false));
                } else {
                    if coupled.is_some() {
                        victory_hle::decline_coupled_interval();
                    }
                    eprintln!("frame rate: could not patch all title-rate sites for {from}={ms} ms");
                }
            } else if asked.as_deref().is_some_and(|spec| spec.trim() == "off") {
                println!("frame rate: our clock {ms} ms ({from}); the title's own rate left as it is");
            } else {
                if coupled.is_some() {
                    victory_hle::decline_coupled_interval();
                }
                eprintln!("frame rate: invalid VICTORY_TITLE_FPS with {from}={ms} ms");
            }
        }
    }
    if !execute {
        println!("not executing (pass --execute to start the title)");
        return Ok(());
    }
    victory_loader::report_crashes();
    victory_loader::log_crashes_to(temp.with_file_name("crashes.log"));
    victory_hle::runtime::use_console_timers();
    // SAFETY: the title image is mapped and bound, and no title thread runs yet.
    unsafe { victory_hle::mousehook::install(image.base()) };
    #[cfg(feature = "diagnostics")]
    diagnostics(&image, &cfg);
    // In every build, so a release run can be timed on the game clock.
    timers(image.base(), image.info().size_of_image as usize);
    // The capture is diagnostics only: a run set up for it on a plain build
    // would otherwise save no picture and say nothing.
    #[cfg(not(feature = "diagnostics"))]
    if std::env::var_os("VICTORY_CAPTURE").is_some() {
        eprintln!("VIctory: VICTORY_CAPTURE is set, but this build has no diagnostics feature: nothing is captured");
    }
    quiet_title_watchdog(image.base(), image.info().size_of_image as usize);
    let late = LateDlls {
        host: resolver.host.clone(),
        title_dir: title_dir.to_owned(),
        cache_dir: images,
        policy,
        mapped: std::sync::Mutex::new(dlls.clone()),
        lock: LoaderLock::default(),
    };
    victory_hle::runtime::set_title_dll_loader(Box::new(move |file| {
        late.load(file, show).map_err(|e| format!("{e:#}"))
    }));
    // The screen stays on while the title runs: the pad's input reaches the
    // title through GameInput's synthetic pad, which the system's own activity
    // timer never counts, so the power plan's display timeout would turn the
    // picture off with the pad still in hand (`VICTORY_KEEP_AWAKE=0`: leave it
    // to the power plan). Held until the title's main thread ends.
    let _awake = if victory_hle::awake::asked() {
        match victory_hle::awake::hold() {
            Some(held) => {
                println!("display        the screen stays on while the title runs");
                Some(held)
            }
            None => {
                println!("display        the screen could not be held on: the power plan's timeouts apply");
                None
            }
        }
    } else {
        println!("display        the power plan's own screen timeout (VICTORY_KEEP_AWAKE=0)");
        None
    };
    // Imports are bound; start the original trainer at exactly the same
    // point as a legacy launch. No proxy, path setting or second F5 panel.
    // Keep the pinned package alive until after the VISE shutdown callback.
    #[cfg(windows)]
    let _script_runtime = if let Some(pack) = &trainer_pack {
        let guard = script_runtime::start_at(&pack.root, true).context("starting built-in trainer v13");
        crate::embedded_trainer::report(if guard.is_ok() {
            crate::session::STARTED
        } else {
            crate::session::FAILED
        });
        Some(guard?)
    } else if std::env::var_os("VICTORY_TRAINER").is_none() {
        script_runtime::start_if_configured()
    } else { None };
    #[cfg(windows)]
    let _night_session = crate::launcher::trainer::start(trainer_pack.as_ref().map(|p| p.root.clone()));
    // SAFETY: imports are bound; from here on we run title code.
    let main = unsafe { Arc::new(image).spawn_main(dlls)? };
    let code = main
        .join()
        .map_err(|_| anyhow::anyhow!("title main thread panicked"))??;
    println!("title exited with {code}");
    #[cfg(windows)]
    drop(_night_session);
    #[cfg(windows)]
    drop(_script_runtime);
    #[cfg(windows)]
    victory_hle::heap_hooks::write_trace();
    Ok(())
}

/// Shared off-repo VISE loader. Only the explicit raw CLI honours the old
/// `VICTORY_SCRIPT_RUNTIME_DIR`; a packaged launch supplies a verified path.
///
/// Loads `<dir>\vise_core.dll` with restricted DLL search flags and invokes its
/// documented C entry points (`vise_core_bootstrap` / `vise_core_bootstrap_utf8`
/// and `vise_core_shutdown`) without installing proxy DLLs beside the executable.
/// https://learn.microsoft.com/windows/win32/api/libloaderapi/nf-libloaderapi-loadlibraryexw
#[cfg(windows)]
mod script_runtime {
    use std::ffi::{CString, OsStr, c_char, c_void};
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;

    const ENV_DIR: &str = "VICTORY_SCRIPT_RUNTIME_DIR";
    const LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: u32 = 0x0000_0100;
    const LOAD_LIBRARY_SEARCH_DEFAULT_DIRS: u32 = 0x0000_1000;
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *const c_void;
        fn GetLastError() -> u32;
    }

    pub(super) struct Guard {
        shutdown: Option<unsafe extern "C" fn()>,
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            if let Some(shutdown) = self.shutdown.take() {
                // SAFETY: called outside the OS loader lock after the title main
                // thread exits; intentionally leaves the DLL mapped to avoid
                // loader-lock teardown races on process exit.
                unsafe { shutdown() };
            }
        }
    }

    fn to_wide_null(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    pub(super) fn start_if_configured() -> Option<Guard> {
        let raw = std::env::var(ENV_DIR).ok()?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let raw_dir = PathBuf::from(trimmed);
        let dir = match std::path::absolute(&raw_dir) {
            Ok(abs) => abs,
            Err(e) => {
                eprintln!("script runtime skipped (cannot resolve absolute path {}: {e})", raw_dir.display());
                return None;
            }
        };
        start_at(&dir, false)
    }

    pub(super) fn start_at(dir: &std::path::Path, bundled: bool) -> Option<Guard> {
        if let Err(e) = victory_core::ensure_outside_repo(dir) {
            eprintln!("script runtime skipped (path must stay outside repo: {e})");
            return None;
        }
        let dll = dir.join("vise_core.dll");
        if !dll.is_file() {
            println!("script runtime skipped ({} not found)", dll.display());
            return None;
        }
        let dll_wide = to_wide_null(dll.as_os_str());
        // SAFETY: valid NUL-terminated UTF-16 path; restricted search flags prevent CWD hijacking.
        let module = unsafe {
            LoadLibraryExW(
                dll_wide.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | if bundled {
                    LOAD_LIBRARY_SEARCH_SYSTEM32
                } else {
                    LOAD_LIBRARY_SEARCH_DEFAULT_DIRS
                },
            )
        };
        if module.is_null() {
            // SAFETY: queries last Win32 error on the current thread immediately after failure.
            let err = unsafe { GetLastError() };
            println!("script runtime failed to load {} (win32 error {err})", dll.display());
            return None;
        }

        // Prefer wide `vise_core_bootstrap(const wchar_t*)` on Windows (lossless for
        // non-ASCII paths), falling back to `vise_core_bootstrap_utf8(const char*)`.
        // SAFETY: `module` is a valid loaded DLL handle; symbol names are NUL-terminated ASCII.
        let boot_w = unsafe { GetProcAddress(module, c"vise_core_bootstrap".as_ptr().cast()) };
        let boot_u8 = unsafe { GetProcAddress(module, c"vise_core_bootstrap_utf8".as_ptr().cast()) };
        let shutdown_ptr = unsafe { GetProcAddress(module, c"vise_core_shutdown".as_ptr().cast()) };

        let ok = if !boot_w.is_null() {
            // SAFETY: verified C ABI `int vise_core_bootstrap(const wchar_t* root_dir)`.
            let f: unsafe extern "C" fn(*const u16) -> i32 = unsafe { std::mem::transmute(boot_w) };
            let root_w = to_wide_null(dir.as_os_str());
            let rc = unsafe { f(root_w.as_ptr()) };
            rc == 1
        } else if !boot_u8.is_null() {
            // SAFETY: verified C ABI `int vise_core_bootstrap_utf8(const char* root_dir)`.
            let f: unsafe extern "C" fn(*const c_char) -> i32 = unsafe { std::mem::transmute(boot_u8) };
            let root_c = CString::new(dir.to_string_lossy().as_bytes()).ok()?;
            let rc = unsafe { f(root_c.as_ptr()) };
            rc == 1
        } else {
            println!("script runtime skipped ({} missing vise_core_bootstrap export)", dll.display());
            false
        };

        if !ok {
            println!("script runtime bootstrap failed for {}", dir.display());
            return None;
        }
        println!("script runtime active ({})", dir.display());
        let shutdown = (!shutdown_ptr.is_null()).then(|| {
            // SAFETY: verified C ABI `void vise_core_shutdown(void)`.
            unsafe { std::mem::transmute::<*const c_void, unsafe extern "C" fn()>(shutdown_ptr) }
        });
        Some(Guard { shutdown })
    }
}

/// Whether the settings ask for keyboard prompts: CONTROLS is KEYBOARD
/// (`VICTORY_CONTROLS=keyboard`) or MOUSE AND KEYBOARD is on (`VICTORY_MNK=1`).
fn keyboard_selected() -> bool {
    keyboard_selected_by(std::env::var("VICTORY_CONTROLS").ok().as_deref(), std::env::var("VICTORY_MNK").ok().as_deref())
}

fn keyboard_selected_by(controls: Option<&str>, mnk: Option<&str>) -> bool {
    controls.is_some_and(|c| c.eq_ignore_ascii_case("keyboard")) || mnk == Some("1")
}

#[cfg(test)]
#[path = "../tests/unit/run/prompt_choice_tests.rs"]
mod prompt_choice_tests;

#[cfg(windows)]
fn show_keys_in_prompts(
    image: &victory_loader::LoadedImage,
    build: Option<&victory_game::KnownBuild>,
) {
    let Some(build) = build else {
        println!("prompts        gamepad pictures: keyboard prompts require a known build");
        return;
    };
    if std::env::var_os("VICTORY_MNK_BINDINGS").is_some() {
        println!("prompts        gamepad pictures: keyboard prompts use the stock Victory bindings");
        return;
    }
    // SAFETY: the original executable's hash matched this build. The mapped
    // image is bound and no title thread is running yet.
    match unsafe { victory_game::prompts::hook::install(image, build.key_prompts) } {
        Ok(()) => println!("prompts        keyboard keys: hook placed"),
        Err(refused) => println!("prompts        gamepad pictures: {refused}"),
    }
}

/// The debugging aids (README): scheduled stack dumps, watched values and
/// memory saved on a crash.
#[cfg(all(windows, feature = "diagnostics"))]
fn diagnostics(image: &victory_loader::LoadedImage, cfg: &victory_core::Config) {
    victory_loader::dump_stacks_on_schedule();
    victory_loader::profile_on_schedule(victory_hle::frame_phase);
    victory_hle::modules::audio::capture::start();
    watch(image.base(), image.info().size_of_image as usize);
    poke(image.base(), image.info().size_of_image as usize);
    // Debugging aid: `VICTORY_CRASH_SAVE=<rva>:<len>,...` (hex) writes those
    // title ranges to `crash-<rva>.bin` in the cache dir on a crash.
    let size = image.info().size_of_image as usize;
    let ranges = std::env::var("VICTORY_CRASH_SAVE").unwrap_or_default();
    let hex = |s: &str| usize::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok();
    victory_loader::save_on_crash(
        ranges
            .split(',')
            .filter_map(|r| r.split_once(':'))
            .filter_map(|(rva, len)| Some((hex(rva)?, hex(len)?)))
            .filter(|&(rva, len)| rva.checked_add(len).is_some_and(|end| end <= size))
            .map(|(rva, len)| {
                let file = cfg.cache_dir.join(format!("crash-{rva:x}.bin"));
                (image.base() + rva, len, file)
            })
            .collect(),
    );
}

/// Debugging aid: `VICTORY_WATCH=<rva>,...` (hex) logs the u32 at each
/// title+rva whenever it changes, polled every 5 ms (an engine's state, say).
#[cfg(all(windows, feature = "diagnostics"))]
fn watch(base: usize, size: usize) {
    let Ok(list) = std::env::var("VICTORY_WATCH") else {
        return;
    };
    let rvas: Vec<usize> = list
        .split(',')
        .filter_map(|r| usize::from_str_radix(r.trim().trim_start_matches("0x"), 16).ok())
        .filter(|&rva| rva.checked_add(4).is_some_and(|end| end <= size))
        .collect();
    std::thread::spawn(move || {
        let mut seen = vec![None; rvas.len()];
        loop {
            for (&rva, seen) in rvas.iter().zip(&mut seen) {
                // SAFETY: four bytes inside the mapped image, checked above.
                let value = unsafe { ((base + rva) as *const u32).read_volatile() };
                if *seen != Some(value) {
                    eprintln!("VIctory: title+{rva:#x} = {value:#x}");
                    *seen = Some(value);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });
}

/// Debugging aid: `VICTORY_TIMER_LOG=1` logs the title's timers once a
/// second (`victory_loader::frame_rate`): its frame time and limiter flag,
/// and each timer's two times, step in seconds and in milliseconds. Whether
/// game time keeps to the wall clock at any frame rate is read from these.
#[cfg(windows)]
fn timers(base: usize, size: usize) {
    use victory_loader::frame_rate::{FRAME_US, LIMITER_ON, TIMERS};
    if std::env::var("VICTORY_TIMER_LOG").ok().as_deref() != Some("1") {
        return;
    }
    if TIMERS.iter().chain([&FRAME_US, &LIMITER_ON]).any(|&rva| rva + 0x14 > size) {
        return;
    }
    std::thread::spawn(move || {
        let start = std::time::Instant::now();
        let u32_at = |rva: usize| {
            // SAFETY: inside the mapped image (checked above), title data.
            unsafe { ((base + rva) as *const u32).read_volatile() }
        };
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let timers: Vec<String> = TIMERS
                .iter()
                .map(|&t| {
                    let step = f32::from_bits(u32_at(t + 0xc));
                    format!("{} {} {step:.4} {}", u32_at(t), u32_at(t + 4), u32_at(t + 0x10))
                })
                .collect();
            eprintln!(
                "VIctory: the title's timers at {} ms: frame_us {} limiter {} frames {}; timers (time ms, frames, step s, step ms): {}",
                start.elapsed().as_millis(),
                u32_at(FRAME_US),
                u32_at(LIMITER_ON) & 0xff,
                victory_hle::frames_begun(),
                timers.join(" | ")
            );
        }
    });
}

#[cfg(windows)]
static WC_HEAP_ALLOC_ORIG: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(windows)]
static WC_HEAP_FREE_ORIG: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(windows)]
extern "system" fn wc_heap_alloc_hook(allocator: u64, size: u64, align: u64) -> u64 {
    // SAFETY: `WC_HEAP_ALLOC_ORIG` holds the callable trampoline installed before title start.
    let original: extern "system" fn(u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(WC_HEAP_ALLOC_ORIG.load(std::sync::atomic::Ordering::Acquire)) };
    let at = original(allocator, size, align);
    victory_hle::wcdemand::allocated(allocator as usize, at as usize, size as usize);
    at
}

#[cfg(windows)]
extern "system" fn wc_heap_free_hook(allocator: u64, at: u64) -> u64 {
    victory_hle::wcdemand::freeing(allocator as usize, at as usize);
    // SAFETY: `WC_HEAP_FREE_ORIG` holds the callable trampoline installed before title start.
    let original: extern "system" fn(u64, u64) -> u64 =
        unsafe { std::mem::transmute(WC_HEAP_FREE_ORIG.load(std::sync::atomic::Ordering::Acquire)) };
    original(allocator, at)
}

/// Detours `xmem_extheap_alloc_vfn` and `xmem_extheap_free_vfn` on known builds
/// so the write-combined heap commits on allocation and calls `MEM_DECOMMIT` on
/// free (`victory_gpu::wcdemand`). Verifies both entry prologues byte-for-byte
/// first and leaves the heap untouched if either differs.
#[cfg(windows)]
fn install_wc_heap_demand_hooks(
    image: &victory_loader::LoadedImage,
    build: Option<&'static victory_game::KnownBuild>,
) {
    if !victory_hle::wcdemand::enabled() {
        println!("memory         write-combined heap demand commit disabled (VICTORY_WC_DEMAND=0)");
        return;
    }
    let Some(wc) = build.and_then(|b| b.wc_heap) else {
        return;
    };
    let base = image.base();
    let size = image.info().size_of_image as usize;
    let entries = [
        ("xmem_extheap_alloc_vfn", wc.alloc, wc_heap_alloc_hook as *const () as usize, &WC_HEAP_ALLOC_ORIG),
        ("xmem_extheap_free_vfn", wc.free, wc_heap_free_hook as *const () as usize, &WC_HEAP_FREE_ORIG),
    ];
    if wc.allocator >= size || entries.iter().any(|(_, f, ..)| f.rva.saturating_add(f.entry.len()) > size) {
        eprintln!("VIctory: wcdemand: hook offsets exceed mapped image size; leaving WC heap upfront-committed");
        return;
    }
    // SAFETY: image is mapped at `base` and bounds were checked above; read-only verification.
    let differs = entries
        .iter()
        .find(|(_, f, ..)| unsafe { std::slice::from_raw_parts((base + f.rva) as *const u8, f.entry.len()) } != f.entry);
    if let Some((name, f, ..)) = differs {
        eprintln!(
            "VIctory: wcdemand: {name} at title+{:#x} does not match expected prologue; leaving WC heap upfront-committed",
            f.rva
        );
        return;
    }
    // SAFETY: known retail build verified above, mapped at `base`, and no title
    // code is executing yet. `alloc` is detoured first; if `free` fails we do
    // not arm `wcdemand` so the heap remains upfront-committed safely.
    let placed = entries.iter().all(|&(name, f, hook, original)| {
        match unsafe { victory_loader::detour::detour(base + f.rva, f.entry, f.rip_relative, hook, original) } {
            Ok(()) => true,
            Err(e) => {
                eprintln!("VIctory: wcdemand: {name} at title+{:#x} not detoured: {e}", f.rva);
                false
            }
        }
    });
    if placed {
        victory_hle::wcdemand::arm(base + wc.allocator);
        println!("memory         write-combined heap demand commit armed (MEM_DECOMMIT on free)");
    }
}

#[cfg(windows)]
static GFX_SETTINGS_APPLY_ORIG: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(windows)]
static GFX_SETTINGS_ASK_ORIG: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(all(windows, feature = "diagnostics"))]
static GFX_SETTINGS_UPDATE_ORIG: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(windows)]
extern "system" fn gfx_settings_apply_hook(manager: usize, settings: usize, flag: u32) -> u64 {
    // SAFETY: `settings` is the title's writable `0x6F8`-byte settings block on the
    // applying thread before `frame_settings_mgr_apply` copies it into `current`.
    unsafe { victory_game::settings::runtime::applying(settings as *mut u8) };
    // SAFETY: `GFX_SETTINGS_APPLY_ORIG` holds the callable trampoline installed before title start.
    let original: extern "system" fn(usize, usize, u32) -> u64 = unsafe {
        std::mem::transmute(GFX_SETTINGS_APPLY_ORIG.load(std::sync::atomic::Ordering::Acquire))
    };
    original(manager, settings, flag)
}

#[cfg(windows)]
extern "system" fn gfx_settings_ask_hook(manager: usize) -> u64 {
    // SAFETY: `manager` is the title's live settings manager on the job-graph polling thread.
    unsafe { victory_game::settings::runtime::asking(manager) };
    // SAFETY: `GFX_SETTINGS_ASK_ORIG` holds the callable trampoline installed before title start.
    let original: extern "system" fn(usize) -> u64 = unsafe {
        std::mem::transmute(GFX_SETTINGS_ASK_ORIG.load(std::sync::atomic::Ordering::Acquire))
    };
    original(manager)
}

#[cfg(all(windows, feature = "diagnostics"))]
extern "system" fn gfx_settings_update_hook(manager: usize) -> u64 {
    victory_game::settings::runtime::note_update();
    // SAFETY: `GFX_SETTINGS_UPDATE_ORIG` holds the callable trampoline installed before title start.
    let original: extern "system" fn(usize) -> u64 = unsafe {
        std::mem::transmute(GFX_SETTINGS_UPDATE_ORIG.load(std::sync::atomic::Ordering::Acquire))
    };
    original(manager)
}

#[cfg(windows)]
fn reload_gfx_settings_hotkey() {
    let _ = victory_game::settings::runtime::reload_from_disk();
}

/// Detours `frame_settings_mgr_apply` (boot/commit injection) and
/// `frame_settings_mgr_needs_update` (`F6` live hot-reload) on known builds.
/// Verifies every prologue byte-for-byte first so unknown builds stay untouched.
#[cfg(windows)]
fn install_gfx_settings_hooks(
    image: &victory_loader::LoadedImage,
    build: Option<&'static victory_game::KnownBuild>,
) {
    let Some(hooks) = build.and_then(|b| b.settings.as_ref()) else {
        if victory_game::settings::runtime::has_active_overrides() {
            println!("gfx settings   hooks unavailable for this build; hidden settings not applied");
        }
        return;
    };
    let base = image.base();
    let size = image.info().size_of_image as usize;
    let check_bounds = |f: victory_game::HookFunction| f.rva.saturating_add(f.entry.len()) <= size;
    if !check_bounds(hooks.apply) || !check_bounds(hooks.needs_update) {
        eprintln!("VIctory: gfx settings: hook offsets exceed mapped image size; leaving title settings untouched");
        return;
    }
    // SAFETY: known retail build verified above, mapped at `base`, and no title
    // code is executing yet; `detour` checks prologue bytes before patching.
    match unsafe {
        victory_loader::detour::detour(
            base + hooks.apply.rva,
            hooks.apply.entry,
            hooks.apply.rip_relative,
            gfx_settings_apply_hook as *const () as usize,
            &GFX_SETTINGS_APPLY_ORIG,
        )
    } {
        Ok(()) => {}
        Err(e) => {
            eprintln!(
                "VIctory: gfx settings: frame_settings_mgr_apply at title+{:#x} not detoured: {e}",
                hooks.apply.rva
            );
            return;
        }
    }
    // SAFETY: as above; optional live-reload hook polled once per frame.
    let live = match unsafe {
        victory_loader::detour::detour(
            base + hooks.needs_update.rva,
            hooks.needs_update.entry,
            hooks.needs_update.rip_relative,
            gfx_settings_ask_hook as *const () as usize,
            &GFX_SETTINGS_ASK_ORIG,
        )
    } {
        Ok(()) => true,
        Err(e) => {
            eprintln!(
                "VIctory: gfx settings: frame_settings_mgr_needs_update at title+{:#x} not detoured: {e}; live reload disabled",
                hooks.needs_update.rva
            );
            false
        }
    };
    #[cfg(feature = "diagnostics")]
    if check_bounds(hooks.update) {
        // SAFETY: as above; optional diagnostics counter.
        let _ = unsafe {
            victory_loader::detour::detour(
                base + hooks.update.rva,
                hooks.update.entry,
                hooks.update.rip_relative,
                gfx_settings_update_hook as *const () as usize,
                &GFX_SETTINGS_UPDATE_ORIG,
            )
        };
    }
    victory_game::settings::runtime::hooks_installed(hooks, live);
    if live {
        victory_hle::on_gfx_reload(reload_gfx_settings_hotkey);
        println!(
            "gfx settings   hooks armed (boot apply + {} live reload{})",
            if crate::embedded_trainer::requested() { "F2" } else { "F6" },
            if victory_game::settings::runtime::live_reset_allowed() {
                ", VICTORY_GFX_LIVE_RESET=1"
            } else {
                ""
            }
        );
    } else {
        println!("gfx settings   boot apply hook armed (live reload unavailable)");
    }
}

/// The title's watchdog thread ends the process when the title's heartbeat has not changed for 30
/// one-second ticks: it writes `0x4D8BD421` to address 0 (`+0x23cf683`, an access violation
/// that reads as a crash). Here a stall that recovers (a long shader build or stream-in on a slow
/// PC) is not a hang, and every run on an RTX 5060 Laptop that ended at `+0x23cf683` had stood 30 s
/// with its frames stopped first. Bit 0 of the byte at `+0x71b6340` is the watchdog's quit flag:
/// set, its thread leaves before it counts (found in trustno1-coder/VIctory-NVIDIA#1428). Set here
/// only for the image this was read from: the trap must be where it was found. Set again every
/// half second, as the title may clear it while it starts. `VICTORY_TITLE_WATCHDOG=1`: the
/// title's watchdog is left alone.
#[cfg(windows)]
fn quiet_title_watchdog(base: usize, size: usize) {
    const TRAP: usize = 0x23cf683;
    const TRAP_BYTES: [u8; 11] = [0xc7, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00, 0x21, 0xd4, 0x8b, 0x4d];
    const QUIT: usize = 0x71b6340;
    if std::env::var_os("VICTORY_TITLE_WATCHDOG").is_some_and(|v| v == "1") {
        return;
    }
    if TRAP + TRAP_BYTES.len() > size || QUIT >= size {
        return;
    }
    // SAFETY: inside the mapped image (checked above); code is readable.
    let found = unsafe { std::slice::from_raw_parts((base + TRAP) as *const u8, TRAP_BYTES.len()) };
    if found != TRAP_BYTES {
        eprintln!("VIctory: the title's watchdog was not found where it is in the image this was made for: left alone");
        return;
    }
    eprintln!(
        "VIctory: the title's 30 s watchdog is told to quit, so a long stall is not ended as a crash at +0x23cf683 \
         (VICTORY_TITLE_WATCHDOG=1: left alone)"
    );
    let flag = base + QUIT;
    let started = std::thread::Builder::new().name("victory-watchdog-off".to_owned()).spawn(move || {
        loop {
            // SAFETY: a byte of the image's writable data (the flag the watchdog reads), checked above.
            let byte = unsafe { &*(flag as *const std::sync::atomic::AtomicU8) };
            byte.fetch_or(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    });
    if let Err(error) = started {
        eprintln!("VIctory: the title's watchdog could not be told to quit: {error}");
    }
}

#[cfg(not(windows))]
fn quiet_title_watchdog(_: usize, _: usize) {}

/// Debugging aid: `VICTORY_POKE=<rva>:<byte>,...` (hex) writes the byte at
/// each title+rva twice a second. A title that ends itself when its main
/// loop has not ticked for a while (the game: 30 s) runs on
/// through slower frames with its tick flag poked. The address must be
/// writable title data.
#[cfg(all(windows, feature = "diagnostics"))]
fn poke(base: usize, size: usize) {
    let Ok(list) = std::env::var("VICTORY_POKE") else {
        return;
    };
    let hex = |s: &str| usize::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok();
    let pokes: Vec<(usize, u8)> = list
        .split(',')
        .filter_map(|p| p.split_once(':'))
        .filter_map(|(rva, byte)| Some((hex(rva)?, u8::try_from(hex(byte)?).ok()?)))
        .filter(|&(rva, _)| rva < size)
        .collect();
    std::thread::spawn(move || {
        loop {
            for &(rva, byte) in &pokes {
                // SAFETY: a byte inside the mapped image, checked above.
                unsafe { ((base + rva) as *mut u8).write_volatile(byte) };
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    });
}

/// DLLs the host or our runtime provide are never taken from the title.
#[cfg(windows)]
fn title_dll(host: &victory_hle::HostPolicy, dll: &str) -> bool {
    !host.allows(dll) && !victory_hle::registry().iter().any(|m| m.serves(dll))
}

/// Binds imports of the title's acceleration-structure builder to the
/// wrappers that answer its compacted-size queries, when they are on.
#[cfg(windows)]
struct BuilderWatch<'a>(&'a dyn victory_loader::ImportResolver);

#[cfg(windows)]
impl victory_loader::ImportResolver for BuilderWatch<'_> {
    fn resolve(&self, dll: &str, symbol: &victory_pe::ImportSymbol) -> victory_loader::Resolution {
        use victory_loader::{Provenance, Resolution};
        let found = self.0.resolve(dll, symbol);
        if let Resolution::Found {
            address,
            provenance: Provenance::Title,
        } = found
            && dll.eq_ignore_ascii_case("XboxBvhBuilder.dll")
            && let victory_pe::ImportSymbol::Name { name, .. } = symbol
            && let Some(wrapper) = victory_hle::dxr::hook(name, address)
        {
            return Resolution::Found {
                address: wrapper,
                provenance: Provenance::Title,
            };
        }
        found
    }
}

/// The DLLs among `imported` (the main image's static imports) that must
/// come from the title's folder (`wanted`) but were not mapped from it:
/// none of their imports can be bound. Each named once, case ignored.
#[cfg(any(windows, test))]
fn absent_title_dlls(
    imported: &[&str],
    mapped: &[&str],
    wanted: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let mut absent: Vec<String> = Vec::new();
    for &dll in imported {
        let known = |list: &[&str]| list.iter().any(|m| m.eq_ignore_ascii_case(dll));
        if wanted(dll) && !known(mapped) && !absent.iter().any(|a| a.eq_ignore_ascii_case(dll)) {
            absent.push(dll.to_owned());
        }
    }
    absent
}

/// Title DLLs the title loads itself (`LoadLibrary`) that nothing imports,
/// e.g. The title's upscaler behind its FidelityFX loader.
#[cfg(windows)]
struct LateDlls {
    host: victory_hle::HostPolicy,
    title_dir: std::path::PathBuf,
    cache_dir: std::path::PathBuf,
    policy: victory_loader::UnimplementedPolicy,
    /// Every title DLL mapped so far, to bind new ones against.
    mapped: std::sync::Mutex<Vec<(String, victory_loader::LoadedImage)>>,
    lock: LoaderLock,
}

#[cfg(windows)]
impl LateDlls {
    /// Every `LoadLibrary` of the title comes here first. Returns a title
    /// image called `file`, mapping it and the title DLLs it needs first,
    /// binding them and running their `DllMain` on the calling thread, as
    /// the Windows loader would; `None` if `file` is no title image.
    fn load(
        &self,
        file: &str,
        show: impl Fn(&str, victory_loader::BindReport),
    ) -> Result<Option<usize>> {
        use victory_hle::runtime::{forget_image, image_named, set_image_path};
        // Waits while another thread initialises a DLL; a `DllMain` that
        // loads another DLL re-enters.
        self.lock.hold(|| {
            if let Some(base) = image_named(file) {
                return Ok(Some(base));
            }
            let new = {
                let mut mapped = self.mapped.lock().unwrap_or_else(|e| e.into_inner());
                let wanted = |dll: &str| title_dll(&self.host, dll) && image_named(dll).is_none();
                let new = victory_loader::load_title_dll(
                    file,
                    &self.title_dir,
                    &self.cache_dir,
                    &wanted,
                )?;
                let hle = victory_hle::HleResolver::new(self.host.clone());
                let old = victory_loader::WithTitleDlls {
                    inner: &hle,
                    dlls: &mapped,
                };
                let resolver = victory_loader::WithTitleDlls {
                    inner: &old,
                    dlls: &new,
                };
                // As at startup: Bink imports of DLLs loaded later too
                // (VICTORY_SKIP_BINK; bound as before otherwise).
                let resolver = victory_hle::modules::bink::SkipMovies { inner: &resolver };
                for (name, dll) in &new {
                    println!(
                        "title dll      {name} at {:#x} (loaded by the title)",
                        dll.base()
                    );
                    show(name, dll.bind_imports(&resolver, self.policy)?);
                    set_image_path(dll.base(), &self.title_dir.join(name));
                }
                // Visible before their `DllMain`s run, which may load more.
                mapped.extend(new.iter().cloned());
                new
            };
            let failed = new.iter().enumerate().find_map(|(i, (name, dll))| {
                // SAFETY: bound above, dependencies attached first.
                let attached = unsafe { dll.attach() };
                attached
                    .err()
                    .map(|e| (i, e.context(format!("attaching {name}"))))
            });
            let Some((i, error)) = failed else {
                return Ok(new.last().map(|(_, dll)| dll.base()));
            };
            // As `LoadLibrary` does when a `DllMain` fails: detach what this
            // load attached (the failed one too) and unmap all of it.
            let bases: Vec<_> = new.iter().map(|(_, d)| d.base()).collect();
            self.mapped
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(_, d)| !bases.contains(&d.base()));
            for (_, done) in new[..=i].iter().rev() {
                // SAFETY: attached (or failing to) on this thread just now.
                unsafe { done.detach() };
            }
            for (_, dll) in new {
                forget_image(dll.base());
                // SAFETY: detached, and no title code holds it yet.
                unsafe { dll.unload() };
            }
            Err(error)
        })
    }
}

/// The Windows loader lock's shape: one thread at a time, re-entered by
/// the thread that holds it.
#[cfg(windows)]
#[derive(Default)]
struct LoaderLock {
    owner: std::sync::Mutex<(Option<std::thread::ThreadId>, usize)>,
    free: std::sync::Condvar,
}

#[cfg(windows)]
impl LoaderLock {
    fn hold<T>(&self, f: impl FnOnce() -> T) -> T {
        let me = std::thread::current().id();
        let lock = || self.owner.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut owner = lock();
            while owner.0.is_some_and(|o| o != me) {
                owner = self.free.wait(owner).unwrap_or_else(|e| e.into_inner());
            }
            *owner = (Some(me), owner.1 + 1);
        }
        let result = f();
        let mut owner = lock();
        owner.1 -= 1;
        if owner.1 == 0 {
            owner.0 = None;
            self.free.notify_one();
        }
        result
    }
}

#[cfg(test)]
#[path = "../tests/unit/run/package_tests.rs"]
mod package_tests;

#[cfg(test)]
#[path = "../tests/unit/run/absent_tests.rs"]
mod absent_tests;

#[cfg(all(test, windows))]
#[path = "../tests/unit/run.rs"]
mod tests;

#[cfg(all(test, windows))]
#[path = "../tests/unit/run/startup_archive_tests.rs"]
mod startup_archive_tests;

#[cfg(test)]
#[path = "../tests/unit/run/cpu_check_tests.rs"]
mod cpu_check_tests;

#[cfg(not(windows))]
pub fn run(_: &Path, _: Unimplemented, _: bool, _: bool, _: Console) -> Result<()> {
    anyhow::bail!("running titles requires Windows")
}

/// Bytes as lower-case hex.
#[cfg(windows)]
fn hex_str(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The known build's code patches (`VICTORY_TITLE_PATCHES=0`: none; none
/// either unless `own_upscaler`: they make the title keep its own upscaler,
/// and the FidelityFX path of DLSS and frame generation needs the title's
/// choice left alone), then
/// any from `VICTORY_TITLE_PATCH=<rva>:<old hex>:<new hex>,...` and
/// `VICTORY_SKIP_TO_IIS`. The old
/// bytes must be there (another build of the title is refused), and the
/// patched copy has a file name of its own.
#[cfg(windows)]
fn apply_title_patches(
    prepared: &mut victory_loader::PreparedImage,
    build: Option<&victory_game::KnownBuild>,
    own_upscaler: bool,
) -> Result<()> {
    let mut patches = Vec::new();
    let mut names = Vec::new();
    if !own_upscaler && build.is_some_and(|b| !b.patches.is_empty()) {
        println!("title patch    none: the title's FidelityFX path is asked for, its choice of upscaler is left to it");
    } else if std::env::var("VICTORY_TITLE_PATCHES").as_deref() != Ok("0") {
        for p in build.map_or(&[][..], |b| b.patches) {
            patches.push((p.rva, p.expect.to_vec(), p.write.to_vec()));
            names.push(p.name.to_owned());
        }
    }
    let spec = std::env::var("VICTORY_TITLE_PATCH").unwrap_or_default();
    for one in spec.split(',').filter(|p| !p.trim().is_empty()) {
        let parts: Vec<&str> = one.split(':').collect();
        anyhow::ensure!(
            parts.len() == 3,
            "VICTORY_TITLE_PATCH entry is not <rva>:<old>:<new>: {one}"
        );
        let rva = u32::from_str_radix(parts[0].trim().trim_start_matches("0x"), 16)?;
        patches.push((rva, from_hex(parts[1])?, from_hex(parts[2])?));
        names.push("VICTORY_TITLE_PATCH".to_owned());
    }
    // `VICTORY_SKIP_TO_IIS=1` or `all`: the title's -skipToIIS switch (`victory_loader::scenes`).
    let skip = std::env::var("VICTORY_SKIP_TO_IIS").unwrap_or_default();
    for p in victory_loader::scenes::patches(skip.trim()) {
        patches.push(p);
        names.push("VICTORY_SKIP_TO_IIS".to_owned());
    }
    if patches.is_empty() {
        return Ok(());
    }
    prepared.patch(&patches)?;
    for ((rva, old, new), name) in patches.iter().zip(names) {
        println!(
            "title patch    +{rva:#x} {name}: {} -> {}",
            hex_str(old),
            hex_str(new)
        );
    }
    Ok(())
}

/// Bytes from hex digits.
#[cfg(windows)]
fn from_hex(s: &str) -> Result<Vec<u8>> {
    let s = s.trim();
    anyhow::ensure!(s.len().is_multiple_of(2), "odd hex length: {s}");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(anyhow::Error::from))
        .collect()
}
