//! `VICTORY_HW_RT_CHECK=1` live BLAS tombstone / use-after-free detector
//! extracted from `hwrt.rs`.

use super::*;
use std::collections::VecDeque;

/// Why a BLAS left the map ([`HostAs::let_go`]).
pub(super) const IDLE: u8 = 1;
pub(super) const TITLE: u8 = 2;
pub(super) const REPLACED: u8 = 3;
pub(super) const STALE: u8 = 4;
pub(super) const NEXT_BUILD: u8 = 5;
const REASONS: [&str; 6] = [
    "otherwise",
    "idle, let go by the sweep",
    "the title released its buffer",
    "outgrown or changed, replaced by a new one",
    "held for a TLAS neither built nor traced for 60 s, evicted with it",
    "idle, held by the list of its TLAS's next build",
];
/// Readback slots in flight with the check on (every build is copied back).
pub(super) const SLOTS: usize = 160;
/// Builds of a TLAS remembered.
const BUILDS: usize = 24;
/// TLAS addresses remembered.
const TLASES: usize = 256;
/// How long a tombstone is kept.
const TOMB_US: u64 = 180_000_000;

struct Tomb {
    at_us: u64,
    /// When a new structure got the same address (0: none yet).
    reused_us: u64,
    console_va: u64,
    size: u64,
    reason: u8,
}

struct Build {
    at_us: u64,
    /// The last bind for tracing while this was the TLAS's newest build.
    traced_us: u64,
    /// The host BLAS addresses the card was given (sorted), once copied back.
    named: Option<Vec<u64>>,
    /// Addresses already reported for this build.
    said: Vec<u64>,
    /// Superseded by a newer build: `traced_us` is final.
    done: bool,
}

#[derive(Default)]
struct State {
    tombs: HashMap<u64, Tomb>,
    tlas: HashMap<u64, VecDeque<Build>>,
    builds: u64,
    checked: u64,
    unsampled: u64,
    /// Named after being let go, by reason.
    named_gone: [u64; 6],
    /// Traced after being let go, by reason, and the longest lag of each (us).
    traced_gone: [u64; 6],
    worst_lag_us: [u64; 6],
    said: u64,
    last_prune_us: u64,
    last_summary_us: u64,
}

fn state() -> std::sync::MutexGuard<'static, State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| {
        tracing::info!(
            "hwrt check (VICTORY_HW_RT_CHECK=1): every TLAS build's BLAS addresses are copied back and checked against the BLAS let go"
        );
        Mutex::new(State::default())
    })
    .lock()
    .unwrap_or_else(|e| e.into_inner())
}

/// A BLAS's last holder let it go.
pub(super) fn buried(gpu_va: u64, console_va: u64, size: u64, reason: u8) {
    let now = crate::host::now_us();
    let mut s = state();
    s.tombs.insert(gpu_va, Tomb { at_us: now, reused_us: 0, console_va, size, reason: reason.min(5) });
    if now.saturating_sub(s.last_prune_us) > 5_000_000 {
        s.last_prune_us = now;
        s.tombs.retain(|_, t| now.saturating_sub(t.at_us) < TOMB_US);
    }
}

/// A new structure at `gpu_va`: a tombstone there is of an earlier one.
pub(super) fn reborn(gpu_va: u64) {
    let now = crate::host::now_us();
    if let Some(t) = state().tombs.get_mut(&gpu_va)
        && t.reused_us == 0
    {
        t.reused_us = now;
    }
}

/// A build of a TLAS readback slots were all busy for, or whose copy had not
/// landed when it was read: not checked.
pub(super) fn unsampled() {
    state().unsampled += 1;
}

/// A build of `tlas` is recorded at `at_us`; `traced_us`: its host
/// structure's last bind for tracing, which closes the build before.
pub(super) fn built(tlas: u64, at_us: u64, traced_us: u64) {
    let mut s = state();
    s.builds += 1;
    if !s.tlas.contains_key(&tlas) && s.tlas.len() >= TLASES {
        let oldest = s.tlas.iter().min_by_key(|(_, b)| b.back().map_or(0, |b| b.at_us)).map(|(&va, _)| va);
        if let Some(va) = oldest {
            s.tlas.remove(&va);
        }
    }
    let mut builds = s.tlas.remove(&tlas).unwrap_or_default();
    if let Some(prev) = builds.back_mut() {
        prev.traced_us = prev.traced_us.max(traced_us);
        prev.done = true;
        evaluate(&mut s, tlas, prev);
    }
    if builds.len() >= BUILDS {
        builds.pop_front();
    }
    builds.push_back(Build { at_us, traced_us: 0, named: None, said: Vec::new(), done: false });
    s.tlas.insert(tlas, builds);
}

/// The host BLAS addresses the build of `tlas` at `at_us` gave the card.
pub(super) fn named(tlas: u64, at_us: u64, mut host: Vec<u64>) {
    host.sort_unstable();
    host.dedup();
    let mut s = state();
    s.checked += 1;
    let Some(mut builds) = s.tlas.remove(&tlas) else { return };
    if let Some(b) = builds.iter_mut().find(|b| b.at_us == at_us) {
        b.named = Some(host);
        evaluate(&mut s, tlas, b);
    }
    s.tlas.insert(tlas, builds);
}

/// Once a second: each TLAS's last bind for tracing, for its newest build.
pub(super) fn traced(stamps: &[(u64, u64)]) {
    let mut s = state();
    for &(tlas, traced_us) in stamps {
        let Some(mut builds) = s.tlas.remove(&tlas) else { continue };
        if let Some(b) = builds.back_mut()
            && traced_us > b.at_us
        {
            b.traced_us = b.traced_us.max(traced_us);
            evaluate(&mut s, tlas, b);
        }
        s.tlas.insert(tlas, builds);
    }
}

fn evaluate(s: &mut State, tlas: u64, b: &mut Build) {
    let Some(named) = &b.named else { return };
    for &va in named {
        if b.said.contains(&va) {
            continue;
        }
        let Some(t) = s.tombs.get(&va) else { continue };
        // A new structure took the address after it was let go: a build after
        // that was given the new one (the table is filled at submission, after
        // the build is recorded, so a build recorded before it may have been too).
        if t.reused_us != 0 && (t.at_us < b.at_us || t.reused_us <= b.at_us) {
            continue;
        }
        let why = usize::from(t.reason);
        let (kind, lag_us) = if t.at_us < b.at_us {
            s.named_gone[why] += 1;
            ("a TLAS build named a BLAS let go before the build was recorded", b.at_us - t.at_us)
        } else if b.traced_us > t.at_us {
            s.traced_gone[why] += 1;
            let lag = b.traced_us - t.at_us;
            s.worst_lag_us[why] = s.worst_lag_us[why].max(lag);
            ("a TLAS was bound for tracing after a BLAS its build named was let go", lag)
        } else {
            continue;
        };
        b.said.push(va);
        s.said += 1;
        if s.said <= 40 || s.said.is_power_of_two() {
            tracing::error!(
                times = s.said,
                tlas = format_args!("{tlas:#x}"),
                blas = format_args!("{:#x}", t.console_va),
                host_va = format_args!("{va:#x}"),
                size = t.size,
                why = REASONS[why],
                reused = t.reused_us != 0,
                lag_ms = lag_us as f64 / 1000.0,
                build_ago_ms = crate::host::now_us().saturating_sub(b.at_us) as f64 / 1000.0,
                superseded = b.done,
                "hwrt check: {kind}"
            );
        }
    }
}

/// The counts so far, one line.
pub(super) fn summary() -> String {
    let s = state();
    let by = |counts: &[u64; 6], lags: Option<&[u64; 6]>| {
        let parts: Vec<String> = (0..6)
            .filter(|&i| counts[i] > 0)
            .map(|i| match lags {
                Some(l) => format!("{} {} (longest lag {:.1} ms)", counts[i], REASONS[i], l[i] as f64 / 1000.0),
                None => format!("{} {}", counts[i], REASONS[i]),
            })
            .collect();
        if parts.is_empty() { "none".to_owned() } else { parts.join(", ") }
    };
    format!(
        "hwrt check: {} TLAS builds, {} checked, {} not checked (no slot or the copy had not landed); {} BLAS let go remembered; named after being let go: {}; traced after being let go: {}",
        s.builds,
        s.checked,
        s.unsampled,
        s.tombs.len(),
        by(&s.named_gone, None),
        by(&s.traced_gone, Some(&s.worst_lag_us)),
    )
}

/// The summary in the log every 10 s (from the sweep, once a second).
pub(super) fn summary_now_and_then() {
    let now = crate::host::now_us();
    {
        let mut s = state();
        if now.saturating_sub(s.last_summary_us) < 10_000_000 {
            return;
        }
        s.last_summary_us = now;
    }
    tracing::info!("{}", summary());
}
