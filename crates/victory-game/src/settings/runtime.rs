//! Runtime injection and live hot-reload controller for the title's `0x6F8`-byte
//! settings block (`frame_settings_mgr_apply` / `frame_settings_mgr_needs_update`).

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::SettingsManagerHooks;

use super::ini::{IniFile, format_values};
use super::{ApplyWhen, BLOCK_SIZE, FieldKind, GfxPreset, GfxSetting, SETTINGS, find_setting, is_launcher_managed};

type Pick = Option<usize>;

struct OptState {
    def: &'static GfxSetting,
    /// A reload during a temporary photo adjustment updates the underlying
    /// preference. Clearing it must restore that preference, not boot data.
    configured: Pick,
    session: Pick,
    /// Value currently active in the title (`None` = leave title's stock value).
    running: Pick,
    /// Pending live change waiting for `frame_settings_mgr_needs_update`.
    queued: Option<Pick>,
    /// Stock value captured from the title's first `frame_settings_mgr_apply`.
    stock: Option<f64>,
}

impl OptState {
    fn active_value(&self) -> Option<f64> {
        self.running.map(|i| self.def.choices[i].value)
    }
}

struct RuntimeState {
    path: PathBuf,
    preset: GfxPreset,
    opts: Vec<OptState>,
    hooks: Option<&'static SettingsManagerHooks>,
    live_hooked: bool,
    applied_once: bool,
}

/// Summary returned by [`load`] for startup logging and budget auto-scaling.
#[derive(Debug, Clone)]
pub struct LoadReport {
    pub path: PathBuf,
    pub preset: GfxPreset,
    pub created_default: bool,
    pub active_overrides: usize,
    pub reset_overrides: usize,
    pub launcher_managed_ignored: Vec<String>,
    pub unknown_keys: Vec<String>,
    pub bad_values: Vec<String>,
    pub warnings: Vec<String>,
}

impl LoadReport {
    /// True when any hidden graphics setting is overridden above stock (or a
    /// non-default preset other than `Performance` is active), meaning the
    /// title's render-target heap and alias pool should be expanded to prevent
    /// stock console OOM breaks (`+0x2219650` / `+0x2473e88`).
    pub fn needs_expanded_budget(&self) -> bool {
        if self.active_overrides == 0 {
            return false;
        }
        !matches!(self.preset, GfxPreset::Performance) || self.reset_overrides > 0
    }
}

static STATE: Mutex<Option<RuntimeState>> = Mutex::new(None);
/// Lock-free fast-path flag polled on every `frame_settings_mgr_needs_update`.
static QUEUED: AtomicBool = AtomicBool::new(false);
/// True when at least one non-default override is loaded for this run.
static HAS_OVERRIDES: AtomicBool = AtomicBool::new(false);

static DIAG_APPLIES: AtomicU64 = AtomicU64::new(0);
static DIAG_UPDATES: AtomicU64 = AtomicU64::new(0);
static DIAG_LIVE_GIVEN: AtomicU64 = AtomicU64::new(0);

fn lock_state() -> std::sync::MutexGuard<'static, Option<RuntimeState>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Resolves the active `settings.ini` path for `storage_dir` (`<data>/<TitleId>/storage`),
/// honouring `VICTORY_GFX_SETTINGS` if set.
pub fn resolve_settings_path(storage_dir: &Path) -> PathBuf {
    if let Some(explicit) = std::env::var_os("VICTORY_GFX_SETTINGS").filter(|v| !v.is_empty()) {
        return PathBuf::from(explicit);
    }
    storage_dir.with_file_name("settings.ini")
}

/// Resolves the requested preset from `VICTORY_GFX_PRESET` (defaulting to [`GfxPreset::Default`]).
pub fn asked_preset() -> GfxPreset {
    let Some(raw) = std::env::var("VICTORY_GFX_PRESET").ok() else {
        return GfxPreset::Default;
    };
    match GfxPreset::parse(&raw) {
        Some(p) => p,
        None => {
            eprintln!(
                "VIctory: VICTORY_GFX_PRESET={raw}: expected default, performance, high, or ultra; using default"
            );
            GfxPreset::Default
        }
    }
}

/// Whether `F6` live hot-reload is permitted to push `ApplyWhen::Reset` fields
/// (which trigger a full renderer/alias-pool reset mid-run). Off by default for
/// safety with Streamline DLSS-FG; opt in via `VICTORY_GFX_LIVE_RESET=1`.
pub fn live_reset_allowed() -> bool {
    std::env::var_os("VICTORY_GFX_LIVE_RESET").is_some_and(|v| v == "1")
}

fn dump_stock_asked() -> bool {
    std::env::var_os("VICTORY_GFX_DUMP_STOCK").is_some_and(|v| v == "1")
}

/// Computes desired picks from `preset` overlaid with explicit entries in `file`.
fn resolve_picks(
    preset: GfxPreset,
    file: &IniFile,
) -> (Vec<Pick>, Vec<String>, Vec<String>, Vec<String>) {
    let mut picks: Vec<Pick> = vec![None; SETTINGS.len()];
    for &(key, val) in preset.overrides() {
        if let Some((idx, def)) = find_setting(key)
            && let Some(parsed) = def.parse_value(val)
        {
            picks[idx] = parsed;
        }
    }
    let mut launcher_ignored = Vec::new();
    let mut unknown = Vec::new();
    let mut bad_values = Vec::new();
    for e in file.entries() {
        if let Some((idx, def)) = find_setting(e.key) {
            match def.parse_value(e.value) {
                Some(Some(choice)) => picks[idx] = Some(choice),
                // Explicit `default` in file leaves preset value alone if a preset
                // was explicitly requested via env, OR resets to stock under Default.
                Some(None) => {
                    if preset == GfxPreset::Default {
                        picks[idx] = None;
                    }
                }
                None => {
                    bad_values.push(format!(
                        "line {}: {}={} (valid: {})",
                        e.line,
                        e.key,
                        e.value,
                        format_values(def)
                    ));
                }
            }
        } else if is_launcher_managed(e.key) {
            if !launcher_ignored
                .iter()
                .any(|k: &String| k.eq_ignore_ascii_case(e.key))
            {
                launcher_ignored.push(e.key.to_owned());
            }
        } else if !unknown.iter().any(|k: &String| k.eq_ignore_ascii_case(e.key)) {
            unknown.push(format!("line {}: {}", e.line, e.key));
        }
    }
    (picks, launcher_ignored, unknown, bad_values)
}

/// Loads `path` (creating a commented default template if missing unless inside
/// the repository), overlays `preset`, and populates runtime state.
pub fn load(path: PathBuf, preset: GfxPreset) -> LoadReport {
    let mut created_default = false;
    let mut warnings = Vec::new();
    let file = match std::fs::read_to_string(&path) {
        Ok(text) => IniFile::parse(&text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let tmpl = IniFile::default_template();
            match tmpl.save(&path) {
                Ok(()) => created_default = true,
                Err(save_err) => {
                    warnings.push(format!("could not write default {}: {save_err}", path.display()));
                }
            }
            tmpl
        }
        Err(err) => {
            warnings.push(format!("could not read {}: {err}; using defaults", path.display()));
            IniFile::parse("")
        }
    };
    for line in file.stray_lines() {
        warnings.push(format!("line {line}: not a `key = value` line, ignored"));
    }
    let (picks, launcher_managed_ignored, unknown_keys, bad_values) = resolve_picks(preset, &file);
    let active_overrides = picks.iter().filter(|p| p.is_some()).count();
    let reset_overrides = picks
        .iter()
        .zip(SETTINGS)
        .filter(|(p, s)| p.is_some() && s.when == ApplyWhen::Reset)
        .count();
    let opts = SETTINGS
        .iter()
        .zip(picks)
        .map(|(def, pick)| OptState {
            def,
            configured: pick,
            session: None,
            running: pick,
            queued: None,
            stock: None,
        })
        .collect();
    HAS_OVERRIDES.store(active_overrides > 0, Ordering::Release);
    QUEUED.store(false, Ordering::Release);
    *lock_state() = Some(RuntimeState {
        path: path.clone(),
        preset,
        opts,
        hooks: None,
        live_hooked: false,
        applied_once: false,
    });
    LoadReport {
        path,
        preset,
        created_default,
        active_overrides,
        reset_overrides,
        launcher_managed_ignored,
        unknown_keys,
        bad_values,
        warnings,
    }
}

/// Returns whether any non-default hidden graphics override is loaded.
pub fn has_active_overrides() -> bool {
    HAS_OVERRIDES.load(Ordering::Acquire)
}

/// Records that the title's settings manager hooks have been installed.
pub fn hooks_installed(hooks: &'static SettingsManagerHooks, live_hooked: bool) {
    if let Some(s) = lock_state().as_mut() {
        s.hooks = Some(hooks);
        s.live_hooked = live_hooked;
    }
}

/// Reads one field from a `0x6F8`-byte settings block.
///
/// # Safety
/// `block` must point to a readable buffer of at least [`BLOCK_SIZE`] bytes.
pub unsafe fn read_field(block: *const u8, offset: usize, kind: FieldKind) -> f64 {
    debug_assert!(offset + kind.byte_len() <= BLOCK_SIZE);
    // SAFETY: caller guarantees `block` is at least `BLOCK_SIZE` readable bytes.
    unsafe {
        let ptr = block.add(offset);
        match kind {
            FieldKind::Bool => f64::from(ptr.read()),
            FieldKind::U32 => f64::from(ptr.cast::<u32>().read_unaligned()),
            FieldKind::I32 => f64::from(ptr.cast::<i32>().read_unaligned()),
            FieldKind::F32 => f64::from(ptr.cast::<f32>().read_unaligned()),
        }
    }
}

/// Writes one field into a `0x6F8`-byte settings block.
///
/// # Safety
/// `block` must point to a writable buffer of at least [`BLOCK_SIZE`] bytes.
pub unsafe fn write_field(block: *mut u8, offset: usize, kind: FieldKind, value: f64) {
    debug_assert!(offset + kind.byte_len() <= BLOCK_SIZE);
    // SAFETY: caller guarantees `block` is at least `BLOCK_SIZE` writable bytes.
    unsafe {
        let ptr = block.add(offset);
        match kind {
            FieldKind::Bool => ptr.write(u8::from(value != 0.0)),
            FieldKind::U32 => ptr.cast::<u32>().write_unaligned(value as u32),
            FieldKind::I32 => ptr.cast::<i32>().write_unaligned(value as i32),
            FieldKind::F32 => ptr.cast::<f32>().write_unaligned(value as f32),
        }
    }
}

/// Called at the entry of `frame_settings_mgr_apply(manager, block, flag)`.
///
/// Captures the title's stock values on the first call and writes all active
/// hidden graphics overrides into `block` before the title commits it.
///
/// # Safety
/// `block` must point to the title's writable `0x6F8`-byte settings block and
/// not be accessed concurrently by another thread during the call.
pub unsafe fn applying(block: *mut u8) {
    if block.is_null() {
        return;
    }
    DIAG_APPLIES.fetch_add(1, Ordering::Relaxed);
    let mut guard = lock_state();
    let Some(s) = guard.as_mut() else {
        return;
    };
    let first = !s.applied_once;
    s.applied_once = true;
    let dump_stock = first && dump_stock_asked();
    let mut changed = Vec::new();
    for opt in &mut s.opts {
        // SAFETY: caller guarantees `block` is a valid `BLOCK_SIZE`-byte block.
        let was = unsafe { read_field(block, opt.def.offset, opt.def.kind) };
        if first || opt.stock.is_none() {
            opt.stock = Some(was);
        }
        if dump_stock {
            println!(
                "gfx stock      {} (+{:#x}) = {}",
                opt.def.key,
                opt.def.offset,
                opt.def.format_number(was)
            );
        }
        if let Some(val) = opt.active_value() {
            // SAFETY: caller guarantees `block` is writable (`BLOCK_SIZE` bytes).
            unsafe { write_field(block, opt.def.offset, opt.def.kind, val) };
            if first && (was - val).abs() >= 1e-4 {
                changed.push(format!(
                    "{}={} (stock {})",
                    opt.def.key,
                    opt.def.format_number(val),
                    opt.def.format_number(was)
                ));
            }
        }
    }
    if first {
        if changed.is_empty() {
            println!("gfx settings   first apply: stock console values preserved");
        } else {
            let preview_limit = 12;
            let shown = if changed.len() > preview_limit {
                format!(
                    "{}, ... (+{} more)",
                    changed[..preview_limit].join(", "),
                    changed.len() - preview_limit
                )
            } else {
                changed.join(", ")
            };
            println!(
                "gfx settings   first apply: {} setting(s) overridden ({shown})",
                changed.len()
            );
        }
    }
}

/// Called on `F6` hotkey (or programmatically) to re-read `settings.ini` from
/// disk and queue live updates for the next `frame_settings_mgr_needs_update`.
///
/// Returns `(queued_count, deferred_reset_count)`.
pub fn reload_from_disk() -> (usize, usize) {
    let mut guard = lock_state();
    let Some(s) = guard.as_mut() else {
        return (0, 0);
    };
    if !s.live_hooked {
        println!("gfx settings   live update hook not active; changes apply on next launch");
        return (0, 0);
    }
    let text = match std::fs::read_to_string(&s.path) {
        Ok(t) => t,
        Err(err) => {
            eprintln!("VIctory: gfx settings reload failed reading {}: {err}", s.path.display());
            return (0, 0);
        }
    };
    let file = IniFile::parse(&text);
    let (new_picks, _, _, bad) = resolve_picks(s.preset, &file);
    for b in &bad {
        eprintln!("VIctory: gfx settings reload: ignored invalid value ({b})");
    }
    let allow_reset = live_reset_allowed();
    let mut queued = 0usize;
    let mut deferred_reset = Vec::new();
    for (opt, pick) in s.opts.iter_mut().zip(new_picks) {
        opt.configured = pick;
        let pick = opt.session.or(pick);
        if opt.running == pick {
            opt.queued = None;
            continue;
        }
        if opt.def.when == ApplyWhen::Reset && !allow_reset {
            deferred_reset.push(opt.def.key);
            continue;
        }
        opt.queued = Some(pick);
        queued += 1;
    }
    if queued > 0 {
        QUEUED.store(true, Ordering::Release);
    }
    let deferred_count = deferred_reset.len();
    if queued == 0 && deferred_count == 0 {
        println!("gfx settings   live reload ({}): no changed settings", s.path.display());
    } else if deferred_count == 0 {
        println!(
            "gfx settings   live reload ({}): queued {queued} live change(s)",
            s.path.display()
        );
    } else {
        println!(
            "gfx settings   live reload ({}): queued {queued} live change(s); {deferred_count} reset-required key(s) wait for restart (set VICTORY_GFX_LIVE_RESET=1 to apply live): {}",
            s.path.display(),
            deferred_reset.join(", ")
        );
    }
    (queued, deferred_count)
}

/// Session-only photography controls. These go through the same validated
/// manager queue as F6. No file write and no dereference on the UI thread.
/// An unsupported build must never report an adjustment as accepted.
pub fn session_picture(gamma: Option<u8>, blur_percent: Option<u8>) -> bool {
    let mut guard = lock_state();
    let Some(s) = guard.as_mut().filter(|s| s.live_hooked) else { return false };
    let fields = [
        ("gamma", gamma.map(f64::from)),
        ("motion_blur_scale", blur_percent.map(|n| f64::from(n) / 100.0)),
    ];
    let mut requests = [(0, None); 2];
    for ((name, value), request) in fields.into_iter().zip(&mut requests) {
        let Some((index, def)) = find_setting(name) else { return false };
        if def.when != ApplyWhen::Now { return false; }
        let pick = if let Some(n) = value {
            let Some(i) = def.choices.iter().position(|c| (c.value - n).abs() < 1e-4) else {
                return false;
            };
            Some(i)
        } else { None };
        *request = (index, pick);
    }
    for (index, pick) in requests {
        let opt = &mut s.opts[index];
        opt.session = pick;
        let desired = pick.or(opt.configured);
        if !s.applied_once {
            opt.running = desired;
            opt.queued = None;
        } else {
            opt.queued = (opt.running != desired).then_some(desired);
            if opt.queued.is_some() { QUEUED.store(true, Ordering::Release); }
        }
    }
    true
}

/// Diagnostics counter called from `frame_settings_mgr_update`.
pub fn note_update() {
    DIAG_UPDATES.fetch_add(1, Ordering::Relaxed);
}

/// Snapshot of runtime counters `(applies, updates, live_commits)`.
pub fn counters() -> (u64, u64, u64) {
    (
        DIAG_APPLIES.load(Ordering::Relaxed),
        DIAG_UPDATES.load(Ordering::Relaxed),
        DIAG_LIVE_GIVEN.load(Ordering::Relaxed),
    )
}

/// Called at the entry of `frame_settings_mgr_needs_update(manager)`.
///
/// Fast-paths on a single `AtomicBool` load when no reload is queued. When
/// queued and the manager is idle, copies `manager + current_at`, patches the
/// queued fields, and invokes `vtable[set_slot](manager, block)`.
///
/// # Safety
/// `manager` must be the title's live settings manager instance on the thread
/// polling `frame_settings_mgr_needs_update`.
pub unsafe fn asking(manager: usize) {
    if manager == 0 || !QUEUED.load(Ordering::Acquire) {
        return;
    }
    let mut guard = lock_state();
    let Some(s) = guard.as_mut() else {
        QUEUED.store(false, Ordering::Release);
        return;
    };
    let Some(h) = s.hooks else {
        QUEUED.store(false, Ordering::Release);
        return;
    };
    // SAFETY: verified offsets inside the live settings manager.
    let busy = unsafe {
        ((manager + h.pending_flag_at) as *const u8).read() != 0
            || ((manager + h.restart_flag_at) as *const u8).read() != 0
    };
    if busy {
        return;
    }
    let mut aligned = vec![0u128; BLOCK_SIZE.div_ceil(16)];
    let block = aligned.as_mut_ptr().cast::<u8>();
    // SAFETY: copies the manager's current `BLOCK_SIZE`-byte settings block.
    unsafe {
        std::ptr::copy_nonoverlapping((manager + h.current_at) as *const u8, block, BLOCK_SIZE);
    }
    let mut applied_names = Vec::new();
    for opt in &mut s.opts {
        let Some(pick) = opt.queued.take() else {
            continue;
        };
        opt.running = pick;
        if let Some(val) = pick.map(|i| opt.def.choices[i].value).or(opt.stock) {
            // SAFETY: `block` is our owned `BLOCK_SIZE`-byte buffer.
            unsafe { write_field(block, opt.def.offset, opt.def.kind, val) };
            applied_names.push(format!("{}={}", opt.def.key, opt.def.format_number(val)));
        }
    }
    QUEUED.store(false, Ordering::Release);
    let set_slot = h.set_slot;
    drop(guard);
    if applied_names.is_empty() {
        return;
    }
    // SAFETY: invokes the manager's `frame_settings_mgr_set(manager, block) -> u8`
    // via its verified vtable slot; the callee copies `block` synchronously.
    let accepted = unsafe {
        let vtable = *(manager as *const usize);
        let set_fn: extern "system" fn(usize, usize) -> u8 =
            std::mem::transmute(*((vtable + set_slot) as *const usize));
        set_fn(manager, block as usize)
    };
    DIAG_LIVE_GIVEN.fetch_add(1, Ordering::Relaxed);
    println!(
        "gfx settings   live apply: {}{}",
        applied_names.join(", "),
        if accepted & 1 != 0 {
            ""
        } else {
            " (manager reported unchanged)"
        }
    );
    drop(aligned);
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    *lock_state() = None;
    QUEUED.store(false, Ordering::Release);
    HAS_OVERRIDES.store(false, Ordering::Release);
}
