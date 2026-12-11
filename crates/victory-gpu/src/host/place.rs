//! The title's buffer copies, done on the card at their place in the list
//! (`VICTORY_COPIES_IN_PLACE`, on by default; `0`: all at submission, on the
//! CPU, as before).
//!
//! A buffer copy was done in title memory when its list was submitted, before
//! any draw of the submission ran, and the host copies refreshed after it.
//! That is another order than the list's: draws ahead of the copy read what
//! it put; of two copies to the same bytes with a draw behind each, both
//! draws read the second; a source that a dispatch of the same submission
//! writes first was read as it was before it; and a destination the
//! submissions in the air still read changed under them (where its host copy
//! has one side only, `crate::shadow::card_all`).
//!
//! Now the list copies, in the destination's host copy: out of the source's
//! host copy where shaders write that one, else out of upload memory of the
//! list that takes the source's bytes when the list is submitted (a source
//! shaders never wrote is the title's CPU's, or a copy's put there earlier in
//! the submission). What is written there is a shader's write from then on:
//! the bytes are declared, and what the card made of them is put into title
//! memory before the title is told of the submission.
//!
//! Title memory takes the copy at submission as well, as it did: fills of
//! upload memory, textures and host copies that lie over the same bytes read
//! it there. The reference of the destination's host copy takes the same
//! bytes ([`Shadow::placed_copy`]), so what the landing finds is what the card
//! made of them afterwards (a counter copied to zero and counted up; a source
//! that a shader wrote in between), and nothing is sent up over it. Where
//! flights in the air may write the source or the destination this is left to
//! the landing: what they wrote is not in title memory yet, and what they
//! will put there must not stand over this copy's bytes. If a step of the
//! submission reads the destination on the CPU, it waits for them instead
//! ([`Placed::waits`]).
//!
//! Copies to memory that has no host copy yet are done as before: nothing on
//! the card has read or written it. So are those of more than 8 MiB out of
//! memory shaders do not write (streaming). With `VICTORY_BVH_SIZE_COPY=1`,
//! a small one out of the ray-tracing builder's compacted sizes is done when
//! its list has run instead ([`late_size_copy`]).

use super::*;
use crate::shadow::Shadow;

/// The most bytes copied out of memory shaders do not write.
const MOST: usize = 8 << 20;

/// Since the last frame-rate line: copies at their place, their bytes, those
/// out of a host copy, and texture copies out of one.
pub(super) static STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Constants read on the card directly from a placed copy's host copy.
pub(super) static CONSTANTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Sub-mode bitflags for `VICTORY_NARROW_BARRIERS` (off by default).
///
/// Accepts `1`/`all`/`on`/`true` to enable all paths, `0`/`off`/`false`/`none`
/// (or empty/unset) to disable, or a comma-separated combination of
/// `place`, `groups`, `legacy`, and `sync` to isolate individual paths.
const NARROW_PLACE: u8 = 1 << 0;
const NARROW_GROUPS: u8 = 1 << 1;
const NARROW_LEGACY: u8 = 1 << 2;
const NARROW_SYNC: u8 = 1 << 3;
const NARROW_ALL: u8 = NARROW_PLACE | NARROW_GROUPS | NARROW_LEGACY | NARROW_SYNC;

fn parse_narrow_barriers(raw: Option<&str>) -> u8 {
    let Some(raw) = raw else {
        return 0;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("0")
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("none")
    {
        return 0;
    }
    if trimmed == "1"
        || trimmed.eq_ignore_ascii_case("all")
        || trimmed.eq_ignore_ascii_case("on")
        || trimmed.eq_ignore_ascii_case("true")
    {
        return NARROW_ALL;
    }
    let mut mask = 0u8;
    for token in trimmed.split([',', '+']) {
        match token.trim().to_ascii_lowercase().as_str() {
            "place" => mask |= NARROW_PLACE,
            "groups" => mask |= NARROW_GROUPS,
            "legacy" => mask |= NARROW_LEGACY,
            "sync" => mask |= NARROW_SYNC,
            "all" | "1" => mask |= NARROW_ALL,
            _ => {}
        }
    }
    mask
}

/// Active sub-mode bitmask for `VICTORY_NARROW_BARRIERS` (all sub-modes active
/// by default in production; set `VICTORY_NARROW_BARRIERS=0` to disable).
pub(crate) fn narrow_mask() -> u8 {
    static MASK: OnceLock<u8> = OnceLock::new();
    *MASK.get_or_init(|| match std::env::var("VICTORY_NARROW_BARRIERS").ok() {
        Some(raw) => parse_narrow_barriers(Some(&raw)),
        None => {
            if cfg!(test) {
                0
            } else {
                NARROW_ALL
            }
        }
    })
}

/// Whether placed-copy barriers in `place.rs` are narrowed (`place` sub-mode).
pub(crate) fn narrow_place() -> bool {
    narrow_mask() & NARROW_PLACE != 0
}

/// Whether enhanced `Barrier()` groups in `list.rs`/`list/thin.rs` are narrowed (`groups` sub-mode).
pub(crate) fn narrow_groups() -> bool {
    narrow_mask() & NARROW_GROUPS != 0
}

/// Whether legacy buffer `ResourceBarrier` calls in `list.rs` are narrowed (`legacy` sub-mode).
pub(crate) fn narrow_legacy() -> bool {
    narrow_mask() & NARROW_LEGACY != 0
}

/// Whether console pipeline `sync()` calls in `list.rs` are narrowed (`sync` sub-mode).
pub(crate) fn narrow_sync() -> bool {
    narrow_mask() & NARROW_SYNC != 0
}

/// Whether per-texture enhanced `Barrier()` entries are converted to per-texture
/// host transitions instead of fabricating global barriers (`VICTORY_NARROW_TEX`,
/// on by default; `0` restores `ScopedGlobal` for all non-UAV texture barriers).
pub(crate) fn narrow_tex() -> bool {
    crate::toggled!("VICTORY_NARROW_TEX")
}

/// Whether narrowed enhanced `Barrier()` calls preserve exact `D3D12_BARRIER_ACCESS`
/// bits instead of forcing `D3D12_BARRIER_ACCESS_COMMON` (`VICTORY_NARROW_ACCESS`,
/// on by default; `0` restores `COMMON`).
pub(crate) fn narrow_access() -> bool {
    crate::toggled!("VICTORY_NARROW_ACCESS")
}

/// Whether `card_steps::record` and `cross::record_into` emit 100% Enhanced
/// `ID3D12GraphicsCommandList7::Barrier` groups instead of mixing legacy
/// `ResourceBarrier` transitions into the same command list (`VICTORY_PURE_ENHANCED`,
/// on by default; `0` restores the legacy transitions).
pub(crate) fn pure_enhanced() -> bool {
    crate::toggled!("VICTORY_PURE_ENHANCED")
}

/// Since the last frame-rate line (when `VICTORY_NARROW_BARRIERS` is enabled):
/// `[0]` place buffer barriers narrowed,
/// `[1..4]` enhanced barrier groups (skipped, narrowed, global fallback),
/// `[4..7]` legacy buffer barriers (skipped, narrowed, global fallback),
/// `[7..9]` pipeline syncs (skipped, global).
pub(crate) static NARROW_STATS: [std::sync::atomic::AtomicU64; 9] = [const { std::sync::atomic::AtomicU64::new(0) }; 9];

/// Detailed breakdown of narrowed `Barrier()` groups when `VICTORY_BARRIER_STATS=1`:
/// `[0]` title global, `[1]` tex non-UAV write -> narrowed/global, `[2]` tex UAV<->other -> narrowed/global,
/// `[3]` tex NO_ACCESS/COMMON -> ScopedGlobal, `[4]` tex UavOnly, `[5]` buffer,
/// `[6]` emitted global barriers, `[7]` emitted buffer barriers, `[8]` emitted legacy tex UAV barriers,
/// `[9]` emitted barriers with `SYNC_ALL`, `[10]` emitted per-texture transitions, `[11]` skipped already-in-state tex transitions.
pub(crate) static NARROW_DETAIL: [std::sync::atomic::AtomicU64; 12] = [const { std::sync::atomic::AtomicU64::new(0) }; 12];

pub(super) fn log_narrow(frames: f64) {
    let mask = narrow_mask();
    if mask == 0 {
        return;
    }
    let s: Vec<f64> = NARROW_STATS.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "narrow barriers per frame (VICTORY_NARROW_BARRIERS mask={mask:#x}): place {:.1} narrowed; groups {:.1} skipped, {:.1} narrowed, {:.1} global; \
         legacy_buf {:.1} skipped, {:.1} narrowed, {:.1} global; sync {:.1} skipped, {:.1} global",
        s[0],
        s[1],
        s[2],
        s[3],
        s[4],
        s[5],
        s[6],
        s[7],
        s[8],
    );
    if crate::barstat::on() {
        let d: Vec<f64> = NARROW_DETAIL.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        tracing::info!(
            "narrow_detail/f: in[glob={:.1} tex_nonuav_w={:.1} tex_uav_srv={:.1} tex_noacc={:.1} tex_uav={:.1} buf={:.1}] \
             out[glob={:.1} buf={:.1} leg_tex_uav={:.1} tex_tr={:.1} tex_same={:.1} sync_all={:.1}]",
            d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7], d[8], d[10], d[11], d[9],
        );
    }
}

/// Buffer-only Enhanced Barrier sync masks: shadow buffers are never render
/// targets or depth stencils, so avoiding `D3D12_BARRIER_SYNC_ALL` keeps
/// ROP/RTV/DSV pipelines running across buffer copies, uploads, and barriers.
/// Excludes `CLEAR_UNORDERED_ACCESS_VIEW` and `COPY_RAYTRACING_ACCELERATION_STRUCTURE`
/// which D3D12 forbids pairing with `D3D12_BARRIER_ACCESS_COMMON` on buffer barriers.
pub(crate) const BUF_SYNC_ALL: D3D12_BARRIER_SYNC = D3D12_BARRIER_SYNC(
    D3D12_BARRIER_SYNC_ALL_SHADING.0
        | D3D12_BARRIER_SYNC_COPY.0
        | D3D12_BARRIER_SYNC_EXECUTE_INDIRECT.0
        | D3D12_BARRIER_SYNC_INDEX_INPUT.0
        | D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE.0
        | D3D12_BARRIER_SYNC_EMIT_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO.0,
);

/// Buffer-only sync mask covering stages that can write a shadow buffer.
pub(crate) const BUF_SYNC_WRITERS: D3D12_BARRIER_SYNC = D3D12_BARRIER_SYNC(
    D3D12_BARRIER_SYNC_ALL_SHADING.0
        | D3D12_BARRIER_SYNC_COPY.0
        | D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE.0,
);

/// Compute-queue-safe equivalents of [`BUF_SYNC_ALL`] and [`BUF_SYNC_WRITERS`]
/// (strips `ALL_SHADING` and `INDEX_INPUT`, which are illegal on
/// `D3D12_COMMAND_LIST_TYPE_COMPUTE`).
pub(crate) const BUF_SYNC_COMPUTE_ALL: D3D12_BARRIER_SYNC = D3D12_BARRIER_SYNC(
    D3D12_BARRIER_SYNC_COMPUTE_SHADING.0
        | D3D12_BARRIER_SYNC_COPY.0
        | D3D12_BARRIER_SYNC_EXECUTE_INDIRECT.0
        | D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE.0
        | D3D12_BARRIER_SYNC_EMIT_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO.0,
);
pub(crate) const BUF_SYNC_COMPUTE_WRITERS: D3D12_BARRIER_SYNC = D3D12_BARRIER_SYNC(
    D3D12_BARRIER_SYNC_COMPUTE_SHADING.0
        | D3D12_BARRIER_SYNC_COPY.0
        | D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE.0,
);

/// Whether the host D3D12 device supports Enhanced Barriers (`Options12`).
pub(crate) fn enhanced_barriers(host: &Host) -> bool {
    static ENHANCED: OnceLock<bool> = OnceLock::new();
    *ENHANCED.get_or_init(|| {
        let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        // SAFETY: a feature structure of its size.
        let known = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS12,
                (&raw mut o).cast(),
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
            )
        };
        known.is_ok() && o.EnhancedBarriersSupported.as_bool()
    })
}

/// Emits enhanced buffer barriers scoped only to `barriers`.
///
/// # Safety
/// `list` is open; every resource inside `barriers` is live for the list's run.
unsafe fn buffer_barriers(list: &ID3D12GraphicsCommandList, barriers: &[D3D12_BUFFER_BARRIER]) -> bool {
    let Ok(list7) = list.cast::<ID3D12GraphicsCommandList7>() else {
        return false;
    };
    let group = [D3D12_BARRIER_GROUP {
        Type: D3D12_BARRIER_TYPE_BUFFER,
        NumBarriers: barriers.len() as u32,
        Anonymous: D3D12_BARRIER_GROUP_0 {
            pBufferBarriers: barriers.as_ptr(),
        },
    }];
    // SAFETY: caller guarantees open list and live buffer resources.
    unsafe { list7.Barrier(&group) };
    NARROW_STATS[0].fetch_add(barriers.len() as u64, Ordering::Relaxed);
    true
}

/// Builds a non-owning `D3D12_BUFFER_BARRIER` borrowing `resource` without COM
/// `AddRef`/`Release` traffic.
///
/// # Safety
/// `resource` must remain live until every `list7.Barrier` call referencing the
/// returned descriptor returns (and the returned `D3D12_BUFFER_BARRIER` must
/// never have its `ManuallyDrop<Option<ID3D12Resource>>` field manually dropped).
#[inline]
pub(crate) unsafe fn borrowed_buf_barrier(
    resource: &ID3D12Resource,
    sync_before: D3D12_BARRIER_SYNC,
    sync_after: D3D12_BARRIER_SYNC,
    access_before: D3D12_BARRIER_ACCESS,
    access_after: D3D12_BARRIER_ACCESS,
) -> D3D12_BUFFER_BARRIER {
    const _: () = assert!(
        size_of::<ID3D12Resource>() == size_of::<std::mem::ManuallyDrop<Option<ID3D12Resource>>>()
    );
    D3D12_BUFFER_BARRIER {
        SyncBefore: sync_before,
        SyncAfter: sync_after,
        AccessBefore: access_before,
        AccessAfter: access_after,
        // SAFETY: non-owning pointer copy into `ManuallyDrop`; caller keeps `resource` live.
        pResource: unsafe { std::mem::transmute_copy(resource) },
        Offset: 0,
        Size: u64::MAX,
    }
}

/// Emits one Enhanced `D3D12_BARRIER_TYPE_BUFFER` group on `list7` and updates
/// `barstat` counters. No-op when `barriers` is empty.
///
/// # Safety
/// `list7` is open and every resource referenced by `barriers` is live for the
/// duration of the command list.
#[inline]
pub(crate) unsafe fn emit_buf_barriers(
    list7: &ID3D12GraphicsCommandList7,
    barriers: &[D3D12_BUFFER_BARRIER],
) {
    if barriers.is_empty() {
        return;
    }
    crate::barstat::enhanced(0, barriers.len(), 0);
    let group = [D3D12_BARRIER_GROUP {
        Type: D3D12_BARRIER_TYPE_BUFFER,
        NumBarriers: barriers.len() as u32,
        Anonymous: D3D12_BARRIER_GROUP_0 {
            pBufferBarriers: barriers.as_ptr(),
        },
    }];
    // SAFETY: caller guarantees open list and live resources.
    unsafe { list7.Barrier(&group) };
}

fn buf_barrier(
    resource: &ID3D12Resource,
    sync_before: D3D12_BARRIER_SYNC,
    sync_after: D3D12_BARRIER_SYNC,
    access_before: D3D12_BARRIER_ACCESS,
    access_after: D3D12_BARRIER_ACCESS,
) -> D3D12_BUFFER_BARRIER {
    D3D12_BUFFER_BARRIER {
        SyncBefore: sync_before,
        SyncAfter: sync_after,
        AccessBefore: access_before,
        AccessAfter: access_after,
        pResource: std::mem::ManuallyDrop::new(Some(resource.clone())),
        Offset: 0,
        Size: u64::MAX,
    }
}

/// Releases the cloned COM pointers held inside `ManuallyDrop` entries of `barriers`.
fn drop_buf_barriers(barriers: &mut [D3D12_BUFFER_BARRIER]) {
    for b in barriers {
        // SAFETY: each entry was created with `ManuallyDrop::new(Some(resource.clone()))` once.
        unsafe { std::mem::ManuallyDrop::drop(&mut b.pResource) };
    }
}

/// What the CPU does at submission for a copy at its place in a list.
pub(super) struct Placed {
    pub(super) dst: usize,
    pub(super) src: usize,
    pub(super) len: usize,
    /// The destination's host copy.
    pub(super) shadow: std::sync::Arc<Shadow>,
    /// Upload memory the list copies from, to be given the source's bytes.
    from: Option<usize>,
}

impl Placed {
    /// Whether flights that write `written` are waited for.
    pub(super) fn waits(&self, written: &[(usize, usize)]) -> Waits {
        let source = touches(written, self.src, self.src + self.len);
        if source && self.from.is_some() {
            return Waits::Yes;
        }
        match source || touches(written, self.dst, self.dst + self.len) {
            true => Waits::ForReaders,
            false => Waits::No,
        }
    }

    /// At submission, in the order of the steps: the list's upload memory
    /// takes the source's bytes and, if `free` (no flight in the air may write
    /// source or destination), title memory at the destination does. Gives
    /// the bytes if title memory holds them.
    pub(super) fn prepare(&self, free: bool) -> Option<Vec<u8>> {
        if !free {
            if let Some(to) = self.from {
                // Direct fault-safe copy into upload memory (zero intermediate
                // `Vec` allocation or double memcpy; sparse holes are zeroed by
                // `read_sparse` / `read_pieces`).
                copy_mapped(to as *mut u8, self.src as *const u8, self.len, false);
            }
            return None;
        }
        let mut bytes = vec![0u8; self.len];
        // (What is not there reads as zeros, as any copy's source.)
        copy_mapped(bytes.as_mut_ptr(), self.src as *const u8, self.len, false);
        if let Some(to) = self.from {
            // SAFETY: the list's own upload memory of that many bytes.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), to as *mut u8, self.len) };
        }
        let whole = super::mapped_io::copy_mapped_whole(self.dst as *mut u8, bytes.as_ptr(), self.len, true);
        crate::watch::wrote(self.dst, self.len);
        if whole {
            return Some(bytes);
        }
        // Title memory that is not all there was left alone.
        let mut there = vec![0u8; self.len];
        (read_into(self.dst as *const u8, &mut there) && there == bytes).then_some(bytes)
    }
}

/// Whether a copy waits for flights before its submission is prepared: not;
/// yes, as it takes a source on the CPU that they may write; or only if
/// another step of the submission reads its destination on the CPU.
pub(super) enum Waits {
    No,
    ForReaders,
    Yes,
}

/// Whether a step of `runs` reads one of `ranges` on the CPU.
pub(super) fn read_by(runs: &[&HostList], mut ranges: Vec<(usize, usize)>) -> bool {
    join_ranges(&mut ranges, []);
    runs.iter().any(|list| {
        list.deferred().copies.iter().any(|step| match step {
            &Step::Copy(_, src, len) => touches(&ranges, src, src + len),
            &Step::Fill(_, src, len, _) => touches(&ranges, src, src + len),
            Step::Texture(staging) => {
                let (at, len) = staging.memory();
                touches(&ranges, at, at + len)
            }
            &Step::Plane((at, len), _) => touches(&ranges, at, at.saturating_add(len)),
            Step::Host(_, (from, to)) => touches(&ranges, *from, *to),
            Step::Placed(p) => p.from.is_some() && touches(&ranges, p.src, p.src + p.len),
            _ => false,
        })
    })
}

/// Everything recorded so far is done, and seen, before what follows.
///
/// # Safety
/// An open list.
unsafe fn wait_for_all(host: &Host, list: &ID3D12GraphicsCommandList) {
    let enhanced = enhanced_barriers(host);
    // SAFETY: the caller's.
    unsafe {
        if enhanced && let Ok(list) = list.cast::<ID3D12GraphicsCommandList7>() {
            let all = [D3D12_GLOBAL_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_ALL,
                SyncAfter: D3D12_BARRIER_SYNC_ALL,
                AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
            }];
            crate::barstat::enhanced(1, 0, 0);
            list.Barrier(&[D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_GLOBAL,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pGlobalBarriers: all.as_ptr(),
                },
            }]);
            return;
        }
        let alias = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                    pResourceBefore: std::mem::ManuallyDrop::new(None),
                    pResourceAfter: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        let uav = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        crate::barstat::rb(list, &[alias, uav]);
    }
}

/// The host copy of `[src, src + len)` if shaders write it: what it holds at
/// a place in a list is not what title memory holds at submission.
fn shaders_own(src: usize, len: usize) -> Option<std::sync::Arc<Shadow>> {
    crate::shadow::peek(src as u64, len as u64).filter(|s| owned(s.written(), s.in_place(), s.stores_kept(), by_address_sources()))
}

/// `VICTORY_BVH_SIZE_COPY=1` (off unless asked for): a source that shaders
/// store in by address without declaring it (the ray-tracing structure
/// builder's compacted sizes, which the title copies from where the builder
/// put them to its own structures in the same list) is copied out of its host
/// copy on the card at the copy's place, as a declared one is. Off, such a
/// source counts as the title's CPU's, and the copy takes the bytes title
/// memory has at submission: the sizes from before the builder stored them.
pub(crate) fn by_address_sources() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_SIZE_COPY").is_some_and(|v| v == "1"))
}

/// Whether a source's host copy is the shaders' ([`shaders_own`]): written by
/// declared shader writes, or (`by_address`, [`by_address_sources`]) stored in
/// by address; never one that is title memory itself. Pure, for testing.
fn owned(written: bool, in_place: bool, stores_kept: bool, by_address: bool) -> bool {
    !in_place && (written || (by_address && stores_kept))
}

/// With [`by_address_sources`]: a copy of at most this many bytes out of a
/// buffer the builder stores in by address, into memory without a host copy,
/// goes behind the list ([`late_size_copy`]).
const LATE_MOST: usize = 64;

/// `VICTORY_BVH_SIZE_COPY=1`: whether a copy that cannot be placed is one of
/// the builder's sizes into memory the card does not hold (the title's own
/// objects, which its CPU reads): then it is done when the list has run, as a
/// bottom-of-pipe write, from title memory, which by then has what the card
/// stored. Otherwise it stays at submission.
pub(crate) fn late_size_copy(dst: usize, src: usize, len: usize) -> bool {
    if !by_address_sources() || len > LATE_MOST {
        return false;
    }
    let dst_copy = crate::shadow::peek(dst as u64, len as u64).is_some_and(|s| !s.in_place());
    let source = crate::shadow::peek(src as u64, len as u64).map(|s| (s.written(), s.in_place(), s.stores_kept()));
    late(true, len, dst_copy, source, || crate::memory::in_size_pages(src as u64, len as u64))
}

/// [`late_size_copy`] of what was found: the switch, the length, whether the
/// destination has a host copy (not in place), the source's host copy
/// (written, in place, stores kept) if it has one, and whether its range lies
/// in the builder's size pages. Pure, for testing.
fn late(on: bool, len: usize, dst_copy: bool, source: Option<(bool, bool, bool)>, in_size_pages: impl FnOnce() -> bool) -> bool {
    if !on || len > LATE_MOST || dst_copy {
        return false;
    }
    match source {
        // (A size the builder stored there comes back with the landing of its
        // list: `crate::memory::small` declares it.)
        None => in_size_pages(),
        Some((written, in_place, kept)) => owned(written, in_place, kept, true),
    }
}

impl HostList {
    /// Copies `len` bytes of title memory at `src` to `dst`, at this place of
    /// the list (see the file). `false` if it is to be done at submission.
    pub(crate) fn place_copy(&self, dst: usize, src: usize, len: usize) -> bool {
        let Some(host) = host() else {
            return false;
        };
        let Some(to) = crate::shadow::peek(dst as u64, len as u64).filter(|s| !s.in_place()) else {
            return false;
        };
        let own = shaders_own(src, len);
        let scratch = match &own {
            Some(_) => None,
            None if len <= MOST => match self.scratch_at(len as u64) {
                Some(scratch) => Some(scratch),
                None => return false,
            },
            None => return false,
        };
        let at = to.offset(dst as u64);
        // What the title's CPU wrote around and under it so far goes first.
        to.refresh(self, dst as u64, len as u64);
        let narrow = narrow_place() && enhanced_barriers(host);
        // Buffer-only sync masks: shadow buffers are never render targets or
        // depth stencils, so avoiding `SYNC_ALL` keeps ROP/depth pipelines
        // running across the ~110 placed buffer copies per frame. Use
        // `ACCESS_COMMON` for the multi-use buffer side (combining multiple
        // write bits on a single `D3D12_BUFFER_BARRIER` is invalid per D3D12).
        let exact_acc = narrow_access();
        let pre_sync = if exact_acc {
            if self.is_compute { BUF_SYNC_COMPUTE_ALL } else { BUF_SYNC_ALL }
        } else {
            D3D12_BARRIER_SYNC_ALL
        };
        let pre_src_sync = if exact_acc {
            if self.is_compute { BUF_SYNC_COMPUTE_WRITERS } else { BUF_SYNC_WRITERS }
        } else {
            D3D12_BARRIER_SYNC_ALL
        };
        // SAFETY (both): an open list; live buffers (the list holds the
        // copies and its scratch memory), ranges inside them.
        if narrow {
            let mut pre = Vec::with_capacity(2);
            if let Some(from) = &own {
                if from.buffer.as_raw() == to.buffer.as_raw() {
                    pre.push(buf_barrier(
                        &to.buffer,
                        pre_sync,
                        D3D12_BARRIER_SYNC_COPY,
                        D3D12_BARRIER_ACCESS_COMMON,
                        D3D12_BARRIER_ACCESS_COPY_SOURCE,
                    ));
                } else {
                    pre.push(buf_barrier(
                        &from.buffer,
                        pre_src_sync,
                        D3D12_BARRIER_SYNC_COPY,
                        D3D12_BARRIER_ACCESS_COMMON,
                        D3D12_BARRIER_ACCESS_COPY_SOURCE,
                    ));
                    pre.push(buf_barrier(
                        &to.buffer,
                        pre_sync,
                        D3D12_BARRIER_SYNC_COPY,
                        D3D12_BARRIER_ACCESS_COMMON,
                        D3D12_BARRIER_ACCESS_COPY_DEST,
                    ));
                }
            } else {
                pre.push(buf_barrier(
                    &to.buffer,
                    pre_sync,
                    D3D12_BARRIER_SYNC_COPY,
                    D3D12_BARRIER_ACCESS_COMMON,
                    D3D12_BARRIER_ACCESS_COPY_DEST,
                ));
            }
            let ok = unsafe { buffer_barriers(&self.list, &pre) };
            drop_buf_barriers(&mut pre);
            if !ok {
                unsafe { wait_for_all(host, &self.list) };
            }
        } else {
            unsafe { wait_for_all(host, &self.list) };
        }
        match (&own, &scratch) {
            (Some(from), _) => {
                from.refresh(self, src as u64, len as u64);
                let offset = from.offset(src as u64);
                if from.buffer.as_raw() == to.buffer.as_raw() {
                    let Some(between) = self.between(host, len as u64) else {
                        return false;
                    };
                    unsafe {
                        self.list.CopyBufferRegion(&between, 0, &from.buffer, offset, len as u64);
                        if narrow {
                            let mut mid = [
                                buf_barrier(
                                    &between,
                                    D3D12_BARRIER_SYNC_COPY,
                                    D3D12_BARRIER_SYNC_COPY,
                                    D3D12_BARRIER_ACCESS_COPY_DEST,
                                    D3D12_BARRIER_ACCESS_COPY_SOURCE,
                                ),
                                buf_barrier(
                                    &to.buffer,
                                    D3D12_BARRIER_SYNC_COPY,
                                    D3D12_BARRIER_SYNC_COPY,
                                    D3D12_BARRIER_ACCESS_COPY_SOURCE,
                                    D3D12_BARRIER_ACCESS_COPY_DEST,
                                ),
                            ];
                            let ok = buffer_barriers(&self.list, &mid);
                            drop_buf_barriers(&mut mid);
                            if !ok {
                                crate::barstat::rb(&self.list, &[transition(
                                    &between,
                                    D3D12_RESOURCE_STATE_COPY_DEST,
                                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                                )]);
                                wait_for_all(host, &self.list);
                            }
                        } else {
                            crate::barstat::rb(&self.list, &[transition(&between, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                            wait_for_all(host, &self.list);
                        }
                        self.list.CopyBufferRegion(&to.buffer, at, &between, 0, len as u64);
                    }
                } else {
                    unsafe { self.list.CopyBufferRegion(&to.buffer, at, &from.buffer, offset, len as u64) };
                }
                STATS[2].fetch_add(1, Ordering::Relaxed);
            }
            (None, Some((from, offset, _))) => unsafe {
                self.list.CopyBufferRegion(&to.buffer, at, from, *offset, len as u64);
            },
            (None, None) => return false,
        }
        if narrow {
            let mut post = Vec::with_capacity(2);
            post.push(buf_barrier(
                &to.buffer,
                D3D12_BARRIER_SYNC_COPY,
                pre_sync,
                D3D12_BARRIER_ACCESS_COPY_DEST,
                D3D12_BARRIER_ACCESS_COMMON,
            ));
            // Order subsequent writes to `from.buffer` after this copy finishes reading it (WAR).
            if let Some(from) = &own
                && from.buffer.as_raw() != to.buffer.as_raw()
            {
                // Read-only `COPY_SOURCE -> COMMON` WAR barrier: zero dirty
                // cache flush while keeping `from.buffer` accessible (unlike
                // `NO_ACCESS`, which triggers D3D12 id=1332).
                let (war_ab, war_aa) = (
                    D3D12_BARRIER_ACCESS_COPY_SOURCE,
                    D3D12_BARRIER_ACCESS_COMMON,
                );
                post.push(buf_barrier(
                    &from.buffer,
                    D3D12_BARRIER_SYNC_COPY,
                    pre_src_sync,
                    war_ab,
                    war_aa,
                ));
            }
            // SAFETY: an open list; live destination (and source) buffers.
            let ok = unsafe { buffer_barriers(&self.list, &post) };
            drop_buf_barriers(&mut post);
            if !ok {
                // SAFETY: an open list.
                unsafe { wait_for_all(host, &self.list) };
            }
        } else {
            // SAFETY: an open list.
            unsafe { wait_for_all(host, &self.list) };
        }
        STATS[0].fetch_add(1, Ordering::Relaxed);
        STATS[1].fetch_add(len as u64, Ordering::Relaxed);
        to.gpu_writes(self, dst as u64, len as u64);
        let mut deferred = self.deferred();
        deferred.placed_written.push((dst, dst + len, to.clone()));
        deferred.copies.push(Step::Placed(Placed {
            dst,
            src,
            len,
            shadow: to,
            from: scratch.map(|s| s.2 as usize),
        }));
        deferred.title_written();
        self.bump_refresh_gen();
        self.has_placed.store(true, Ordering::Relaxed);
        self.bump_write_epoch();
        self.changed_something();
        true
    }

    /// Snapshots `[src, src + len)` on the card when the most recent write to
    /// those bytes in this recording is a [`HostList::place_copy`] that
    /// covers the whole range, returning `(buffer, gpu_address)` in
    /// `D3D12_RESOURCE_STATE_GENERIC_READ`.
    pub(crate) fn place_constant(&self, src: usize, len: usize) -> Option<(ID3D12Resource, u64)> {
        if len == 0 || !self.has_placed.load(Ordering::Relaxed) {
            return None;
        }
        let end = src.checked_add(len)?;
        let host = host()?;
        let alloc = (len as u64).next_multiple_of(256);
        let narrow = narrow_place() && enhanced_barriers(host);
        let expect_legacy = !(narrow && self.enhanced_list7().is_some());
        let (from, mut cbv_slot) = {
            let mut deferred = self.deferred();
            let mut matched = None;
            for (p_dst, p_end, shadow) in deferred.placed_written.iter().rev() {
                if *p_end <= src || *p_dst >= end {
                    continue;
                }
                if *p_dst <= src && end <= *p_end {
                    let (start, shadow_len) = shadow.span();
                    if !shadow.in_place() && (src as u64) >= start && (end as u64) <= start + shadow_len {
                        matched = Some(shadow.clone());
                    }
                }
                break;
            }
            let from = matched?;
            let slot = match deferred.placed_cbv.as_mut() {
                Some((buf, cap, used, _)) if *used + alloc <= *cap => {
                    let at = *used;
                    *used += alloc;
                    Some((buf.clone(), at, true))
                }
                _ => None,
            };
            (from, slot)
        };
        if cbv_slot.is_none() {
            let cap = uav_pool::uav_bucket_size(alloc);
            let buf = uav_pool::take_uav(host, cap)?;
            name(&buf, || "placed constants on the card".into());
            let (old, unused) = {
                let mut deferred = self.deferred();
                match deferred.placed_cbv.as_mut() {
                    Some((existing, existing_cap, used, _)) if *used + alloc <= *existing_cap => {
                        let at = *used;
                        *used += alloc;
                        cbv_slot = Some((existing.clone(), at, true));
                        (None, Some((buf, cap)))
                    }
                    _ => {
                        cbv_slot = Some((buf.clone(), 0, false));
                        (deferred.placed_cbv.replace((buf, cap, alloc, expect_legacy)), None)
                    }
                }
            };
            if let Some((unused_buf, unused_cap)) = unused {
                self.deferred().retired_uavs.push((unused_buf, unused_cap));
            }
            let cbv_read_state = if self.is_compute {
                D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER
                    | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
                    | D3D12_RESOURCE_STATE_COPY_SOURCE
            } else {
                D3D12_RESOURCE_STATE_GENERIC_READ
            };
            if let Some((old_buf, old_cap, _, old_legacy)) = old {
                if old_legacy {
                    // SAFETY: `self.list` is open and `old_buf` was left in
                    // `cbv_read_state` by legacy transitions in this recording.
                    unsafe {
                        crate::barstat::rb(
                            &self.list,
                            &[transition(
                                &old_buf,
                                cbv_read_state,
                                D3D12_RESOURCE_STATE_COMMON,
                            )],
                        );
                    }
                }
                self.deferred().retired_uavs.push((old_buf, old_cap));
            }
        }
        let (cbv_buf, at, was_used) = cbv_slot?;
        let cbv_shading = if self.is_compute {
            D3D12_BARRIER_SYNC_COMPUTE_SHADING
        } else {
            D3D12_BARRIER_SYNC_ALL_SHADING
        };
        let cbv_read_state = if self.is_compute {
            D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER
                | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
                | D3D12_RESOURCE_STATE_COPY_SOURCE
        } else {
            D3D12_RESOURCE_STATE_GENERIC_READ
        };
        // SAFETY: `self.list` is open; `cbv_buf` is kept alive in `Deferred`
        // until reset, `from` is a live host copy covering `[src, end)`, and
        // `at..at + len` fits in `cbv_buf`.
        unsafe {
            if narrow {
                let mut pre = Vec::with_capacity(2);
                pre.push(buf_barrier(
                    &from.buffer,
                    cbv_shading | D3D12_BARRIER_SYNC_COPY,
                    D3D12_BARRIER_SYNC_COPY,
                    // D3D12 forbids combining `UNORDERED_ACCESS | COPY_DEST` on one buffer barrier.
                    D3D12_BARRIER_ACCESS_COMMON,
                    D3D12_BARRIER_ACCESS_COPY_SOURCE,
                ));
                if was_used {
                    pre.push(buf_barrier(
                        &cbv_buf,
                        cbv_shading,
                        D3D12_BARRIER_SYNC_COPY,
                        D3D12_BARRIER_ACCESS_CONSTANT_BUFFER,
                        D3D12_BARRIER_ACCESS_COPY_DEST,
                    ));
                }
                let ok = buffer_barriers(&self.list, &pre);
                drop_buf_barriers(&mut pre);
                if !ok {
                    if was_used {
                        crate::barstat::rb(&self.list, &[transition(
                            &cbv_buf,
                            cbv_read_state,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                        )]);
                    }
                    wait_for_all(host, &self.list);
                }
                self.list.CopyBufferRegion(&cbv_buf, at, &from.buffer, from.offset(src as u64), len as u64);
                if ok {
                    let mut post = [
                        buf_barrier(
                            &cbv_buf,
                            D3D12_BARRIER_SYNC_COPY,
                            cbv_shading,
                            D3D12_BARRIER_ACCESS_COPY_DEST,
                            D3D12_BARRIER_ACCESS_CONSTANT_BUFFER,
                        ),
                        buf_barrier(
                            &from.buffer,
                            D3D12_BARRIER_SYNC_COPY,
                            cbv_shading | D3D12_BARRIER_SYNC_COPY,
                            D3D12_BARRIER_ACCESS_COPY_SOURCE,
                            D3D12_BARRIER_ACCESS_COMMON,
                        ),
                    ];
                    let _ = buffer_barriers(&self.list, &post);
                    drop_buf_barriers(&mut post);
                } else {
                    crate::barstat::rb(&self.list, &[transition(
                        &cbv_buf,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        cbv_read_state,
                    )]);
                    if let Some((_, _, _, legacy)) = self.deferred().placed_cbv.as_mut() {
                        *legacy = true;
                    }
                }
            } else {
                if was_used {
                    crate::barstat::rb(&self.list, &[transition(
                        &cbv_buf,
                        cbv_read_state,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )]);
                }
                wait_for_all(host, &self.list);
                self.list.CopyBufferRegion(&cbv_buf, at, &from.buffer, from.offset(src as u64), len as u64);
                crate::barstat::rb(&self.list, &[transition(
                    &cbv_buf,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    cbv_read_state,
                )]);
            }
            let gpu = cbv_buf.GetGPUVirtualAddress() + at;
            CONSTANTS.fetch_add(1, Ordering::Relaxed);
            Some((cbv_buf, gpu))
        }
    }

    /// For a copy of `[src, src + len)` into a texture: a buffer (readable by
    /// copies) that holds what shaders wrote there, at this place of the list.
    /// `None` where shaders do not write it.
    pub(crate) fn place_source(&self, src: usize, len: usize) -> Option<ID3D12Resource> {
        let host = host()?;
        let from = shaders_own(src, len)?;
        let between = self.between(host, len as u64)?;
        from.refresh(self, src as u64, len as u64);
        STATS[3].fetch_add(1, Ordering::Relaxed);
        let narrow = narrow_place() && enhanced_barriers(host);
        let exact_acc = narrow_access();
        let src_sync = if exact_acc {
            if self.is_compute { BUF_SYNC_COMPUTE_WRITERS } else { BUF_SYNC_WRITERS }
        } else {
            D3D12_BARRIER_SYNC_ALL
        };
        // SAFETY: an open list; live buffers, ranges inside them.
        unsafe {
            if narrow {
                let mut pre = [buf_barrier(
                    &from.buffer,
                    src_sync,
                    D3D12_BARRIER_SYNC_COPY,
                    D3D12_BARRIER_ACCESS_COMMON,
                    D3D12_BARRIER_ACCESS_COPY_SOURCE,
                )];
                let ok = buffer_barriers(&self.list, &pre);
                drop_buf_barriers(&mut pre);
                if !ok {
                    wait_for_all(host, &self.list);
                }
                self.list.CopyBufferRegion(&between, 0, &from.buffer, from.offset(src as u64), len as u64);
                // Read-only `COPY_SOURCE -> COMMON` WAR barrier: zero dirty
                // cache flush while keeping `from.buffer` accessible (unlike
                // `NO_ACCESS`, which triggers D3D12 id=1332).
                let (war_ab, war_aa) = (
                    D3D12_BARRIER_ACCESS_COPY_SOURCE,
                    D3D12_BARRIER_ACCESS_COMMON,
                );
                let mut post = [
                    buf_barrier(
                        &between,
                        D3D12_BARRIER_SYNC_COPY,
                        D3D12_BARRIER_SYNC_COPY,
                        D3D12_BARRIER_ACCESS_COPY_DEST,
                        D3D12_BARRIER_ACCESS_COPY_SOURCE,
                    ),
                    // Order subsequent writes to `from.buffer` after this copy finishes reading it (WAR).
                    buf_barrier(
                        &from.buffer,
                        D3D12_BARRIER_SYNC_COPY,
                        src_sync,
                        war_ab,
                        war_aa,
                    ),
                ];
                let ok = buffer_barriers(&self.list, &post);
                drop_buf_barriers(&mut post);
                if !ok {
                    crate::barstat::rb(&self.list, &[transition(&between, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                    wait_for_all(host, &self.list);
                }
            } else {
                wait_for_all(host, &self.list);
                self.list.CopyBufferRegion(&between, 0, &from.buffer, from.offset(src as u64), len as u64);
                crate::barstat::rb(&self.list, &[transition(&between, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                wait_for_all(host, &self.list);
            }
        }
        Some(between)
    }

    /// A buffer on the card for this recording alone.
    pub(crate) fn between(&self, host: &Host, len: u64) -> Option<ID3D12Resource> {
        let size = uav_pool::uav_bucket_size(len);
        let buffer = uav_pool::take_uav(host, size)?;
        name(&buffer, || "bytes between copies".into());
        self.deferred().between_uavs.push((buffer.clone(), size));
        Some(buffer)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/host/place.rs"]
mod tests;
