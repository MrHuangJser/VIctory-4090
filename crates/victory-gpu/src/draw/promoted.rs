//! Runtime binding of promoted static descriptor-table resources
//! (`VICTORY_PROMOTE_BINDINGS`, Wave R3 Stage 3.2 Lane R3-D).
//!
//! Enforces three invariants (`#1951` `P0-R3-1`, `#2026`):
//! 1. **Immediate recording-time 32B/16B descriptor decode**: every promoted
//!    table entry is decoded at draw/dispatch recording time via
//!    [`crate::descriptor::view`] (compatible with `VICTORY_HEAP_HOOKS`
//!    `PAGE_READONLY` and `queue/behind.rs`); title descriptor heaps are never
//!    read later on `victory-submit`.
//! 2. **Non-256B-aligned CBV / short-tail SRV safe path**: aligned CBVs with
//!    256B-aligned readable tail bind directly via `shadow.refresh`; unaligned
//!    or short-tail CBVs route through `HostList::card_constants_at` when the
//!    buffer has in-list/cross-list GPU writes, or through
//!    `HostList::prelude_card_snapshot` / `place_constant` / `fill_scratch`
//!    otherwise. Promoted raw SRVs with unaligned offsets or short tails route
//!    through `HostList::card_srv_padded` / `fill_scratch`. Promoted table UAV
//!    buffer writes invoke `HostList::invalidate_card_const_range` (`v0.7.3`).
//! 3. **`PromotedStageCache` anti-poisoning (`b3fd7221`)**: entries touching an
//!    in-flight background upload (`crate::texture::ahead::is_pending`), a
//!    placeholder/neutral stand-in, a refused/null view, or an unready raw
//!    buffer are marked non-steady and never cached.

use super::*;
use crate::pipeline::Translated;
use crate::pipeline::host::Stage;

/// Maximum D3D12 `Dispatch` group count along any single axis.
pub(crate) const DIRECT_DISPATCH_MAX_DIM: u32 = 65_535;

/// Selection of the safe binding path for a promoted root CBV.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromotedCbvPath {
    /// 256B-aligned GPU VA with at least `align_up(size, 256)` readable tail:
    /// refresh `Shadow` and bind `shadow.gpu(address)` directly.
    DirectShadow,
    /// Unaligned or short-tail CBV with in-list or cross-list GPU writes:
    /// copy on GPU via `HostList::card_constants_at` (`CardConstPool`).
    CardConstInList,
    /// Unaligned or short-tail CPU-filled CBV: snapshot via
    /// `HostList::prelude_card_snapshot` (`fedscatter`), falling back to
    /// `place_constant` / `fill_scratch`.
    PreludeSnapshotOrScratch,
}

/// Pure path selector for a promoted root CBV binding.
#[inline]
pub(crate) fn choose_promoted_cbv_path(
    gpu: u64,
    tail_bytes: u64,
    size: u32,
    has_gpu_writes: bool,
) -> PromotedCbvPath {
    let aligned_need = (u64::from(size.max(16)) + 255) & !255;
    if gpu.is_multiple_of(256) && tail_bytes >= aligned_need {
        PromotedCbvPath::DirectShadow
    } else if has_gpu_writes {
        PromotedCbvPath::CardConstInList
    } else {
        PromotedCbvPath::PreludeSnapshotOrScratch
    }
}

/// Packs a 2-bit `(bias >> 2)` alignment shift (`0, 4, 8, or 12` bytes) for a
/// promoted root SRV (`t_reg >= PROMOTED_SRV_BASE`, slot index `k = t_reg - 128`)
/// into the `USER_PROMOTED_SRV_SHIFTS` dword (`lower.rs::promoted_raw_shift`).
#[inline]
pub(crate) fn pack_promoted_root_srv_shift(shifts: u32, t_reg: u8, bias: u32) -> u32 {
    let k = u32::from(t_reg.saturating_sub(victory_shader::emit::PROMOTED_SRV_BASE));
    if k >= 16 {
        return shifts;
    }
    let bits = (bias >> 2) & 3;
    (shifts & !(3u32 << (2 * k))) | (bits << (2 * k))
}

/// Packs a 2-bit `(bias >> 2)` alignment shift for a promoted raw table SRV
/// (`t_reg`, slot index `k = 15 - t_reg`) into `USER_PROMOTED_SRV_SHIFTS`.
#[inline]
pub(crate) fn pack_promoted_table_srv_shift(shifts: u32, t_reg: u8, bias: u32) -> u32 {
    let k = u32::from(15u8.saturating_sub(t_reg));
    let bits = (bias >> 2) & 3;
    (shifts & !(3u32 << (2 * k))) | (bits << (2 * k))
}

/// Packs a 2-bit `(bias >> 2)` alignment shift for a promoted raw table UAV
/// (`u_reg`, slot index `k = 15 - raw_uav_shift_base - u_reg`) into
/// `USER_PROMOTED_SRV_SHIFTS`.
#[inline]
pub(crate) fn pack_promoted_table_uav_shift(
    shifts: u32,
    raw_uav_shift_base: u8,
    u_reg: u8,
    bias: u32,
) -> u32 {
    let k = u32::from(15u8.saturating_sub(raw_uav_shift_base).saturating_sub(u_reg));
    let bits = (bias >> 2) & 3;
    (shifts & !(3u32 << (2 * k))) | (bits << (2 * k))
}

/// Resolves the clamped starting descriptor slot inside a bound host sampler
/// heap (`heap_count` slots, zero dynamic slots) for a promoted sampler table
/// (`#2086` / `#2087`, matching `vodka::promoted_sampler_table_gpu`).
///
/// - When `table_slot == u8::MAX` (`RootType::SamplerHeap` sentinel emitted by
///   `victory-shader::emit::lower::sampler_place`) or `table_base_idx` is
///   `None`, addresses the bound sampler heap directly at `first_entry`.
/// - Otherwise starts at `base + first_entry`.
/// - Clamps to `heap_count.saturating_sub(count)` so out-of-range tables bind
///   valid host sampler slots without ever invoking `alloc_dynamic` or
///   `settle_for_fence()`.
#[inline]
pub(crate) fn resolve_promoted_sampler_base(
    table_slot: u8,
    table_base_idx: Option<u32>,
    first_entry: u32,
    count: u32,
    heap_count: u32,
) -> u32 {
    let raw_idx = if table_slot == u8::MAX {
        first_entry
    } else {
        match table_base_idx {
            Some(base) => base.saturating_add(first_entry),
            None => first_entry,
        }
    };
    let last = heap_count.saturating_sub(count);
    raw_idx.min(last)
}

/// Plans direct `Dispatch(x, y, z)` execution chunks: when `x > 65,535` (while
/// `y` and `z` fit in `65,535`) and the compute shader accepts
/// `USER_GROUP_BASE`, splits along X into `(base_x, [chunk_x, y, z])` chunks
/// with `clamped = false`; otherwise delegates to `list::clamp_direct_dispatch`.
pub(crate) fn plan_direct_dispatch_chunks(
    groups: [u32; 3],
    has_group_base: bool,
) -> (Vec<(u32, [u32; 3])>, bool) {
    if has_group_base
        && groups[0] > DIRECT_DISPATCH_MAX_DIM
        && groups[1] <= DIRECT_DISPATCH_MAX_DIM
        && groups[2] <= DIRECT_DISPATCH_MAX_DIM
    {
        let mut chunks = Vec::new();
        let mut base = 0u32;
        while base < groups[0] {
            let chunk = (groups[0] - base).min(DIRECT_DISPATCH_MAX_DIM);
            chunks.push((base, [chunk, groups[1], groups[2]]));
            base += chunk;
        }
        return (chunks, false);
    }
    let (clamped_groups, clamped) = crate::list::clamp_direct_dispatch(groups);
    (vec![(0, clamped_groups)], clamped)
}

/// Anti-poisoning flags evaluated while assembling a promoted stage table
/// (`b3fd7221`): any `true` flag marks the entry non-steady and forbids caching.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PromotedSteadyFlags {
    /// At least one texture is currently uploading on the background copy queue
    /// (`crate::texture::ahead::is_pending`).
    pub(crate) ahead_pending: bool,
    /// At least one descriptor is a neutral/placeholder stand-in.
    pub(crate) is_placeholder: bool,
    /// At least one descriptor was refused, missing, or resolved to null.
    pub(crate) is_refused_or_null: bool,
    /// At least one raw buffer was unready/unaligned on first bind.
    pub(crate) raw_unready: bool,
}

impl PromotedSteadyFlags {
    #[inline]
    pub(crate) fn is_steady(&self) -> bool {
        !self.ahead_pending
            && !self.is_placeholder
            && !self.is_refused_or_null
            && !self.raw_unready
    }
}

/// Cache key for a promoted descriptor-table assembly (`PromotedSrvBundle`,
/// `PromotedUavTable`, individual `promoted_table_srvs`, or fallback
/// `promoted_samplers`) within a single command list recording.
///
/// Keyed by `(reset_gen, heap_gen, heap_id, stage_id, compute, param, fingerprint)`
/// where `heap_gen` combines `list.tlas_epoch()` and `descriptor::host::promoted_heap_gen()`
/// so unrelated draw/buffer/RT barriers never thrash the cache (`#2070`), while
/// any TLAS rebuild, resource release, texture mip promotion, or console
/// descriptor write (`fingerprint`) invalidates immediately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PromotedCacheKey {
    pub(crate) reset_gen: u64,
    pub(crate) heap_gen: u64,
    pub(crate) heap_id: u64,
    pub(crate) stage_id: usize,
    pub(crate) compute: bool,
    pub(crate) param: u32,
    pub(crate) fingerprint: u64,
}

/// Lightweight per-entry synchronization target replayed on `PromotedStageCache`
/// hits so cached bundles never re-decode 48 console descriptors via
/// `crate::descriptor::view`, yet still preserve buffer refreshes, UAV write
/// tracking, `invalidate_card_const_range`, `TESTED_DEPTH`, depth-twin sync,
/// enhanced-barrier tracking, and title-written texture uploads (`#2070`/`#2073`).
#[derive(Clone)]
pub(crate) enum PromotedSyncTarget {
    /// Buffer SRV/UAV needing `shadow.refresh` (and on UAV writes:
    /// `shadow.shader_writes` + `list.invalidate_card_const_range`).
    Buffer {
        shadow: std::sync::Arc<crate::shadow::Shadow>,
        address: u64,
        len: u64,
        is_uav: bool,
    },
    /// Dynamic/writable/depth-twin/aliased texture SRV/UAV needing per-draw
    /// state, depth-twin, or upload synchronization on cache hit.
    Texture {
        resource: usize,
        first_mip: u32,
        is_uav: bool,
        upload_title_written: bool,
        aliased_source: Option<usize>,
        needs_state_or_twin: bool,
    },
}

/// Cached descriptor-table base slot, packed raw alignment shifts, and
/// lightweight replay targets for active buffers / writable / depth textures.
#[derive(Clone)]
pub(crate) struct PromotedCacheEntry {
    pub(crate) base_slot: u32,
    pub(crate) shifts: u32,
    pub(crate) sync_targets: Vec<PromotedSyncTarget>,
}

/// Per-list cache of steady promoted descriptor tables with strict
/// anti-poisoning (`b3fd7221`): non-steady entries are never inserted.
#[derive(Default)]
pub(crate) struct PromotedStageCache {
    entries: std::collections::HashMap<PromotedCacheKey, PromotedCacheEntry>,
}

impl PromotedStageCache {
    #[inline]
    pub(crate) fn get(&self, key: &PromotedCacheKey) -> Option<&PromotedCacheEntry> {
        self.entries.get(key)
    }

    /// Inserts `(key, entry)` ONLY when `flags.is_steady()` is true.
    /// Returns `true` iff the entry was cached.
    #[inline]
    pub(crate) fn insert_if_steady(
        &mut self,
        key: PromotedCacheKey,
        entry: PromotedCacheEntry,
        flags: PromotedSteadyFlags,
    ) -> bool {
        if !flags.is_steady() {
            return false;
        }
        self.entries.insert(key, entry);
        true
    }

    #[inline]
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// 256-byte zeroed static buffer used to materialize safe fallback CBV/SRV
/// scratch ranges when a promoted descriptor is missing or unmapped.
static ZERO_SCRATCH: [u8; 256] = [0u8; 256];

/// Computes the per-recording heap generation mixed into [`PromotedCacheKey`]:
/// stays constant across unrelated draw/buffer/RT barriers and changes only on
/// TLAS rebuilds, resource releases, or texture mip-level / slot swaps (`#2070`).
#[inline]
fn promoted_heap_gen_for(list: &HostList) -> u64 {
    u64::from(list.tlas_epoch())
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ crate::descriptor::host::promoted_heap_gen()
}

/// Reads the 12-byte console descriptor header (`[VIEW_TAG, index, generation]`)
/// directly in user space via [`crate::descriptor::record_at`] (zero syscalls,
/// compatible with `VICTORY_HEAP_HOOKS` `PAGE_READONLY`) and folds `(handle, record)`
/// into a 64-bit FNV-1a fingerprint while returning the decoded records so the
/// cache-miss path avoids re-reading title memory.
fn fingerprint_records<const N: usize>(handles: &[u64]) -> (u64, Few<Option<[u32; 3]>, N>) {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut records: Few<Option<[u32; 3]>, N> = Few::default();
    for &handle in handles {
        hash = (hash ^ handle).wrapping_mul(0x0000_0100_0000_01b3);
        let rec = crate::descriptor::record_at(handle);
        records.push(rec);
        if let Some([tag, idx, generation]) = rec {
            let packed = (u64::from(generation) << 32) | u64::from(idx);
            hash = (hash ^ packed).wrapping_mul(0x0000_0100_0000_01b3);
            hash = (hash ^ u64::from(tag)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    (hash, records)
}

/// Fingerprint of a single console descriptor handle and its decoded record.
#[inline]
fn fingerprint_single_record(handle: u64, rec: Option<[u32; 3]>) -> u64 {
    let mut hash = (0xcbf2_9ce4_8422_2325_u64 ^ handle).wrapping_mul(0x0000_0100_0000_01b3);
    if let Some([tag, idx, generation]) = rec {
        let packed = (u64::from(generation) << 32) | u64::from(idx);
        hash = (hash ^ packed).wrapping_mul(0x0000_0100_0000_01b3);
        hash = (hash ^ u64::from(tag)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Decodes a `View` directly from an already-read `record_at` triple without
/// re-reading title memory.
#[inline]
fn view_from_record(rec: Option<[u32; 3]>) -> Option<View> {
    let [_, idx, generation] = rec?;
    crate::descriptor::view_at(idx, generation)
}

/// Runs full `readable_uav` preparation (texture upload / `want_level` /
/// `seed_pending` / `alias` / `twin_use` / `TESTED_DEPTH` / `keep_enhanced_title` /
/// `queue_state` / buffer `shadow.refresh` / `shader_writes`) for a promoted
/// view and appends a lightweight [`PromotedSyncTarget`] ONLY when subsequent
/// `PromotedStageCache` hits still need per-draw synchronization (`#2070`/`#2073`).
fn prepare_and_collect_sync(
    list: &HostList,
    kind: ResourceType,
    view: &View,
    buf_writes: bool,
    img_writes: bool,
    out: &mut Vec<PromotedSyncTarget>,
) {
    readable_uav(list, kind, view, buf_writes, img_writes);
    let placed = crate::descriptor::host::placed_texture(view);
    let eff = placed.as_ref().unwrap_or(view);
    if placed.is_none()
        && let Some((shadow, address, len)) = crate::descriptor::host::buffer_copy(eff)
    {
        if kind == ResourceType::Uav && buf_writes {
            list.invalidate_card_const_range(shadow.gpu(address), len);
        }
        out.push(PromotedSyncTarget::Buffer {
            shadow,
            address,
            len,
            is_uav: kind == ResourceType::Uav,
        });
        return;
    }
    match (eff, kind) {
        (View::Shader(res, _), ResourceType::Srv) if *res != 0 => {
            let this = *res as This;
            let aliased_source = crate::resource::alias_of(this).map(|s| s.get() as usize);
            let host_flags = crate::resource::host_copy(this).map_or(0, |t| t.flags());
            let upload_title_written = aliased_source.is_none() && (host_flags & 0x7) == 0;
            let is_depth_or_writable = (host_flags & 0x7) != 0
                || crate::resource::depth_and_unordered(this)
                || crate::resource::twin_resource(this).is_some();
            // Static, already-uploaded, non-aliased, non-RT/depth material textures
            // require zero per-draw replay on cache hits within the same recording.
            if aliased_source.is_some() || is_depth_or_writable {
                let first_mip = match (&placed, eff) {
                    (Some(_), View::Shader(_, Some(desc))) => crate::resource::first_mip(desc),
                    _ => 0,
                };
                out.push(PromotedSyncTarget::Texture {
                    resource: *res,
                    first_mip,
                    is_uav: false,
                    upload_title_written,
                    aliased_source,
                    needs_state_or_twin: is_depth_or_writable,
                });
            }
        }
        (View::Unordered(res, _, _), ResourceType::Uav) if *res != 0 => {
            out.push(PromotedSyncTarget::Texture {
                resource: *res,
                first_mip: 0,
                is_uav: true,
                upload_title_written: false,
                aliased_source: None,
                needs_state_or_twin: true,
            });
        }
        _ => {}
    }
}

/// Replays lightweight [`PromotedSyncTarget`]s on a `PromotedStageCache` hit
/// without touching `crate::descriptor::view` or re-resolving static textures.
fn replay_sync_targets(
    list: &HostList,
    targets: &[PromotedSyncTarget],
    buf_writes: bool,
    img_writes: bool,
) {
    const UNORDERED_ACCESS: u32 = 0x8;
    for target in targets {
        match target {
            PromotedSyncTarget::Buffer { shadow, address, len, is_uav } => {
                shadow.refresh(list, *address, *len);
                if *is_uav && buf_writes {
                    shadow.shader_writes(list, *address, *len, 0);
                    list.invalidate_card_const_range(shadow.gpu(*address), *len);
                }
            }
            PromotedSyncTarget::Texture {
                resource,
                first_mip,
                is_uav,
                upload_title_written,
                aliased_source,
                needs_state_or_twin,
            } => {
                let this = *resource as This;
                if *is_uav {
                    if img_writes {
                        list.texture_written(this);
                    }
                    if !list.twin_use(this, true, img_writes)
                        && (!crate::barriers::title_enhanced() || !list.keep_enhanced_title(this))
                    {
                        crate::list::queue_state(list, this, UNORDERED_ACCESS);
                    }
                } else {
                    crate::texture::seed_pending(list, this);
                    let aliased = aliased_source
                        .is_some_and(|src| crate::texture::alias(list, this, src as This));
                    if !aliased && *upload_title_written {
                        crate::texture::upload_from(list, this, *first_mip);
                    }
                    if *needs_state_or_twin {
                        list.twin_use(this, false, false);
                        let (tested, _) = TESTED_DEPTH.get();
                        let state = if tested != 0 && tested == *resource {
                            TESTED_DEPTH.set((tested, true));
                            DEPTH_READ | SHADER_RESOURCE
                        } else {
                            SHADER_RESOURCE
                        };
                        if !crate::barriers::title_enhanced() || !list.keep_enhanced_title(this) {
                            crate::list::queue_state(list, this, state);
                        }
                    }
                }
            }
        }
    }
}

/// Returns `true` iff `view` names a texture whose background copy-queue
/// upload is still in flight (`ahead == PENDING`).
fn view_is_ahead_pending(view: &View) -> bool {
    let placed = crate::descriptor::host::placed_texture(view);
    let eff = placed.as_ref().unwrap_or(view);
    let res = match *eff {
        View::Shader(r, _) | View::Unordered(r, _, _) if r != 0 => r as This,
        _ => return false,
    };
    crate::resource::made_copy(res)
        .is_some_and(|copy| crate::texture::ahead::is_pending(&copy))
}

/// Returns `true` iff `view` is a null/empty descriptor (resource pointer 0).
fn view_is_null_resource(view: &View) -> bool {
    matches!(
        view,
        View::Shader(0, _) | View::Unordered(0, _, _) | View::Constant(0, _) | View::Constant(_, 0)
    )
}

impl State {
    /// Looks up the title table base address for `table_slot` on the active
    /// graphics/compute side (`0` if unset or not a `Root::Table`).
    #[inline]
    fn table_base(&self, compute: bool, table_slot: u8) -> u64 {
        match self.roots_ref(compute).get(usize::from(table_slot)) {
            Some(&Root::Table(base)) => base,
            _ => 0,
        }
    }

    /// Binds all promoted static descriptor-table resources for `stage`
    /// (`promoted_cbvs`, `promoted_srvs`, `promoted_table_srvs`,
    /// `promoted_srv_bundle`, `promoted_samplers`, `promoted_table_uavs`),
    /// returning the packed `USER_PROMOTED_SRV_SHIFTS` dword on success or
    /// `None` if a required heap/slot allocation failed (reclaiming any
    /// unpublished temporary single dynamic slots via `return_dynamic_slot`).
    pub(super) fn bind_promoted_stage(
        &mut self,
        list: &HostList,
        stage: &Stage,
        t: &Translated,
        compute: bool,
        writes: bool,
    ) -> Option<u32> {
        let mut shifts = 0u32;
        let l = &list.list;
        let reset_gen = list.reset_gen();
        let heap_gen = promoted_heap_gen_for(list);
        let stage_id = std::ptr::from_ref(stage) as usize;
        // Single dynamic slots allocated during this call; committed to
        // `self.dynamic` on success, or reclaimed via `return_dynamic_slot`
        // if an allocation fails before the draw/dispatch is recorded.
        let mut single_slots: Vec<(&'static crate::descriptor::host::HostHeap, usize, u32)> =
            Vec::new();
        // Cache insertions deferred until every step succeeds so a failed
        // later allocation never leaves a reclaimed slot inside `promoted_cache`.
        let mut pending_cache: Vec<(PromotedCacheKey, PromotedCacheEntry, PromotedSteadyFlags)> =
            Vec::new();
        let reclaim_singles =
            |singles: &[(&'static crate::descriptor::host::HostHeap, usize, u32)]| {
                for &(host, _, slot) in singles {
                    host.return_dynamic_slot(slot);
                }
            };

        // 1. Promoted Root CBVs (`b<128+>`, space 1).
        for cbv in &stage.promoted_cbvs {
            let table = self.table_base(compute, cbv.table_slot);
            let handle = if table != 0 {
                table.wrapping_add(u64::from(cbv.entry_idx) * 32)
            } else {
                0
            };
            let gpu = self.resolve_promoted_cbv(list, handle);
            self.set_root_cbv(l, compute, cbv.param, gpu);
        }

        // 2. Promoted Root SRVs (`t<128..232>`, space 1, constant-offset raw buffers).
        for srv in &stage.promoted_srvs {
            let table = self.table_base(compute, srv.table_slot);
            let handle = if table != 0 {
                table.wrapping_add(u64::from(srv.entry_idx) * 32)
            } else {
                0
            };
            let (gpu, bias) = self.resolve_promoted_root_srv(list, handle, srv.max_bytes);
            shifts = pack_promoted_root_srv_shift(shifts, srv.t_reg, bias);
            self.set_root_srv(l, compute, srv.param, gpu);
        }

        let need_view_heap = !stage.promoted_table_srvs.is_empty()
            || stage.promoted_srv_bundle.is_some()
            || stage.promoted_table_uavs.is_some();
        let view_heap = if need_view_heap {
            let Some(vh) = self.current_view_heap() else {
                once!("promoted table SRV/UAV without a bound view heap: draw dropped");
                reclaim_singles(&single_slots);
                return None;
            };
            Some(vh)
        } else {
            None
        };

        // 3. Individual Promoted Table SRVs (`t<n>`, space 2) with `PromotedStageCache`
        //    on dynamic slots and lock-free `slot_quick_matches` on mirrored slots.
        if let Some((heap, host)) = view_heap {
            let heap_ptr = std::ptr::from_ref(heap) as usize;
            let heap_id = host.id();
            for entry in &stage.promoted_table_srvs {
                let table = self.table_base(compute, entry.table_slot);
                let handle = if table != 0 {
                    table.wrapping_add(u64::from(entry.entry_idx) * 32)
                } else {
                    0
                };
                let is_raw = (entry.encoded_shape & 0x7F) == 11;
                let rec = crate::descriptor::record_at(handle);
                let key = PromotedCacheKey {
                    reset_gen,
                    heap_gen,
                    heap_id,
                    stage_id,
                    compute,
                    param: entry.param,
                    fingerprint: fingerprint_single_record(handle, rec),
                };
                if let Some(cached) = self.promoted_cache.get(&key) {
                    replay_sync_targets(list, &cached.sync_targets, false, false);
                    shifts |= cached.shifts;
                    self.set_root_table(l, compute, entry.param, host.gpu_handle(cached.base_slot));
                    continue;
                }
                let view = view_from_record(rec);
                let mut sync_targets = Vec::new();
                if let Some(ref v) = view {
                    prepare_and_collect_sync(
                        list,
                        ResourceType::Srv,
                        v,
                        false,
                        false,
                        &mut sync_targets,
                    );
                }
                if is_raw {
                    let Some(slot) = self.alloc_dynamic_raw(heap_ptr, host, 1) else {
                        once!("promoted raw table SRV out of dynamic slots: draw dropped");
                        reclaim_singles(&single_slots);
                        return None;
                    };
                    single_slots.push((host, heap_ptr, slot));
                    let mut steady = PromotedSteadyFlags::default();
                    let mut bias = 0u32;
                    if let Some(ref v) = view {
                        if let Some((shadow, address, len)) =
                            crate::descriptor::host::buffer_copy(v)
                        {
                            let offset = shadow.offset(address);
                            if offset.is_multiple_of(4) {
                                bias = (offset & 15) as u32;
                                host.raw_srv_batched(
                                    slot,
                                    &shadow,
                                    offset - u64::from(bias),
                                    len + u64::from(bias),
                                );
                            } else {
                                steady.raw_unready = true;
                                host.null_raw_batched(slot);
                            }
                        } else if !view_is_null_resource(v) {
                            steady.raw_unready = true;
                            host.null_raw_batched(slot);
                        } else {
                            host.null_raw_batched(slot);
                        }
                    } else {
                        if rec.is_some() {
                            steady.is_refused_or_null = true;
                        }
                        host.null_raw_batched(slot);
                    }
                    let entry_shift = pack_promoted_table_srv_shift(0, entry.t_reg, bias);
                    shifts |= entry_shift;
                    if steady.is_steady() {
                        pending_cache.push((
                            key,
                            PromotedCacheEntry {
                                base_slot: slot,
                                shifts: entry_shift,
                                sync_targets,
                            },
                            steady,
                        ));
                    }
                    // `#2090`: promoted raw tables declare `DESCRIPTORS_STATIC_KEEPING_BUFFER_BOUNDS_CHECKS`,
                    // so flush any deferred `PENDING_TABLE_COPIES` (`DEFER_TABLE_BATCH=1`)
                    // before recording `Set*RootDescriptorTable`.
                    crate::descriptor::host::flush_thread_table_batch();
                    self.set_root_table(l, compute, entry.param, host.gpu_handle(slot));
                    continue;
                }
                // Non-raw view (texture / typed buffer): zero-copy bind straight from
                // the title's mirrored view heap slot ONLY when category & DXIL shape
                // match `entry.encoded_shape` (`P0-R3.2-3`); mismatches fall through to
                // `make_promoted_view_cached` (2D->2DArray adaptation or shape-matched null).
                if let Some(ref v) = view
                    && !view_is_null_resource(v)
                    && crate::descriptor::host::promoted_view_matches(v, entry.encoded_shape, false)
                    && let Some(idx) = heap.index(handle)
                {
                    // `#2078` (`P0-R3.3-2`): always verify both `slot_quick_matches`
                    // AND `!shows_none(idx)` so failed-mirror null slots and
                    // `show_new_later()` 1x1 grey `neutral()` stand-ins (`quick == 0`)
                    // fall through cleanly to `make_promoted_view_cached`.
                    let ready = if let Some(w) = rec {
                        if !host.slot_quick_matches(idx, w) {
                            let _ = host.mirror(idx, handle, true);
                        }
                        host.slot_quick_matches(idx, w) && !host.shows_none(idx)
                    } else {
                        false
                    };
                    if ready {
                        let steady = PromotedSteadyFlags {
                            ahead_pending: view_is_ahead_pending(v),
                            ..Default::default()
                        };
                        if steady.is_steady() {
                            pending_cache.push((
                                key,
                                PromotedCacheEntry {
                                    base_slot: idx,
                                    shifts: 0,
                                    sync_targets,
                                },
                                steady,
                            ));
                        }
                        self.set_root_table(l, compute, entry.param, host.gpu_handle(idx));
                        continue;
                    }
                }
                // Fallback: materialize a single dynamic slot via zero-rebuild cache
                // (or shape-matched null).
                let Some(slot) = self.alloc_dynamic_raw(heap_ptr, host, 1) else {
                    once!("promoted table SRV fallback out of dynamic slots: draw dropped");
                    reclaim_singles(&single_slots);
                    return None;
                };
                single_slots.push((host, heap_ptr, slot));
                let mut steady = PromotedSteadyFlags::default();
                match view.as_ref() {
                    Some(v) if !view_is_null_resource(v) => {
                        if view_is_ahead_pending(v) {
                            steady.ahead_pending = true;
                        }
                        if !host.make_promoted_view_cached(
                            slot,
                            rec,
                            v,
                            entry.encoded_shape,
                            false,
                        ) {
                            steady.is_placeholder = true;
                        }
                    }
                    Some(_) => host.make_promoted_null(slot, entry.encoded_shape, false),
                    None => {
                        if rec.is_some() {
                            steady.is_refused_or_null = true;
                        }
                        host.make_promoted_null(slot, entry.encoded_shape, false);
                    }
                }
                if steady.is_steady() {
                    pending_cache.push((
                        key,
                        PromotedCacheEntry {
                            base_slot: slot,
                            shifts: 0,
                            sync_targets,
                        },
                        steady,
                    ));
                }
                self.set_root_table(l, compute, entry.param, host.gpu_handle(slot));
            }
        }

        // 4. Bundled Promoted Table SRVs (`t<first>..`, space 2) with `PromotedStageCache`.
        if let (Some((heap, host)), Some(bundle)) = (view_heap, stage.promoted_srv_bundle.as_ref()) {
            let heap_ptr = std::ptr::from_ref(heap) as usize;
            let mut handles: Few<u64, 48> = Few::default();
            for &(_, table_slot, entry_idx, _) in &bundle.entries {
                let table = self.table_base(compute, table_slot);
                let h = if table != 0 {
                    table.wrapping_add(u64::from(entry_idx) * 32)
                } else {
                    0
                };
                handles.push(h);
            }
            let (fingerprint, records) = fingerprint_records::<48>(&handles);
            let key = PromotedCacheKey {
                reset_gen,
                heap_gen,
                heap_id: host.id(),
                stage_id,
                compute,
                param: bundle.param,
                fingerprint,
            };
            if let Some(cached) = self.promoted_cache.get(&key) {
                replay_sync_targets(list, &cached.sync_targets, false, false);
                shifts |= cached.shifts;
                self.set_root_table(l, compute, bundle.param, host.gpu_handle(cached.base_slot));
            } else {
                let count = u32::from(bundle.count);
                let Some(base) = self.alloc_dynamic(heap_ptr, host, count) else {
                    once!("promoted SRV bundle out of dynamic slots: draw dropped");
                    reclaim_singles(&single_slots);
                    return None;
                };
                let mut filled = [false; 48];
                let mut steady = PromotedSteadyFlags::default();
                let mut bundle_shifts = 0u32;
                let mut sync_targets = Vec::new();
                let mut wrote_batched_raw = false;
                for (i, &(t_reg, _, _, encoded_shape)) in bundle.entries.iter().enumerate() {
                    let rel = usize::from(t_reg.saturating_sub(bundle.first_reg));
                    if rel >= bundle.count as usize {
                        continue;
                    }
                    if rel < filled.len() {
                        filled[rel] = true;
                    }
                    let slot = base + rel as u32;
                    let rec = records[i];
                    let is_raw = (encoded_shape & 0x7F) == 11;
                    if is_raw {
                        wrote_batched_raw = true;
                    }
                    let view = view_from_record(rec);
                    let Some(ref v) = view else {
                        if rec.is_some() {
                            steady.is_refused_or_null = true;
                        }
                        host.make_promoted_null(slot, encoded_shape, false);
                        continue;
                    };
                    prepare_and_collect_sync(
                        list,
                        ResourceType::Srv,
                        v,
                        false,
                        false,
                        &mut sync_targets,
                    );
                    if is_raw {
                        if let Some((shadow, address, len)) = crate::descriptor::host::buffer_copy(v)
                        {
                            let offset = shadow.offset(address);
                            if offset.is_multiple_of(4) {
                                let bias = (offset & 15) as u32;
                                host.raw_srv_batched(
                                    slot,
                                    &shadow,
                                    offset - u64::from(bias),
                                    len + u64::from(bias),
                                );
                                bundle_shifts =
                                    pack_promoted_table_srv_shift(bundle_shifts, t_reg, bias);
                            } else {
                                steady.raw_unready = true;
                                host.null_raw_batched(slot);
                            }
                        } else {
                            if !view_is_null_resource(v) {
                                steady.raw_unready = true;
                            }
                            host.null_raw_batched(slot);
                        }
                    } else if view_is_null_resource(v) {
                        host.make_promoted_null(slot, encoded_shape, false);
                    } else {
                        if view_is_ahead_pending(v) {
                            steady.ahead_pending = true;
                        }
                        if !host.make_promoted_view_cached(slot, rec, v, encoded_shape, false) {
                            steady.is_placeholder = true;
                        }
                    }
                }
                for rel in 0..(bundle.count as usize) {
                    if rel < filled.len() && !filled[rel] {
                        host.make_promoted_null(base + rel as u32, 2, false);
                    }
                }
                shifts |= bundle_shifts;
                let _ = self.promoted_cache.insert_if_steady(
                    key,
                    PromotedCacheEntry {
                        base_slot: base,
                        shifts: bundle_shifts,
                        sync_targets,
                    },
                    steady,
                );
                if wrote_batched_raw {
                    // `#2090`: flush deferred `raw_srv_batched` / `null_raw_batched`
                    // copies before `Set*RootDescriptorTable` on static-flagged tables.
                    crate::descriptor::host::flush_thread_table_batch();
                }
                self.set_root_table(l, compute, bundle.param, host.gpu_handle(base));
            }
        }

        // 5. Promoted Sampler Descriptor Tables (`s<first>..`, space 2).
        //    Host sampler heaps have `extra == 0` (zero dynamic slots; padded
        //    to 2,048 linear-clamp samplers). Never invoke `alloc_dynamic` on a
        //    sampler heap (`#2086`/`#2087`): bind directly inside `shost` with
        //    `table_slot == u8::MAX` (`RootType::SamplerHeap`) and clamped
        //    fallback matching `vodka::promoted_sampler_table_gpu`.
        if !stage.promoted_samplers.is_empty() {
            let sampler_heap = (self.heaps[1] != 0)
                .then(|| {
                    let h = crate::descriptor::heap(self.heaps[1] as This);
                    h.host().map(|host| (h, host))
                })
                .flatten();
            let Some((sheap, shost)) = sampler_heap else {
                once!("promoted sampler table without a bound sampler heap: draw dropped");
                reclaim_singles(&single_slots);
                return None;
            };
            let heap_count = shost.count();
            for sp in &stage.promoted_samplers {
                let count = u32::from(sp.count);
                let table_base_idx = (sp.table_slot != u8::MAX)
                    .then(|| self.table_base(compute, sp.table_slot))
                    .filter(|&t| t != 0)
                    .and_then(|t| sheap.index(t));
                let idx = resolve_promoted_sampler_base(
                    sp.table_slot,
                    table_base_idx,
                    sp.first_entry,
                    count,
                    heap_count,
                );
                for i in 0..count {
                    let slot = idx.saturating_add(i);
                    if slot < heap_count
                        && let Some(h) = sheap.handle(slot)
                    {
                        if let Some(w) = crate::descriptor::record_at(h)
                            && shost.slot_quick_matches(slot, w)
                        {
                            continue;
                        }
                        let _ = shost.mirror(slot, h, true);
                    }
                }
                self.set_root_table(l, compute, sp.param, shost.gpu_handle(idx));
            }
        }

        // 6. Promoted Table UAVs (`u<first>..`, space 2) with `PromotedStageCache`
        //    and `v0.7.3` `invalidate_card_const_range` on buffer writes.
        if let (Some((heap, host)), Some(uav_tbl)) = (view_heap, stage.promoted_table_uavs.as_ref())
        {
            let heap_ptr = std::ptr::from_ref(heap) as usize;
            let mut handles: Few<u64, 16> = Few::default();
            for &(_, table_slot, entry_idx, _) in &uav_tbl.entries {
                let table = self.table_base(compute, table_slot);
                let h = if table != 0 {
                    table.wrapping_add(u64::from(entry_idx) * 32)
                } else {
                    0
                };
                handles.push(h);
            }
            let (fingerprint, records) = fingerprint_records::<16>(&handles);
            let key = PromotedCacheKey {
                reset_gen,
                heap_gen,
                heap_id: host.id(),
                stage_id,
                compute,
                param: uav_tbl.param,
                fingerprint,
            };
            let buf_writes = writes && t.stores;
            let img_writes = writes && t.image_stores;
            if let Some(cached) = self.promoted_cache.get(&key) {
                replay_sync_targets(list, &cached.sync_targets, buf_writes, img_writes);
                shifts |= cached.shifts;
                self.set_root_table(l, compute, uav_tbl.param, host.gpu_handle(cached.base_slot));
            } else {
                let count = u32::from(uav_tbl.count);
                let Some(base) = self.alloc_dynamic(heap_ptr, host, count) else {
                    once!("promoted table UAV out of dynamic slots: draw dropped");
                    reclaim_singles(&single_slots);
                    return None;
                };
                let mut filled = [false; 16];
                let mut steady = PromotedSteadyFlags::default();
                let mut uav_shifts = 0u32;
                let mut sync_targets = Vec::new();
                let mut wrote_batched_uav = false;
                for (i, &(u_reg, _, _, encoded_shape)) in uav_tbl.entries.iter().enumerate() {
                    let rel = usize::from(u_reg.saturating_sub(uav_tbl.first_reg));
                    if rel >= uav_tbl.count as usize {
                        continue;
                    }
                    if rel < filled.len() {
                        filled[rel] = true;
                    }
                    let slot = base + rel as u32;
                    let rec = records[i];
                    let is_raw = (encoded_shape & 0x7F) == 11;
                    let view = view_from_record(rec);
                    let Some(ref v) = view else {
                        if rec.is_some() {
                            steady.is_refused_or_null = true;
                        }
                        host.make_promoted_null(slot, encoded_shape, true);
                        continue;
                    };
                    prepare_and_collect_sync(
                        list,
                        ResourceType::Uav,
                        v,
                        buf_writes,
                        img_writes,
                        &mut sync_targets,
                    );
                    if is_raw {
                        if let Some((shadow, address, len)) = crate::descriptor::host::buffer_copy(v)
                            && shadow.allow_uav()
                        {
                            let offset = shadow.offset(address);
                            if offset.is_multiple_of(4) {
                                let bias = (offset & 15) as u32;
                                wrote_batched_uav = true;
                                host.raw_uav_batched(
                                    slot,
                                    &shadow,
                                    offset - u64::from(bias),
                                    len + u64::from(bias),
                                );
                                uav_shifts = pack_promoted_table_uav_shift(
                                    uav_shifts,
                                    stage.raw_uav_shift_base,
                                    u_reg,
                                    bias,
                                );
                            } else {
                                steady.raw_unready = true;
                                host.null_raw_uav_at(slot);
                            }
                        } else {
                            if !view_is_null_resource(v) {
                                steady.raw_unready = true;
                            }
                            host.null_raw_uav_at(slot);
                        }
                    } else if view_is_null_resource(v) {
                        host.make_promoted_null(slot, encoded_shape, true);
                    } else {
                        if view_is_ahead_pending(v) {
                            steady.ahead_pending = true;
                        }
                        if !host.make_promoted_view_cached(slot, rec, v, encoded_shape, true) {
                            steady.is_placeholder = true;
                        }
                    }
                }
                for rel in 0..(uav_tbl.count as usize) {
                    if rel < filled.len() && !filled[rel] {
                        host.make_promoted_null(base + rel as u32, 11, true);
                    }
                }
                shifts |= uav_shifts;
                let _ = self.promoted_cache.insert_if_steady(
                    key,
                    PromotedCacheEntry {
                        base_slot: base,
                        shifts: uav_shifts,
                        sync_targets,
                    },
                    steady,
                );
                if wrote_batched_uav {
                    // `#2090`: flush deferred `raw_uav_batched` copies before
                    // `Set*RootDescriptorTable` on static-flagged UAV tables.
                    crate::descriptor::host::flush_thread_table_batch();
                }
                self.set_root_table(l, compute, uav_tbl.param, host.gpu_handle(base));
            }
        }

        // Commit all published single dynamic slots to `self.dynamic` and
        // publish deferred cache entries now that all allocations succeeded.
        for &(host, heap_ptr, slot) in &single_slots {
            self.push_dynamic(heap_ptr, host.id(), slot, 1);
        }
        for (key, entry, steady) in pending_cache {
            let _ = self.promoted_cache.insert_if_steady(key, entry, steady);
        }
        Some(shifts)
    }

    /// Resolves a promoted root CBV (`handle` decoded immediately at recording
    /// time) into a 256B-aligned GPU virtual address with >=256B readable tail.
    fn resolve_promoted_cbv(&self, list: &HostList, handle: u64) -> u64 {
        let view = (handle != 0).then(|| crate::descriptor::view(handle)).flatten();
        if let Some(View::Constant(address, raw_size)) = view
            && address != 0
            && raw_size > 0
        {
            let size = raw_size.clamp(16, 65_536);
            // `#2075`: Check same-list placed copy FIRST (`has_placed == false`
            // fast-exits in one Relaxed atomic load) so `DirectShadow` /
            // `prelude_card_snapshot` never read stale `Shadow::buffer` bytes
            // behind an in-list `place_copy`.
            if let Some((_, placed_gpu)) = list.place_constant(address as usize, size as usize) {
                return placed_gpu;
            }
            if let Some(shadow) = crate::shadow::find(address, u64::from(size))
                .or_else(|| crate::shadow::find(address, 1))
            {
                let gpu = shadow.gpu(address);
                let tail = shadow.left(address);
                // `#2070` / `#2075`: Do NOT use list-global `!self.quiet` or
                // `shadow.carded()` (all shadows are carded under `VICTORY_CARDS`).
                // Only an actual uncommitted GPU write overlapping `[address, address + size)`
                // in THIS open list requires an inline `CardConstInList` copy + barrier;
                // earlier submitted lists' writes already live in `Shadow::buffer` VRAM
                // and are captured cleanly by `prelude_card_snapshot` (`fedscatter`).
                let has_gpu_writes =
                    list.has_in_list_write_overlap(address as usize, size as usize);
                match choose_promoted_cbv_path(gpu, tail, size, has_gpu_writes) {
                    PromotedCbvPath::DirectShadow => {
                        shadow.refresh(list, address, u64::from(size));
                        return gpu;
                    }
                    PromotedCbvPath::CardConstInList => {
                        shadow.refresh(list, address, u64::from(size).min(tail));
                        if let Some(pooled) =
                            list.card_constants_at(&shadow, shadow.offset(address), size)
                        {
                            return pooled;
                        }
                    }
                    PromotedCbvPath::PreludeSnapshotOrScratch => {
                        if let Some(pooled) =
                            list.prelude_card_snapshot(&shadow, shadow.offset(address), size)
                        {
                            return pooled;
                        }
                    }
                }
            }
            if let Some(scratch) = list.fill_scratch(address as *const u8, u64::from(size)) {
                return scratch;
            }
        }
        list.fill_scratch(ZERO_SCRATCH.as_ptr(), ZERO_SCRATCH.len() as u64)
            .unwrap_or(0)
    }

    /// Resolves a promoted constant-offset raw root SRV (`handle` decoded
    /// immediately at recording time) into `(aligned_gpu_va, bias_bytes)` where
    /// `bias_bytes` is `0, 4, 8, or 12`.
    fn resolve_promoted_root_srv(
        &self,
        list: &HostList,
        handle: u64,
        max_bytes: u32,
    ) -> (u64, u32) {
        let view = (handle != 0).then(|| crate::descriptor::view(handle)).flatten();
        let need = u64::from(max_bytes.max(16));
        let resolved = view.as_ref().and_then(|v| match *v {
            View::Constant(addr, size) if addr != 0 && size > 0 => {
                crate::shadow::find(addr, u64::from(size).max(need))
                    .or_else(|| crate::shadow::find(addr, 1))
                    .map(|s| (s, addr, u64::from(size)))
            }
            _ => crate::descriptor::host::buffer_copy(v),
        });
        if let Some((shadow, address, len)) = resolved {
            let offset = shadow.offset(address);
            let tail = shadow.left(address);
            let refresh_len = len.max(need).min(tail);
            shadow.refresh(list, address, refresh_len);
            if offset.is_multiple_of(4) && tail >= need {
                let bias = (offset & 15) as u32;
                return (shadow.gpu(address) - u64::from(bias), bias);
            }
            if let Some(padded) =
                list.card_srv_padded(&shadow, shadow.offset(address), max_bytes.max(16))
            {
                return (padded, 0);
            }
            if let Some(scratch) = list.fill_scratch(address as *const u8, need) {
                return (scratch, 0);
            }
        }
        let zero = list
            .fill_scratch(ZERO_SCRATCH.as_ptr(), ZERO_SCRATCH.len() as u64)
            .unwrap_or(0);
        (zero, 0)
    }
}
