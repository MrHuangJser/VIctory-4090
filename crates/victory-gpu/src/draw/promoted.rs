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

/// Cache key for a promoted descriptor-table assembly (`PromotedSrvBundle` or
/// `PromotedUavTable`) within a single command list recording. Includes
/// `stage_id` (`Stage` address held by `Arc<HostPipeline>`) and `compute` so
/// cross-PSO switches with identical `(param, handles)` never cross-contaminate
/// `USER_PROMOTED_SRV_SHIFTS` or descriptor layouts (`P1-R3.2-4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PromotedCacheKey {
    pub(crate) reset_gen: u64,
    pub(crate) write_epoch: u64,
    pub(crate) tex_write_epoch: u32,
    pub(crate) heap_id: u64,
    pub(crate) stage_id: usize,
    pub(crate) compute: bool,
    pub(crate) param: u32,
    pub(crate) fingerprint: u64,
}

/// Cached descriptor-table base slot and packed raw alignment shifts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PromotedCacheEntry {
    pub(crate) base_slot: u32,
    pub(crate) shifts: u32,
}

/// Per-list cache of steady promoted descriptor tables with strict
/// anti-poisoning (`b3fd7221`): non-steady entries are never inserted.
#[derive(Default)]
pub(crate) struct PromotedStageCache {
    entries: std::collections::HashMap<PromotedCacheKey, PromotedCacheEntry>,
}

impl PromotedStageCache {
    #[inline]
    pub(crate) fn get(&self, key: &PromotedCacheKey) -> Option<PromotedCacheEntry> {
        self.entries.get(key).copied()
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

/// Reads the 12-byte console descriptor header of each handle in `handles`
/// safely at recording time and folds them into a 64-bit FNV-1a fingerprint.
fn fingerprint_descriptor_handles(handles: &[u64]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut hdr = [0u8; 12];
    for &handle in handles {
        hash = (hash ^ handle).wrapping_mul(0x0000_0100_0000_01b3);
        if handle != 0 && crate::host::read_into(handle as *const u8, &mut hdr) {
            let lo = u64::from_le_bytes([
                hdr[0], hdr[1], hdr[2], hdr[3], hdr[4], hdr[5], hdr[6], hdr[7],
            ]);
            let hi = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
            hash = (hash ^ lo).wrapping_mul(0x0000_0100_0000_01b3);
            hash = (hash ^ u64::from(hi)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash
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
        // Single dynamic slots allocated during this call; committed to
        // `self.dynamic` on success, or reclaimed via `return_dynamic_slot`
        // if an allocation fails before the draw/dispatch is recorded.
        let mut single_slots: Vec<(&'static crate::descriptor::host::HostHeap, usize, u32)> =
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

        // 3. Individual Promoted Table SRVs (`t<n>`, space 2).
        if let Some((heap, host)) = view_heap {
            let heap_ptr = std::ptr::from_ref(heap) as usize;
            for entry in &stage.promoted_table_srvs {
                let table = self.table_base(compute, entry.table_slot);
                let handle = if table != 0 {
                    table.wrapping_add(u64::from(entry.entry_idx) * 32)
                } else {
                    0
                };
                let is_raw = (entry.encoded_shape & 0x7F) == 11;
                let view = (handle != 0).then(|| crate::descriptor::view(handle)).flatten();
                if let Some(ref v) = view {
                    readable_uav(list, ResourceType::Srv, v, false, false);
                }
                if is_raw {
                    let Some(slot) = self.alloc_dynamic_raw(heap_ptr, host, 1) else {
                        reclaim_singles(&single_slots);
                        return None;
                    };
                    single_slots.push((host, heap_ptr, slot));
                    let mut bias = 0u32;
                    if let Some(ref v) = view
                        && let Some((shadow, address, len)) = crate::descriptor::host::buffer_copy(v)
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
                            host.null_raw_batched(slot);
                        }
                    } else {
                        host.null_raw_batched(slot);
                    }
                    shifts = pack_promoted_table_srv_shift(shifts, entry.t_reg, bias);
                    self.set_root_table(l, compute, entry.param, host.gpu_handle(slot));
                    continue;
                }
                // Non-raw view (texture / typed buffer): zero-copy bind straight from
                // the title's mirrored view heap slot ONLY when category & DXIL shape
                // match `entry.encoded_shape` (`P0-R3.2-3`); mismatches fall through to
                // `make_promoted_view` (2D->2DArray adaptation or shape-matched null).
                if let Some(ref v) = view
                    && !view_is_null_resource(v)
                    && crate::descriptor::host::promoted_view_matches(v, entry.encoded_shape, false)
                    && let Some(idx) = heap.index(handle)
                {
                    let mirrored = host.mirror(idx, handle, true);
                    if mirrored.is_some() && !host.shows_none(idx) {
                        self.set_root_table(l, compute, entry.param, host.gpu_handle(idx));
                        continue;
                    }
                }
                // Fallback: materialize a single dynamic slot (or shape-matched null).
                let Some(slot) = self.alloc_dynamic_raw(heap_ptr, host, 1) else {
                    reclaim_singles(&single_slots);
                    return None;
                };
                single_slots.push((host, heap_ptr, slot));
                match view.as_ref() {
                    Some(v) if !view_is_null_resource(v) => {
                        let _ = host.make_promoted_view(slot, v, entry.encoded_shape, false);
                    }
                    _ => host.make_promoted_null(slot, entry.encoded_shape, false),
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
            let key = PromotedCacheKey {
                reset_gen: list.reset_gen(),
                write_epoch: list.write_epoch(),
                tex_write_epoch: list.tex_write_epoch(),
                heap_id: host.id(),
                stage_id: std::ptr::from_ref(stage) as usize,
                compute,
                param: bundle.param,
                fingerprint: fingerprint_descriptor_handles(&handles),
            };
            if let Some(cached) = self.promoted_cache.get(&key) {
                // Still bring textures/buffers up to date via `readable_uav` when needed.
                for &h in &*handles {
                    if h != 0
                        && let Some(v) = crate::descriptor::view(h)
                    {
                        readable_uav(list, ResourceType::Srv, &v, false, false);
                    }
                }
                shifts |= cached.shifts;
                self.set_root_table(l, compute, bundle.param, host.gpu_handle(cached.base_slot));
            } else {
                let count = u32::from(bundle.count);
                let Some(base) = self.alloc_dynamic(heap_ptr, host, count) else {
                    reclaim_singles(&single_slots);
                    return None;
                };
                let mut filled = [false; 48];
                let mut steady = PromotedSteadyFlags::default();
                let mut bundle_shifts = 0u32;
                for (i, &(t_reg, _, _, encoded_shape)) in bundle.entries.iter().enumerate() {
                    let rel = usize::from(t_reg.saturating_sub(bundle.first_reg));
                    if rel >= bundle.count as usize {
                        continue;
                    }
                    if rel < filled.len() {
                        filled[rel] = true;
                    }
                    let slot = base + rel as u32;
                    let handle = handles[i];
                    let is_raw = (encoded_shape & 0x7F) == 11;
                    let view = (handle != 0).then(|| crate::descriptor::view(handle)).flatten();
                    let Some(ref v) = view else {
                        steady.is_refused_or_null = true;
                        host.make_promoted_null(slot, encoded_shape, false);
                        continue;
                    };
                    readable_uav(list, ResourceType::Srv, v, false, false);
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
                            steady.raw_unready = true;
                            host.null_raw_batched(slot);
                        }
                    } else {
                        if view_is_ahead_pending(v) {
                            steady.ahead_pending = true;
                        }
                        if view_is_null_resource(v) {
                            steady.is_refused_or_null = true;
                            host.make_promoted_null(slot, encoded_shape, false);
                        } else if !host.make_promoted_view(slot, v, encoded_shape, false) {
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
                    PromotedCacheEntry { base_slot: base, shifts: bundle_shifts },
                    steady,
                );
                self.set_root_table(l, compute, bundle.param, host.gpu_handle(base));
            }
        }

        // 5. Promoted Sampler Descriptor Tables (`s<first>..`, space 2).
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
            let sheap_ptr = std::ptr::from_ref(sheap) as usize;
            for sp in &stage.promoted_samplers {
                let table = self.table_base(compute, sp.table_slot);
                let handle = if table != 0 {
                    table.wrapping_add(u64::from(sp.first_entry) * 16)
                } else {
                    0
                };
                let count = u32::from(sp.count);
                if handle != 0
                    && let Some(idx) = sheap.index(handle)
                    && idx.saturating_add(count) <= shost.count()
                {
                    for i in 0..count {
                        let _ = shost.mirror(idx + i, handle + u64::from(i) * 16, true);
                    }
                    self.set_root_table(l, compute, sp.param, shost.gpu_handle(idx));
                    continue;
                }
                let Some(base) = self.alloc_dynamic(sheap_ptr, shost, count) else {
                    reclaim_singles(&single_slots);
                    return None;
                };
                for i in 0..count {
                    let h = if handle != 0 {
                        handle.wrapping_add(u64::from(i) * 16)
                    } else {
                        0
                    };
                    match (h != 0).then(|| crate::descriptor::view(h)).flatten() {
                        Some(v) => shost.make_at(base + i, &v),
                        None => shost.make_null(base + i),
                    }
                }
                self.set_root_table(l, compute, sp.param, shost.gpu_handle(base));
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
            let key = PromotedCacheKey {
                reset_gen: list.reset_gen(),
                write_epoch: list.write_epoch(),
                tex_write_epoch: list.tex_write_epoch(),
                heap_id: host.id(),
                stage_id: std::ptr::from_ref(stage) as usize,
                compute,
                param: uav_tbl.param,
                fingerprint: fingerprint_descriptor_handles(&handles),
            };
            let buf_writes = writes && t.stores;
            let img_writes = writes && t.image_stores;
            if let Some(cached) = self.promoted_cache.get(&key) {
                for &h in &*handles {
                    if h != 0
                        && let Some(v) = crate::descriptor::view(h)
                    {
                        readable_uav(list, ResourceType::Uav, &v, buf_writes, img_writes);
                        if buf_writes
                            && let Some((shadow, address, len)) =
                                crate::descriptor::host::buffer_copy(&v)
                        {
                            list.invalidate_card_const_range(shadow.gpu(address), len);
                        }
                    }
                }
                shifts |= cached.shifts;
                self.set_root_table(l, compute, uav_tbl.param, host.gpu_handle(cached.base_slot));
            } else {
                let count = u32::from(uav_tbl.count);
                let Some(base) = self.alloc_dynamic(heap_ptr, host, count) else {
                    reclaim_singles(&single_slots);
                    return None;
                };
                let mut filled = [false; 16];
                let mut steady = PromotedSteadyFlags::default();
                let mut uav_shifts = 0u32;
                for (i, &(u_reg, _, _, encoded_shape)) in uav_tbl.entries.iter().enumerate() {
                    let rel = usize::from(u_reg.saturating_sub(uav_tbl.first_reg));
                    if rel >= uav_tbl.count as usize {
                        continue;
                    }
                    if rel < filled.len() {
                        filled[rel] = true;
                    }
                    let slot = base + rel as u32;
                    let handle = handles[i];
                    let is_raw = (encoded_shape & 0x7F) == 11;
                    let view = (handle != 0).then(|| crate::descriptor::view(handle)).flatten();
                    let Some(ref v) = view else {
                        steady.is_refused_or_null = true;
                        host.make_promoted_null(slot, encoded_shape, true);
                        continue;
                    };
                    readable_uav(list, ResourceType::Uav, v, buf_writes, img_writes);
                    if buf_writes
                        && let Some((shadow, address, len)) =
                            crate::descriptor::host::buffer_copy(v)
                    {
                        list.invalidate_card_const_range(shadow.gpu(address), len);
                    }
                    if is_raw {
                        if let Some((shadow, address, len)) = crate::descriptor::host::buffer_copy(v)
                            && shadow.allow_uav()
                        {
                            let offset = shadow.offset(address);
                            if offset.is_multiple_of(4) {
                                let bias = (offset & 15) as u32;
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
                            steady.raw_unready = true;
                            host.null_raw_uav_at(slot);
                        }
                    } else {
                        if view_is_ahead_pending(v) {
                            steady.ahead_pending = true;
                        }
                        if view_is_null_resource(v) {
                            steady.is_refused_or_null = true;
                            host.make_promoted_null(slot, encoded_shape, true);
                        } else if !host.make_promoted_view(slot, v, encoded_shape, true) {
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
                    PromotedCacheEntry { base_slot: base, shifts: uav_shifts },
                    steady,
                );
                self.set_root_table(l, compute, uav_tbl.param, host.gpu_handle(base));
            }
        }

        // Commit all published single dynamic slots to `self.dynamic`.
        for &(host, heap_ptr, slot) in &single_slots {
            self.push_dynamic(heap_ptr, host.id(), slot, 1);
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
            if let Some(shadow) = crate::shadow::find(address, 1) {
                let gpu = shadow.gpu(address);
                let tail = shadow.left(address);
                let has_gpu_writes = !self.quiet
                    || shadow.carded()
                    || shadow.writes_pending_in(
                        address as usize,
                        address.saturating_add(u64::from(size)) as usize,
                    );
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
                        if let Some((_, placed_gpu)) =
                            list.place_constant(address as usize, size as usize)
                        {
                            return placed_gpu;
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
        let resolved = view.as_ref().and_then(|v| match *v {
            View::Constant(addr, size) if addr != 0 && size > 0 => {
                crate::shadow::find(addr, 1).map(|s| (s, addr, u64::from(size)))
            }
            _ => crate::descriptor::host::buffer_copy(v),
        });
        let need = u64::from(max_bytes.max(16));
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
