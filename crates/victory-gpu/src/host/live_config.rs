//! Lightweight hot-reload watcher for `victory-launcher.toml` (`VICTORY_LIVE_CONFIG`).
//!
//! Polled on the presenter thread at 2 Hz (a single `std::fs::metadata` mtime
//! check; zero file reads when unchanged) and also triggered immediately on
//! `F6`. Allows toggling NVIDIA DLSS, DLSS preset, Frame Generation multiplier,
//! and HUD visibility/layout live from the launcher GUI without restarting the
//! game.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use crate::host::hud::{HudConfig, HudCpuMode, HudItems, HudPosition};
use crate::streamline::Mode;

const POLL_EVERY: Duration = Duration::from_millis(500);

/// Parsed subset of `victory-launcher.toml` that can be applied live in-game.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LiveLauncherPatch {
    pub(crate) dlss_mode: Option<String>,
    pub(crate) dlss_preset: Option<String>,
    pub(crate) framegen_mult: Option<u32>,
    pub(crate) hud: Option<HudConfig>,
}

/// Pure zero-dependency TOML line parser extracting live-applicable fields from
/// `victory-launcher.toml` so `victory-gpu` stays free of extra crate deps.
pub(crate) fn parse_live_toml(text: &str) -> LiveLauncherPatch {
    let mut patch = LiveLauncherPatch::default();
    let mut in_hud = false;
    let mut hud_seen = false;
    let mut hud_enabled: Option<bool> = None;
    let mut hud_pos: Option<HudPosition> = None;
    let mut hud_cpu: Option<HudCpuMode> = None;
    let mut hud_items = HudItems::default();

    for raw_line in text.lines() {
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let section = line[1..line.len() - 1].trim();
            in_hud = section.eq_ignore_ascii_case("hud");
            if in_hud {
                hud_seen = true;
            }
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if !in_hud {
            match key {
                "dlss_mode" => patch.dlss_mode = parse_toml_string(val),
                "dlss_preset" => patch.dlss_preset = parse_toml_string(val),
                "framegen_mult" => patch.framegen_mult = val.parse::<u32>().ok(),
                _ => {}
            }
        } else {
            match key {
                "enabled" => hud_enabled = parse_toml_bool(val),
                "position" => hud_pos = parse_toml_string(val).map(|s| HudPosition::parse(&s)),
                "cpu_mode" => hud_cpu = parse_toml_string(val).map(|s| HudCpuMode::parse(&s)),
                "show_fps" => {
                    if let Some(b) = parse_toml_bool(val) {
                        hud_items.fps = b;
                    }
                }
                "show_features" => {
                    if let Some(b) = parse_toml_bool(val) {
                        hud_items.features = b;
                    }
                }
                "show_resolution" => {
                    if let Some(b) = parse_toml_bool(val) {
                        hud_items.resolution = b;
                    }
                }
                "show_gpu" => {
                    if let Some(b) = parse_toml_bool(val) {
                        hud_items.gpu = b;
                    }
                }
                "show_memory" => {
                    if let Some(b) = parse_toml_bool(val) {
                        hud_items.memory = b;
                    }
                }
                "show_engine" => {
                    if let Some(b) = parse_toml_bool(val) {
                        hud_items.engine = b;
                    }
                }
                "show_cpu_cores" => {
                    if let Some(b) = parse_toml_bool(val) {
                        hud_items.cpu_cores = b;
                    }
                }
                _ => {}
            }
        }
    }

    if hud_seen {
        patch.hud = Some(HudConfig {
            enabled: hud_enabled.unwrap_or(true),
            position: hud_pos.unwrap_or_default(),
            cpu_mode: hud_cpu.unwrap_or_default(),
            items: hud_items,
        });
    }
    patch
}

fn strip_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (i, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_single && !in_double => return &line[..i],
            _ => {}
        }
    }
    line
}

fn parse_toml_string(val: &str) -> Option<String> {
    let bytes = val.as_bytes();
    if bytes.len() >= 2 && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"') || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'')) {
        Some(val[1..val.len() - 1].to_owned())
    } else {
        None
    }
}

fn parse_toml_bool(val: &str) -> Option<bool> {
    match val {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

struct Watcher {
    path: PathBuf,
    last_poll: Instant,
    last_mtime: Option<SystemTime>,
    last_applied: Option<LiveLauncherPatch>,
}

static WATCHER: OnceLock<Option<Mutex<Watcher>>> = OnceLock::new();
static FORCE_RELOAD: AtomicBool = AtomicBool::new(false);

fn watcher() -> Option<&'static Mutex<Watcher>> {
    WATCHER
        .get_or_init(|| {
            let raw = std::env::var_os("VICTORY_LIVE_CONFIG")?;
            let path = PathBuf::from(raw);
            if path.as_os_str().is_empty() {
                return None;
            }
            let initial_mtime = std::fs::metadata(&path).ok().and_then(|m| m.modified().ok());
            let initial_patch = std::fs::read_to_string(&path).ok().map(|s| parse_live_toml(&s));
            tracing::info!(
                path = %path.display(),
                "live config watcher armed (DLSS / FrameGen / HUD hot-apply)"
            );
            Some(Mutex::new(Watcher {
                path,
                last_poll: Instant::now(),
                last_mtime: initial_mtime,
                last_applied: initial_patch,
            }))
        })
        .as_ref()
}

/// Requests an immediate reload on the next present (e.g., from `F6`).
pub(crate) fn force_reload() {
    FORCE_RELOAD.store(true, Ordering::Release);
}

/// Polls `VICTORY_LIVE_CONFIG` at most once every 500 ms on the presenting
/// thread and applies any changed DLSS, Frame Generation, or HUD settings live.
pub(crate) fn poll() {
    let Some(lock) = watcher() else {
        return;
    };
    let forced = FORCE_RELOAD.swap(false, Ordering::AcqRel);
    let Ok(mut w) = lock.try_lock() else {
        return;
    };
    if !forced && w.last_poll.elapsed() < POLL_EVERY {
        return;
    }
    w.last_poll = Instant::now();
    let mtime = std::fs::metadata(&w.path).ok().and_then(|m| m.modified().ok());
    if !forced && mtime == w.last_mtime {
        return;
    }
    let Ok(text) = std::fs::read_to_string(&w.path) else {
        return;
    };
    w.last_mtime = mtime;
    let next = parse_live_toml(&text);
    let prev = w.last_applied.clone();
    if prev.as_ref() == Some(&next) {
        return;
    }

    // 1. Frame Generation live switch (`0` off, `2..=6` multiplier)
    if let Some(mult) = next.framegen_mult
        && prev.as_ref().and_then(|p| p.framegen_mult) != Some(mult)
    {
        crate::streamline::set_framegen(mult);
    }

    // 2. DLSS live enable/disable, mode & preset switch
    let dlss_changed = prev.as_ref().and_then(|p| p.dlss_mode.as_deref()) != next.dlss_mode.as_deref()
        || prev.as_ref().and_then(|p| p.dlss_preset.as_deref()) != next.dlss_preset.as_deref();
    if dlss_changed && let Some(mode_str) = next.dlss_mode.as_deref() {
        let norm = mode_str.trim().to_ascii_lowercase();
        let enabled = !matches!(norm.as_str(), "" | "off");
        let mode = if enabled { Mode::from_name(&norm) } else { None };
        let preset = next
            .dlss_preset
            .as_deref()
            .and_then(|p| {
                let t = p.trim();
                if t.is_empty() {
                    Some(0)
                } else {
                    crate::streamline::plan::preset(t)
                }
            });
        crate::streamline::set_dlss_live(enabled, mode, preset);
    }

    // 3. HUD live layout/items update
    if let Some(hud_cfg) = next.hud
        && prev.as_ref().and_then(|p| p.hud) != Some(hud_cfg)
    {
        crate::host::hud::apply_live_config(hud_cfg);
    }

    w.last_applied = Some(next);
}

#[cfg(test)]
#[path = "../../tests/unit/host/live_config.rs"]
mod tests;
