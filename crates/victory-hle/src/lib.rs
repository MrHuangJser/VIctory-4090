//! Our implementation of the Xbox system API surface.
//!
//! A title imports from three kinds of DLLs, and each gets its own policy:
//!
//! | kind | examples | handled by |
//! |------|----------|------------|
//! | Windows API sets the console shares with PC | `api-ms-win-core-synch-*`, `ws2_32.dll` | host pass-through, overridden here where console behaviour differs (paths, memory) |
//! | console-only system APIs | `xgameruntime.dll`, `xmem.dll`, `d3d12_xs.dll` | implemented here, in [`modules`] |
//! | anything else | | an unimplemented-import stub from the loader |
//!
//! Resolution order for every import: an implementation in [`modules`],
//! then the host if [`HostPolicy`] allows that DLL, then `Missing`.

/// Asserts a struct's size and field offsets: the numbers a C++ probe
/// prints for the struct titles pass
/// (`sizeof`/`offsetof`).
#[cfg(test)]
macro_rules! assert_layout {
    ($t:ty, $size:expr, { $($field:ident: $offset:expr),* $(,)? }) => {{
        assert_eq!(::core::mem::size_of::<$t>(), $size, "size of {}", stringify!($t));
        $(
            assert_eq!(
                ::core::mem::offset_of!($t, $field),
                $offset,
                "{}.{}",
                stringify!($t),
                stringify!($field)
            );
        )*
    }};
}

mod host;
mod image_watch;
#[cfg(windows)]
pub use victory_gpu::frame::decline_coupled_interval;
#[cfg(all(windows, feature = "diagnostics"))]
pub use victory_gpu::frame_phase;
pub use victory_gpu::frames_begun;
#[cfg(windows)]
pub use victory_gpu::wcdemand;

pub mod awake;
pub mod modules;
#[cfg(windows)]
pub mod mousehook;
mod registry;
pub mod runtime;

pub use host::HostPolicy;
pub use registry::{HleExport, HleModule, registry};
pub use victory_gpu::console;
/// The title's acceleration-structure builder, watched for sizes answered
/// at its call (`VICTORY_BVH_SIZE_ANSWER`).
#[cfg(windows)]
pub use victory_gpu::dxr;
/// DLSS and frame generation (`VICTORY_DLSS`, `VICTORY_FRAMEGEN`).
#[cfg(windows)]
pub use victory_gpu::streamline;
/// Launcher-controlled performance HUD and its preview renderer.
#[cfg(windows)]
pub use victory_gpu::hud;
/// In-game `F6` callback seam for hot-reloading hidden graphics settings.
#[cfg(windows)]
pub use victory_gpu::on_gfx_reload;
pub use victory_gpu::save_share;
/// Lines the start adds to the notice at the top of the picture.
#[cfg(windows)]
pub use victory_gpu::start_notice;
#[cfg(windows)]
pub use victory_gpu::reserve_upload_space;
#[cfg(all(windows, feature = "diagnostics"))]
pub use victory_gpu::replay;

#[cfg(windows)]
pub use victory_gpu::pipeline::known as known_pipelines;
#[cfg(windows)]
pub use victory_gpu::heap_hooks;

use victory_loader::{ImportResolver, Provenance, Resolution};
use victory_pe::ImportSymbol;

/// Resolves a title's imports against our runtime and the host.
#[derive(Debug, Default)]
pub struct HleResolver {
    pub host: HostPolicy,
}

impl HleResolver {
    pub fn new(host: HostPolicy) -> Self {
        HleResolver { host }
    }

    /// Where an import would come from, without binding anything.
    pub fn classify(&self, dll: &str, symbol: &ImportSymbol) -> Option<Provenance> {
        match self.resolve(dll, symbol) {
            Resolution::Found { provenance, .. } => Some(provenance),
            Resolution::Missing => None,
        }
    }
}

impl ImportResolver for HleResolver {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
        // Ordinal imports look up `#n`.
        if let Some(address) = registry::lookup(dll, &symbol.to_string()) {
            return Resolution::Found {
                address,
                provenance: Provenance::Hle,
            };
        }
        match self.host.resolve(dll, symbol) {
            Some(address) => Resolution::Found {
                address,
                provenance: Provenance::Host,
            },
            None => Resolution::Missing,
        }
    }
}

// The registry is code-only, so the "Missing" outcome can be checked on any
// host; host pass-through itself needs Windows.
#[cfg(test)]
#[path = "../tests/unit/lib.rs"]
mod tests;
