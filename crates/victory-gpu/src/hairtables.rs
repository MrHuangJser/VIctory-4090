//! Snapshot hair colour table uploads during command-list recording.
//!
//! Two small colour tables are updated from a CPU-written staging buffer every
//! frame via `CopyTextureRegion`. At lower frame rates or with asynchronous
//! submission, the source rows can be overwritten for the next frame before
//! deferred copies run, causing transient grey colour flashes.
//!
//! When the `hair_resolve_cs` compute pipeline runs, its first descriptor table
//! identifies the two colour table textures ([`note_with`]). Subsequent uploads
//! targeting either texture are snapshotted immediately at recording time in
//! `crate::list` instead of being deferred to submission.

use std::sync::Mutex;
use std::sync::atomic::{
    AtomicU64, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release},
};

use crate::descriptor::View;

/// Compute shader hashes for `hair_resolve_cs` variants (0 through 7).
const HAIR_RESOLVE_CS_HASHES: [&str; 8] = [
    "1c8165626a581de4",
    "0ccc14877cbec21e",
    "a83a0864ccef9b67",
    "738350c1a01b713a",
    "d240837d597ce9d1",
    "f7fecc64e2b98ed5",
    "0c0380d9ec648626",
    "54bcc8478432ba15",
];

/// Byte offsets within `hair_resolve_cs`'s root slot 0 descriptor table holding
/// the two colour table SRVs.
pub(crate) const VIEWS_AT: [u64; 2] = [31 * 32, 32 * 32];

/// Tracks the two colour table textures named by the latest `hair_resolve_cs`
/// dispatch (`0`: none recorded yet).
///
/// [`Tables::holds`] stays lock-free on the `CopyTextureRegion` recording hot
/// path, while [`Tables::note_with`] and [`Tables::forget`] synchronize via
/// `lock` + `forgets` so a thread that resolved a view right before
/// `Resource::drop` revoked it can never publish a stale address after
/// `forget()` ran.
struct Tables {
    slots: [AtomicUsize; 2],
    forgets: AtomicU64,
    lock: Mutex<()>,
}

static TABLES: Tables = Tables::new();

impl Tables {
    const fn new() -> Tables {
        Tables {
            slots: [const { AtomicUsize::new(0) }; 2],
            forgets: AtomicU64::new(0),
            lock: Mutex::new(()),
        }
    }

    #[cfg(test)]
    fn note(&self, views: [Option<View>; 2]) {
        self.note_with(|| views.clone());
    }

    /// Resolves views outside `self.lock` (avoiding lock ordering inversion
    /// with the descriptor registry) and publishes them only if no resource
    /// release interleaved between lookup and publication.
    fn note_with(&self, mut read_views: impl FnMut() -> [Option<View>; 2]) {
        for _ in 0..2 {
            let before = self.forgets.load(Acquire);
            let views = read_views();
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            if self.forgets.load(Acquire) != before {
                continue;
            }
            for (table, view) in self.slots.iter().zip(views) {
                if let Some(View::Shader(resource, _)) = view {
                    table.store(resource, Release);
                }
            }
            return;
        }
    }

    fn holds(&self, resource: usize) -> bool {
        resource != 0 && self.slots.iter().any(|t| t.load(Relaxed) == resource)
    }

    /// Clears `resource` on final release so a future allocation reusing the
    /// same address is not treated as a table until `hair_resolve_cs` names it.
    fn forget(&self, resource: usize) {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.forgets.fetch_add(1, Release);
        for table in &self.slots {
            if table.load(Relaxed) == resource {
                table.store(0, Release);
            }
        }
    }
}

/// Whether `hash` matches one of the `hair_resolve_cs` compute shader variants.
pub(crate) fn resolves(hash: &str) -> bool {
    HAIR_RESOLVE_CS_HASHES
        .iter()
        .any(|h| h.eq_ignore_ascii_case(hash))
}

/// Records the colour table views bound by `hair_resolve_cs` at [`VIEWS_AT`].
pub(crate) fn note_with(read_views: impl FnMut() -> [Option<View>; 2]) {
    TABLES.note_with(read_views);
}

/// Forgets a released texture object (`Resource::drop`).
pub(crate) fn forget(resource: usize) {
    if resource != 0 {
        TABLES.forget(resource);
    }
}

/// Returns `true` when an upload into `resource` must be snapshotted at
/// recording time rather than deferred to submission. A destination described
/// by a placed footprint is a buffer, never a colour table texture.
pub(crate) fn read_at_recording(footprint: bool, resource: usize) -> bool {
    let read = !footprint && TABLES.holds(resource);
    if read {
        static LOGGED: std::sync::Once = std::sync::Once::new();
        LOGGED.call_once(|| {
            tracing::info!("hairtables: snapshotting hair_resolve_cs colour uploads at recording");
        });
    }
    read
}

#[cfg(test)]
#[path = "../tests/unit/hairtables.rs"]
mod tests;
