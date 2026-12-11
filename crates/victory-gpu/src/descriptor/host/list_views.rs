//! Per-thread command-list descriptor staging cache (`ListViews`,
//! `PendingTableCopies`, `FreshTableBatch`, `FreshTableSession`).
//!
//! Extracted cleanly from `descriptor/host.rs` (Phase 2 of
//! `docs/module-decomposition-plan.md`) with zero behaviour change.

use super::*;

/// Global invalidation counter for thread-local [`ListViews`]: bumped on
/// full resource release so [`ListViews`] can safely stay warm across command
/// lists and frames.
pub(super) static LIST_VIEWS_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Texture-only invalidation counter for thread-local [`ListViews`]: bumped on
/// texture slot eviction and tiled `first_shown` mip changes so cached buffer
/// views (`is_buf`) stay hot instead of forcing ~18K cold placed-buffer view
/// rebuilds every frame.
pub(super) static LIST_VIEWS_TEX_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Cold-miss breakdown in [`FreshTableBatch::stage_listed_with`] when
/// `VICTORY_PROF_REFRESH=1`: `[obj_tex, obj_buf, pl_tex, pl_buf, epoch_clears, slot_clears, cold_exact]`.
pub(crate) static LIST_COLD_KIND: [std::sync::atomic::AtomicU64; 7] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 7];
/// Cold placed-buffer micro-profile when `VICTORY_PROF_REFRESH=1`:
/// `[copy_ns, insert_ns, evict_ns, evicted_pb_total, evicted_pb_unused, pb_hot_hits]`.
pub(crate) static PB_COLD_PROF: [std::sync::atomic::AtomicU64; 6] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 6];

#[inline]
pub(super) fn view_key(words: [u32; 3]) -> u64 {
    u64::from(words[2]) << 32 | u64::from(words[1])
}

#[allow(dead_code)]
pub(crate) fn invalidate_list_views() {
    LIST_VIEWS_GEN.fetch_add(1, std::sync::atomic::Ordering::Release);
}

pub(crate) fn invalidate_list_texture_views() {
    LIST_VIEWS_TEX_GEN.fetch_add(1, std::sync::atomic::Ordering::Release);
}

#[inline]
pub(super) fn list_views_generation(_frame: u64) -> (u64, u64) {
    // Do not wipe all workers' `ListViews` / `cbv_made` / `raw_made` every 32
    // frames: `exact_keys` (1f TTL), `placed_buf_keys` (4f TTL), CPU slot
    // recycling, and the periodic idle sweep bound memory cleanly without 1s
    // cache-rebuild spikes.
    (
        0,
        LIST_VIEWS_GEN.load(std::sync::atomic::Ordering::Acquire),
    )
}

#[inline]
pub(crate) fn is_buffer_srv_view(view: &View) -> bool {
    match view {
        View::Shader(r, Some(desc)) => desc[1] == 1 && crate::resource::buffer_bytes(*r as crate::object::This).is_some(),
        View::Placed(false, resource, _) => resource[0] == 1,
        _ => false,
    }
}

/// What is known of a record a list's tables hold, in that recording of the
/// list ([`HostHeap::make_listed`]).
#[allow(dead_code)]
#[derive(Clone, Copy)]
pub(crate) struct Listed {
    pub(crate) kind: Option<victory_shader::native::ResourceType>,
    pub(crate) texture: bool,
    /// True for read-only buffer SRVs whose `readable_uav` only defers a buffer
    /// refresh (unaffected by texture state transitions or `TESTED_DEPTH`).
    pub(crate) is_buffer_srv: bool,
    /// Read at this epoch of the list ([`crate::host::HostList::epoch`]) with
    /// this depth target tested: up to date; and whether it is that target's.
    pub(crate) ready: (u64, usize, bool),
    /// Buffer-SRV readiness at `list.write_epoch()`.
    pub(crate) ready_buf: u64,
    /// UAV readiness at `(ready_epoch, buf_writes, img_writes)`.
    pub(crate) ready_uav: (u64, bool, bool),
    /// The title's slot last noted for it, and whether the draw read it.
    pub(crate) tabled: Option<(u32, bool)>,
    /// Recording id that last ran `mirror_after` / `texture_slot_tabled`.
    pub(crate) tabled_rec: u64,
}

/// Cold metadata allocated out-of-line ONLY for non-buffer-SRV `ListView`
/// entries (~5%: textures, UAVs, and kept non-shadow views) so the ~95%
/// read-only buffer-SRV entries fit in one 64-byte cache line with zero heap
/// allocation.
pub(super) struct ListViewCold {
    pub(super) view: Option<View>,
    pub(super) kept: Kept,
    pub(super) ready: (u64, usize, bool),
    pub(super) ready_uav: (u64, bool, bool),
    pub(super) tabled: Option<(u32, bool)>,
    pub(super) tabled_rec: u64,
}

pub(super) const LV_TWIN: u32 = 1 << 0;
pub(super) const LV_IS_BUF: u32 = 1 << 1;
pub(super) const LV_EXACT: u32 = 1 << 2;
pub(super) const LV_PLACED_BUF: u32 = 1 << 3;
pub(super) const LV_CROSS_FRAME: u32 = 1 << 4;
pub(super) const LV_TEXTURE: u32 = 1 << 5;
pub(super) const LV_IS_BUF_SRV: u32 = 1 << 6;
pub(super) const LV_EVER_HIT: u32 = 1 << 7;
pub(super) const LV_KIND_SHIFT: u32 = 8;
pub(super) const LV_KIND_MASK: u32 = 0x7;
/// High 21 bits of `ListView::flags` store `pool_idx + 1` into
/// `ListViews::pb_shadows` (`0` = unpooled / uses `ListView::buf_shadow`).
pub(super) const LV_POOL_SHIFT: u32 = 11;
pub(super) const LV_POOL_MAX: u32 = (1u32 << (32 - LV_POOL_SHIFT)) - 2;

#[inline]
pub(super) fn encode_lv_kind(kind: Option<victory_shader::native::ResourceType>) -> u32 {
    use victory_shader::native::ResourceType;
    match kind {
        None | Some(ResourceType::Other(_)) => 0,
        Some(ResourceType::Cbv) => 1,
        Some(ResourceType::Srv) => 2,
        Some(ResourceType::Uav) => 3,
        Some(ResourceType::Sampler) => 4,
    }
}

#[inline]
pub(super) fn decode_lv_kind(bits: u32) -> Option<victory_shader::native::ResourceType> {
    use victory_shader::native::ResourceType;
    match bits {
        1 => Some(ResourceType::Cbv),
        2 => Some(ResourceType::Srv),
        3 => Some(ResourceType::Uav),
        4 => Some(ResourceType::Sampler),
        _ => None,
    }
}

/// Single-cache-line (`size_of::<Option<ListView>>() == 64`) entry stored in
/// [`ListViews::entries`]: keeps the 95% read-only buffer-SRV hot path
/// completely inside one 64-byte line across all 8 CCD1 worker threads.
///
/// For pooled placed-buffer views, `buf_shadow` is `None` and the high 21 bits
/// of `flags` store `pool_idx + 1` into `ListViews::pb_shadows`, eliminating
/// ~34K cross-core `Arc<Shadow>` refcount operations per frame.
pub(crate) struct ListView {
    pub(super) buf_shadow: Option<std::sync::Arc<crate::shadow::Shadow>>,
    pub(super) buf_start: u64,
    pub(super) buf_len: u64,
    pub(super) cold: Option<Box<ListViewCold>>,
    pub(super) pinned: u64,
    pub(super) ready_buf: u64,
    /// `slot + 1` so `Option<ListView>` reuses the `NonZeroU32` niche and stays
    /// exactly 64 bytes.
    pub(super) at_plus_one: std::num::NonZeroU32,
    pub(super) stride_word: u32,
    pub(super) last_used_frame: u32,
    pub(super) flags: u32,
}

const _: () = assert!(std::mem::size_of::<Option<ListView>>() == 64);

impl ListView {
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub(super) fn make_flags(
        twin: bool,
        is_buf: bool,
        exact: bool,
        placed_buf: bool,
        cross_frame: bool,
        texture: bool,
        is_buffer_srv: bool,
        kind: Option<victory_shader::native::ResourceType>,
        pool_idx: Option<u32>,
    ) -> u32 {
        let pool_bits = pool_idx.map_or(0, |i| (i + 1) << LV_POOL_SHIFT);
        (u32::from(twin) * LV_TWIN)
            | (u32::from(is_buf) * LV_IS_BUF)
            | (u32::from(exact) * LV_EXACT)
            | (u32::from(placed_buf) * LV_PLACED_BUF)
            | (u32::from(cross_frame) * LV_CROSS_FRAME)
            | (u32::from(texture) * LV_TEXTURE)
            | (u32::from(is_buffer_srv) * LV_IS_BUF_SRV)
            | (encode_lv_kind(kind) << LV_KIND_SHIFT)
            | pool_bits
    }

    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub(super) fn new_placed_buf(
        pool_idx: Option<u32>,
        buf_shadow: Option<std::sync::Arc<crate::shadow::Shadow>>,
        buf_start: u64,
        buf_len: u64,
        at: u32,
        twin: bool,
        exact: bool,
        frame: u64,
        pinned: u64,
        stride_word: u32,
        unordered: bool,
    ) -> Self {
        let (kind, is_buffer_srv) = if unordered {
            (Some(victory_shader::ResourceType::Uav), false)
        } else {
            (Some(victory_shader::ResourceType::Srv), true)
        };
        let cold = unordered.then(|| {
            Box::new(ListViewCold {
                view: None,
                kept: None,
                ready: (0, 0, false),
                ready_uav: (0, false, false),
                tabled: None,
                tabled_rec: u64::MAX,
            })
        });
        Self {
            buf_shadow,
            buf_start,
            buf_len,
            cold,
            pinned,
            ready_buf: 0,
            at_plus_one: std::num::NonZeroU32::new(at + 1).expect("at < ListViews::SLOTS"),
            stride_word,
            last_used_frame: frame as u32,
            flags: Self::make_flags(twin, true, exact, !exact, !exact, false, is_buffer_srv, kind, pool_idx),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn new_full(
        view: Option<View>,
        buf_copy: Option<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)>,
        at: u32,
        twin: bool,
        is_buf: bool,
        exact: bool,
        placed_buf: bool,
        tex_gen: u64,
        cross_frame: bool,
        frame: u64,
        pinned: u64,
        stride_word: u32,
        kept: Kept,
        kind: Option<victory_shader::native::ResourceType>,
        texture: bool,
        is_buffer_srv: bool,
    ) -> Self {
        let need_cold = view.is_some() || kept.is_some() || !is_buf || !is_buffer_srv || texture;
        let cold = need_cold.then(|| {
            Box::new(ListViewCold {
                view,
                kept,
                ready: (0, 0, false),
                ready_uav: (0, false, false),
                tabled: None,
                tabled_rec: u64::MAX,
            })
        });
        let (buf_shadow, buf_start, buf_len, ready_buf) = match buf_copy {
            Some((s, start, len)) => (Some(s), start, len, 0),
            None if !is_buf => (None, tex_gen, frame, u64::MAX),
            None => (None, 0, 0, 0),
        };
        Self {
            buf_shadow,
            buf_start,
            buf_len,
            cold,
            pinned,
            ready_buf,
            at_plus_one: std::num::NonZeroU32::new(at + 1).expect("at < ListViews::SLOTS"),
            stride_word,
            last_used_frame: frame as u32,
            flags: Self::make_flags(
                twin,
                is_buf,
                exact,
                placed_buf,
                cross_frame,
                texture,
                is_buffer_srv,
                kind,
                None,
            ),
        }
    }

    #[inline]
    pub(super) fn at(&self) -> u32 {
        self.at_plus_one.get() - 1
    }

    #[inline]
    pub(super) fn is_twin(&self) -> bool {
        (self.flags & LV_TWIN) != 0
    }

    #[inline]
    pub(super) fn is_buf(&self) -> bool {
        (self.flags & LV_IS_BUF) != 0
    }

    #[inline]
    pub(super) fn is_exact(&self) -> bool {
        (self.flags & LV_EXACT) != 0
    }

    #[inline]
    pub(super) fn is_placed_buf(&self) -> bool {
        (self.flags & LV_PLACED_BUF) != 0
    }

    #[inline]
    pub(crate) fn is_texture(&self) -> bool {
        (self.flags & LV_TEXTURE) != 0
    }

    #[inline]
    pub(crate) fn is_buffer_srv(&self) -> bool {
        (self.flags & LV_IS_BUF_SRV) != 0
    }

    #[inline]
    pub(crate) fn kind(&self) -> Option<victory_shader::native::ResourceType> {
        decode_lv_kind((self.flags >> LV_KIND_SHIFT) & LV_KIND_MASK)
    }

    #[inline]
    pub(super) fn pool_idx(&self) -> Option<u32> {
        (self.flags >> LV_POOL_SHIFT).checked_sub(1)
    }

    #[inline]
    pub(crate) fn view_ref(&self) -> Option<&View> {
        self.cold.as_deref().and_then(|c| c.view.as_ref())
    }

    #[inline]
    pub(crate) fn buf_copy_arc<'a>(
        &'a self,
        pooled: Option<&'a std::sync::Arc<crate::shadow::Shadow>>,
    ) -> Option<(&'a std::sync::Arc<crate::shadow::Shadow>, u64, u64)> {
        pooled
            .or(self.buf_shadow.as_ref())
            .map(|s| (s, self.buf_start, self.buf_len))
    }

    #[inline]
    pub(crate) fn ready_buf(&self) -> u64 {
        self.ready_buf
    }

    #[inline]
    pub(crate) fn set_ready_buf(&mut self, epoch: u64) {
        self.ready_buf = epoch;
    }

    #[inline]
    pub(crate) fn ready(&self) -> (u64, usize, bool) {
        self.cold.as_deref().map_or((0, 0, false), |c| c.ready)
    }

    #[inline]
    pub(crate) fn set_ready(&mut self, val: (u64, usize, bool)) {
        self.cold_mut().ready = val;
    }

    #[inline]
    pub(crate) fn ready_uav(&self) -> (u64, bool, bool) {
        self.cold.as_deref().map_or((0, false, false), |c| c.ready_uav)
    }

    #[inline]
    pub(crate) fn set_ready_uav(&mut self, val: (u64, bool, bool)) {
        self.cold_mut().ready_uav = val;
    }

    #[inline]
    pub(crate) fn tabled(&self) -> Option<(u32, bool)> {
        self.cold.as_deref().and_then(|c| c.tabled)
    }

    #[inline]
    pub(crate) fn tabled_rec(&self) -> u64 {
        if !self.is_buf() {
            self.ready_buf
        } else {
            self.cold.as_deref().map_or(u64::MAX, |c| c.tabled_rec)
        }
    }

    #[inline]
    pub(crate) fn set_tabled(&mut self, tabled: Option<(u32, bool)>, rec: u64) {
        if !self.is_buf() {
            self.ready_buf = rec;
        }
        let cold = self.cold_mut();
        cold.tabled = tabled;
        cold.tabled_rec = rec;
    }

    #[inline]
    pub(super) fn cold_mut(&mut self) -> &mut ListViewCold {
        self.cold.get_or_insert_with(|| {
            Box::new(ListViewCold {
                view: None,
                kept: None,
                ready: (0, 0, false),
                ready_uav: (0, false, false),
                tabled: None,
                tabled_rec: u64::MAX,
            })
        })
    }

    #[allow(dead_code)]
    pub(super) fn to_listed(&self) -> Listed {
        Listed {
            kind: self.kind(),
            texture: self.is_texture(),
            is_buffer_srv: self.is_buffer_srv(),
            ready: self.ready(),
            ready_buf: self.ready_buf,
            ready_uav: self.ready_uav(),
            tabled: self.tabled(),
            tabled_rec: self.tabled_rec(),
        }
    }

    #[inline]
    pub(super) fn valid_for(&self, frame: u64, tex_gen: u64) -> bool {
        let f = self.flags;
        if (f & (LV_IS_BUF | LV_EXACT)) == LV_IS_BUF {
            return true;
        }
        if (f & LV_EXACT) != 0 {
            return u64::from(self.last_used_frame) + 1 >= frame;
        }
        // Non-buffer (texture) entries pack `tex_gen` in `buf_start` and
        // `made_frame` in `buf_len`, staying inside this single 64-byte line
        // without chasing `Box<ListViewCold>`.
        self.buf_start == tex_gen && ((f & LV_CROSS_FRAME) != 0 || self.buf_len == frame)
    }

    #[inline]
    pub(super) fn kept_ref_with<'a>(
        &'a self,
        pb_shadows: &'a [Option<PbShadowSlot>],
    ) -> Option<&'a ID3D12Resource> {
        if let Some(cold) = self.cold.as_deref()
            && let Some(k) = cold.kept.as_ref()
        {
            return Some(k);
        }
        if let Some(pidx) = self.pool_idx() {
            pb_shadows
                .get(pidx as usize)?
                .as_ref()
                .map(|slot| &slot.shadow.buffer)
        } else {
            self.buf_shadow.as_deref().map(|s| &s.buffer)
        }
    }
}

/// The descriptors a thread made for a frame/generation, by the record
/// they were made from, in a heap the card does not see.
///
/// The title's culling and lighting dispatches each bind a table of their own
/// that differs in one constant buffer, and the same thirty views beside it:
/// each was found, checked, made and brought up to date anew for every
/// dispatch, some 2,500 indirect dispatches in the one recording job the
/// frame waits for last (timeline waits-2: 24 of 65 ms). Keeping this cache
/// warm across lists within the same frame/generation avoids re-creating the
/// same ~40 global views on all ~440 command lists every frame.
///
/// `made` stores compact 16-byte `([u32; 3], u32)` index buckets into `entries`
/// so hash-table probes stay L2-resident across all 8 CCD1 list threads instead
/// of striding across 280-byte inline `ListView` structs.
/// Monotonic generation bumped whenever any thread's `ListViews::cbv_made`
/// resets (epoch bump or 65,536-slot wrap), validating cached direct handles.
#[inline]
pub(super) fn next_cbv_gen() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Direct CPU descriptor handle cached inside `draw::State::list_cbv_cache`
/// so repeat CBVs in the same command list bypass the second `views.cbv_made`
/// HashMap probe while remaining safe across thread migration and cache wraps.
#[derive(Clone, Copy, Default)]
pub(crate) struct CachedCbvHandle {
    pub(crate) heap_start: usize,
    pub(crate) cbv_gen: u64,
    pub(crate) handle_ptr: usize,
    pub(crate) pinned: u64,
}

/// Per-thread deduplicated strong `Arc<Shadow>` holder with non-atomic local
/// reference count so transient `placed_buf` entries share one `Arc` per
/// backing buffer without cross-core atomic `clone`/`drop` contention.
pub(super) struct PbShadowSlot {
    pub(super) shadow: std::sync::Arc<crate::shadow::Shadow>,
    pub(super) rc: u32,
}

/// Number of frame buckets in [`ListViews::pb_ring`]: two-tier TTL ring
/// (`PB_COLD_TTL = 4` frames for never-hit 1-shot dynamic ring-buffer offsets,
/// `PB_HOT_TTL = 48` frames for proven-reused views with `LV_EVER_HIT` set).
/// Cuts 8-thread Poisson premature eviction from ~13.5% (15f) to ~0.2% (48f)
/// while reclaiming 1-shot garbage in 4 frames (peak residency ~23% of 262,144).
pub(super) const PB_RING_LEN: usize = 64;
pub(super) const PB_COLD_TTL: u64 = 4;
pub(super) const PB_HOT_TTL: u64 = 48;
pub(super) const PB_HOT_LEN: usize = 16;
pub(super) const L1_MADE_LEN: usize = 4096;

/// Pure per-frame bucket selection for the 5-bucket placed-buffer eviction ring.
/// Returns the buckets (in order, up to 5) that can hold entries expiring at
/// `frame` given the previous frame `last_frame`.
#[inline]
pub(super) fn pb_ring_due_buckets(last_frame: u64, frame: u64) -> ([usize; PB_RING_LEN], usize) {
    let mut out = [0usize; PB_RING_LEN];
    if frame > last_frame {
        let delta = frame - last_frame;
        if delta < PB_RING_LEN as u64 {
            let n = delta as usize;
            for (i, slot) in out.iter_mut().enumerate().take(n) {
                *slot = ((last_frame + 1 + i as u64) % PB_RING_LEN as u64) as usize;
            }
            return (out, n);
        }
    }
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = i;
    }
    (out, PB_RING_LEN)
}

pub(super) struct ListViews {
    pub(super) recording: u64,
    pub(super) epoch: (u64, u64),
    pub(super) last_frame: u64,
    pub(super) heap: ID3D12DescriptorHeap,
    pub(super) step: usize,
    pub(super) start: usize,
    pub(super) next: u32,
    pub(super) made: std::collections::HashMap<u64, u32, std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    /// Direct-mapped 1024-entry L1D cache `(key, entry_idx)` ahead of `made`,
    /// eliding SwissTable probing for the ~85% hottest descriptors per thread.
    pub(super) l1_made: Box<[(u64, u32); L1_MADE_LEN]>,
    pub(super) entries: Vec<Option<ListView>>,
    /// Recycled `entries` indices freed by [`Self::remove`] so per-frame eviction
    /// of transient placed/exact views keeps `entries` compact and L2-resident
    /// instead of growing with `None` holes across epochs.
    pub(super) free_entries: Vec<u32>,
    /// Recycled single-slot CPU descriptor indices freed by [`Self::remove`]
    /// (always pushed after `PendingTableCopies::flush` so no queued copy
    /// references them). Prevents monotonic `next` exhaustion on 131,072 slots.
    pub(super) free_slots_1: Vec<u32>,
    /// Recycled 2-slot (twinned) CPU descriptor indices freed by [`Self::remove`].
    pub(super) free_slots_2: Vec<u32>,
    /// `(key, entry_idx)` pairs in `made` holding an `exact` `Arc<Shadow>`,
    /// pruned on frame change via direct `entries[idx]` indexing without hash lookups.
    pub(super) exact_keys: Vec<(u64, u32)>,
    /// 5-bucket generational ring of `(key, entry_idx)` pairs for transient
    /// placed-buffer views (`View::Placed`), indexed by `last_used_frame % 5`.
    /// Each frame advance scans only the single expiring bucket instead of all
    /// 5 frames' entries and never performs `swap_remove`.
    pub(super) pb_ring: [Vec<(u64, u32)>; PB_RING_LEN],
    /// Thread-local deduplicated `Arc<Shadow>` pool for non-exact `placed_buf`
    /// views with non-atomic local refcounts.
    pub(super) pb_shadows: Vec<Option<PbShadowSlot>>,
    pub(super) pb_shadow_map: std::collections::HashMap<usize, u32, std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    pub(super) pb_free_shadows: Vec<u32>,
    /// 16-entry MRU validity-span cache `(lo, hi, buf_end, pool_idx)` guarded
    /// by `pb_hot_gen == shadow::shadow_generations()` so hot cold-pb lookups
    /// skip `Weak::upgrade`, `SeqCst` fences, and cross-core `Arc` refcounts.
    pub(super) pb_hot: [(u64, u64, u64, u32); PB_HOT_LEN],
    pub(super) pb_hot_gen: (u64, u64),
    /// Cross-list per-thread CPU CBV descriptor cache backed by `[SLOTS .. SLOTS + CBV_SLOTS)`
    /// inside `heap`, storing `(slot, res_raw, pinned_stamp)` to elide COM creation,
    /// cross-list `PENDING_TABLE_COPIES` flushes, and repeated `DynamicPinRing` checks.
    pub(super) cbv_next: u32,
    pub(super) cbv_gen: u64,
    pub(super) cbv_made: std::collections::HashMap<(u64, u32), (u32, usize, u64), std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    /// Cross-list per-thread CPU cache for bounded root SRV/UAV raw buffer views
    /// backed by `[SLOTS + CBV_SLOTS .. SLOTS + CBV_SLOTS + RAW_SLOTS)` inside `heap`.
    /// Keyed by `(shadow_id, first_element, num_elements, is_uav)` -> `(slot, pinned_stamp)`.
    pub(super) raw_next: u32,
    pub(super) raw_made: std::collections::HashMap<(u64, u64, u64, bool), (u32, u64), std::hash::BuildHasherDefault<crate::host::AddressHash>>,
}

impl ListViews {
    pub(super) const SLOTS: u32 = 262_144;
    pub(super) const CBV_SLOTS: u32 = 65_536;
    pub(super) const RAW_SLOTS: u32 = 16_384;

    pub(super) fn new() -> Option<ListViews> {
        let host = host()?;
        // SAFETY: plain object creation.
        unsafe {
            let heap: ID3D12DescriptorHeap = host
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: Self::SLOTS + Self::CBV_SLOTS + Self::RAW_SLOTS,
                    ..Default::default()
                })
                .ok()?;
            let step = host.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
            let start = heap.GetCPUDescriptorHandleForHeapStart().ptr;
            Some(ListViews {
                recording: 0,
                epoch: (u64::MAX, 0),
                last_frame: u64::MAX,
                heap,
                step,
                start,
                next: 0,
                made: Default::default(),
                l1_made: Box::new([(0, u32::MAX); L1_MADE_LEN]),
                entries: Vec::new(),
                free_entries: Vec::new(),
                free_slots_1: Vec::new(),
                free_slots_2: Vec::new(),
                exact_keys: Vec::new(),
                pb_ring: std::array::from_fn(|_| Vec::new()),
                pb_shadows: Vec::new(),
                pb_shadow_map: Default::default(),
                pb_free_shadows: Vec::new(),
                pb_hot: [(0, 0, 0, u32::MAX); PB_HOT_LEN],
                pb_hot_gen: (0, 0),
                cbv_next: 0,
                cbv_gen: next_cbv_gen(),
                cbv_made: Default::default(),
                raw_next: 0,
                raw_made: Default::default(),
            })
        }
    }

    #[inline]
    pub(super) fn get(&self, key: u64) -> Option<&ListView> {
        let &idx = self.made.get(&key)?;
        self.entries.get(idx as usize)?.as_ref()
    }

    #[cfg(test)]
    #[inline]
    pub(super) fn get_mut(&mut self, key: u64) -> Option<&mut ListView> {
        let &idx = self.made.get(&key)?;
        self.entries.get_mut(idx as usize)?.as_mut()
    }

    #[inline]
    fn l1_slot(key: u64) -> usize {
        ((key.wrapping_mul(0x9E37_79B9_7F4A_7C15)) >> 52) as usize
    }

    #[inline]
    pub(super) fn get_mut_with_pool(
        &mut self,
        key: u64,
    ) -> Option<(&mut ListView, &[Option<PbShadowSlot>])> {
        let slot = Self::l1_slot(key);
        // SAFETY: `l1_slot` shifts a `u64` right by 52 bits, yielding `0..4096 == L1_MADE_LEN`.
        let (lk, lidx) = unsafe { *self.l1_made.get_unchecked(slot) };
        let idx = if lidx != u32::MAX && lk == key {
            lidx
        } else {
            let &idx = self.made.get(&key)?;
            // SAFETY: `slot < L1_MADE_LEN`.
            unsafe { *self.l1_made.get_unchecked_mut(slot) = (key, idx) };
            idx
        };
        let lv = self.entries.get_mut(idx as usize)?.as_mut()?;
        Some((lv, &self.pb_shadows))
    }

    #[inline]
    pub(super) fn acquire_pb_shadow(&mut self, shadow: std::sync::Arc<crate::shadow::Shadow>) -> u32 {
        let ptr = std::sync::Arc::as_ptr(&shadow) as usize;
        if let Some(&pidx) = self.pb_shadow_map.get(&ptr)
            && let Some(slot) = self.pb_shadows.get_mut(pidx as usize).and_then(Option::as_mut)
        {
            slot.rc += 1;
            return pidx;
        }
        let pidx = if let Some(free) = self.pb_free_shadows.pop() {
            self.pb_shadows[free as usize] = Some(PbShadowSlot { shadow, rc: 1 });
            free
        } else {
            let pidx = self.pb_shadows.len() as u32;
            self.pb_shadows.push(Some(PbShadowSlot { shadow, rc: 1 }));
            pidx
        };
        self.pb_shadow_map.insert(ptr, pidx);
        pidx
    }

    #[inline]
    pub(super) fn release_pb_shadow(&mut self, pidx: u32) {
        let Some(slot_opt) = self.pb_shadows.get_mut(pidx as usize) else {
            return;
        };
        let Some(slot) = slot_opt.as_mut() else {
            return;
        };
        if slot.rc > 1 {
            slot.rc -= 1;
            return;
        }
        let ptr = std::sync::Arc::as_ptr(&slot.shadow) as usize;
        self.pb_shadow_map.remove(&ptr);
        for h in &mut self.pb_hot {
            if h.3 == pidx {
                h.3 = u32::MAX;
            }
        }
        *slot_opt = None;
        self.pb_free_shadows.push(pidx);
    }

    #[inline]
    pub(super) fn resolve_pb_shadow(&mut self, address: u64, len: u64) -> Option<u32> {
        let end = address.checked_add(len.max(1))?;
        let gens = crate::shadow::shadow_generations();
        if self.pb_hot_gen != gens {
            self.pb_hot = [(0, 0, 0, u32::MAX); PB_HOT_LEN];
            self.pb_hot_gen = gens;
        }
        if len > 1 {
            for i in 0..PB_HOT_LEN {
                let (lo, hi, buf_end, pidx) = self.pb_hot[i];
                if pidx != u32::MAX && address >= lo && address < hi && end <= buf_end {
                    if let Some(slot) = self.pb_shadows.get_mut(pidx as usize).and_then(Option::as_mut) {
                        if i != 0 {
                            self.pb_hot[..=i].rotate_right(1);
                        }
                        crate::shadow::note_loose_hit(&slot.shadow, address, end);
                        slot.rc += 1;
                        if crate::watch::prof_refresh() {
                            PB_COLD_PROF[5].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        return Some(pidx);
                    }
                    self.pb_hot[i].3 = u32::MAX;
                }
            }
        }
        let (shadow, span) = crate::shadow::find_with_span(address, len)?;
        let pidx = self.acquire_pb_shadow(shadow);
        if len > 1
            && let Some((lo, hi, buf_end, span_gens)) = span
            && span_gens == self.pb_hot_gen
        {
            if let Some(pos) = self
                .pb_hot
                .iter()
                .position(|&(elo, ehi, eend, ep)| ep == pidx && elo == lo && ehi == hi && eend == buf_end)
            {
                if pos != 0 {
                    self.pb_hot[..=pos].rotate_right(1);
                }
            } else {
                self.pb_hot.rotate_right(1);
                self.pb_hot[0] = (lo, hi, buf_end, pidx);
            }
        }
        Some(pidx)
    }

    #[inline]
    pub(super) fn insert(&mut self, key: u64, val: ListView) -> (u32, Option<ListView>) {
        if let Some(&idx) = self.made.get(&key) {
            let prev = self.entries[idx as usize].replace(val);
            if let Some(ref old) = prev
                && let Some(pidx) = old.pool_idx()
            {
                self.release_pb_shadow(pidx);
            }
            self.l1_made[Self::l1_slot(key)] = (key, idx);
            return (idx, prev);
        }
        let idx = if let Some(free) = self.free_entries.pop() {
            self.entries[free as usize] = Some(val);
            free
        } else {
            let idx = self.entries.len() as u32;
            self.entries.push(Some(val));
            idx
        };
        self.made.insert(key, idx);
        self.l1_made[Self::l1_slot(key)] = (key, idx);
        (idx, None)
    }

    #[inline]
    pub(super) fn remove(&mut self, key: u64) -> Option<ListView> {
        let idx = self.made.remove(&key)?;
        let slot = Self::l1_slot(key);
        if self.l1_made[slot].0 == key {
            self.l1_made[slot] = (0, u32::MAX);
        }
        let old = self.entries.get_mut(idx as usize).and_then(Option::take);
        if let Some(ref lv) = old {
            if let Some(pidx) = lv.pool_idx() {
                self.release_pb_shadow(pidx);
            }
            self.free_entries.push(idx);
            if lv.is_twin() {
                self.free_slots_2.push(lv.at());
            } else {
                self.free_slots_1.push(lv.at());
            }
        }
        old
    }

    /// Peeks a CPU descriptor slot range (`1` or `2` contiguous slots) without
    /// consuming it yet. Returns `(slot_index, from_free_list)`.
    #[inline]
    pub(super) fn peek_slots(&self, twin: bool) -> Option<(u32, bool)> {
        if twin {
            if let Some(&at) = self.free_slots_2.last() {
                return Some((at, true));
            }
        } else if let Some(&at) = self.free_slots_1.last() {
            return Some((at, true));
        }
        let slots_needed = 1 + u32::from(twin);
        (self.next + slots_needed <= Self::SLOTS).then_some((self.next, false))
    }

    /// Commits the slot range previously returned by [`Self::peek_slots`].
    #[inline]
    pub(super) fn commit_slots(&mut self, twin: bool, from_free: bool) {
        if from_free {
            if twin {
                let _ = self.free_slots_2.pop();
            } else {
                let _ = self.free_slots_1.pop();
            }
        } else {
            self.next += 1 + u32::from(twin);
        }
    }

    #[inline]
    pub(super) fn clear_entries(&mut self) {
        self.next = 0;
        self.made.clear();
        self.l1_made.fill((0, u32::MAX));
        self.entries.clear();
        self.free_entries.clear();
        self.free_slots_1.clear();
        self.free_slots_2.clear();
        self.exact_keys.clear();
        for b in &mut self.pb_ring {
            b.clear();
        }
        self.pb_shadows.clear();
        self.pb_shadow_map.clear();
        self.pb_free_shadows.clear();
        self.pb_hot = [(0, 0, 0, u32::MAX); PB_HOT_LEN];
    }

    pub(super) fn slot(&self, i: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        debug_assert!(i < Self::SLOTS && !windows::core::Interface::as_raw(&self.heap).is_null());
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.start + i as usize * self.step }
    }

    pub(super) fn cbv_slot(&self, i: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        debug_assert!(i < Self::CBV_SLOTS && !windows::core::Interface::as_raw(&self.heap).is_null());
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.start + (Self::SLOTS + i) as usize * self.step }
    }

    pub(super) fn raw_slot(&self, i: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        debug_assert!(i < Self::RAW_SLOTS && !windows::core::Interface::as_raw(&self.heap).is_null());
        D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.start + (Self::SLOTS + Self::CBV_SLOTS + i) as usize * self.step,
        }
    }
}

thread_local! {
    pub(super) static LIST_VIEWS: std::cell::RefCell<Option<ListViews>> = const { std::cell::RefCell::new(None) };
}

/// The view the record `words` names, as this thread made it for `recording`.
#[allow(dead_code)]
pub(crate) fn listed_view(_recording: u64, words: [u32; 3]) -> Option<View> {
    let key = view_key(words);
    LIST_VIEWS.with(|views| {
        let views = views.borrow();
        let views = views.as_ref()?;
        views.get(key)?.view_ref().cloned()
    })
}

/// Runs `f` with a shared borrow of the cached [`View`] for `words`
/// without cloning it. Caller must not re-enter `LIST_VIEWS` from `f`.
#[allow(dead_code)]
pub(crate) fn with_listed_view<R>(
    _recording: u64,
    words: [u32; 3],
    f: impl FnOnce(&View) -> R,
) -> Option<R> {
    let key = view_key(words);
    LIST_VIEWS.with(|views| {
        let views = views.borrow();
        let views = views.as_ref()?;
        let made = views.get(key)?;
        Some(f(made.view_ref()?))
    })
}

/// Table-scoped read/write session over this thread's [`ListViews`], avoiding
/// per-entry `LIST_VIEWS` TLS borrows and atomic generation loads across a
/// `fresh_tables` hit pass.
pub(crate) struct ListedLookup<'a> {
    pub(super) views: Option<&'a mut ListViews>,
    pub(super) frame: u64,
    pub(super) tex_gen: u64,
}

impl ListedLookup<'_> {
    #[inline]
    pub(crate) fn with_entry<R>(
        &mut self,
        words: [u32; 3],
        f: impl FnOnce(&mut ListView, Option<&std::sync::Arc<crate::shadow::Shadow>>) -> R,
    ) -> Option<R> {
        let views = self.views.as_mut()?;
        let (made, pb_shadows) = views.get_mut_with_pool(view_key(words))?;
        if !made.valid_for(self.frame, self.tex_gen) {
            return None;
        }
        made.last_used_frame = self.frame as u32;
        made.flags |= LV_EVER_HIT;
        let pooled = made
            .pool_idx()
            .and_then(|pidx| pb_shadows.get(pidx as usize)?.as_ref().map(|slot| &slot.shadow));
        Some(f(made, pooled))
    }
}

/// Runs `f` with a [`ListedLookup`] holding one thread-local [`LIST_VIEWS`]
/// borrow and pre-fetched `(frame, epoch, tex_gen)` for a whole table pass.
/// Caller must not re-enter `LIST_VIEWS` from `f`.
pub(crate) fn with_listed_entries<R>(f: impl FnOnce(&mut ListedLookup<'_>) -> R) -> R {
    let frame = crate::frame::current();
    let epoch = list_views_generation(frame);
    let tex_gen = LIST_VIEWS_TEX_GEN.load(std::sync::atomic::Ordering::Acquire);
    LIST_VIEWS.with(|views| {
        let mut guard = views.borrow_mut();
        let active = guard.as_mut().filter(|v| v.epoch == epoch);
        let mut lookup = ListedLookup {
            views: active,
            frame,
            tex_gen,
        };
        f(&mut lookup)
    })
}

/// Runs `f` with a mutable borrow of the cached [`ListView`] in a single
/// thread-local `LIST_VIEWS` lookup. Caller must not re-enter `LIST_VIEWS` from `f`.
#[allow(dead_code)]
pub(crate) fn with_listed_entry<R>(
    words: [u32; 3],
    f: impl FnOnce(&mut ListView, Option<&std::sync::Arc<crate::shadow::Shadow>>) -> R,
) -> Option<R> {
    with_listed_entries(|lookup| lookup.with_entry(words, f))
}

/// Outcome of staging one fresh-table slot via [`FreshTableBatch::stage_listed_with`].
pub(crate) enum ListedOutcome {
    /// Descriptor staged from thread-local `ListViews` (or copied on raw-twin
    /// heaps); stride, `kept`, and `on_hit` are already updated.
    Hit,
    /// View is not cached in `ListViews` (e.g. `View::Constant`, RTAS, or
    /// `ListViews` full), returned directly so the caller skips a second
    /// `VIEW_SHARDS` lookup.
    Direct(View),
    /// Record has no valid view.
    Empty,
}

/// Thread-local cross-draw descriptor copy buffer coalescing up to 1024
/// contiguous fresh-table dynamic slots (matching `State::dynamic_slab`)
/// into a single `ID3D12Device::CopyDescriptors` call across draws in the
/// same thin command-list worker (`VICTORY_DEFER_TABLE_BATCH`, default on).
pub(super) struct PendingTableCopies {
    pub(super) device: Option<&'static ID3D12Device>,
    pub(super) host_id: u64,
    pub(super) dst_heap: Option<ID3D12DescriptorHeap>,
    pub(super) dst_start: D3D12_CPU_DESCRIPTOR_HANDLE,
    pub(super) chunk_start: u32,
    pub(super) chunk_len: u32,
    pub(super) stage_used: u32,
    pub(super) src: Vec<D3D12_CPU_DESCRIPTOR_HANDLE>,
}

impl PendingTableCopies {
    pub(super) const CHUNK: u32 = 1024;

    pub(super) const fn empty() -> Self {
        Self {
            device: None,
            host_id: 0,
            dst_heap: None,
            dst_start: D3D12_CPU_DESCRIPTOR_HANDLE { ptr: 0 },
            chunk_start: 0,
            chunk_len: 0,
            stage_used: 0,
            src: Vec::new(),
        }
    }

    pub(super) fn flush(&mut self) {
        let len = self.chunk_len;
        if len == 0 {
            self.stage_used = 0;
            return;
        }
        let dst_start = self.dst_start;
        let device = self.device;
        self.chunk_len = 0;
        self.stage_used = 0;
        let Some(device) = device else { return };
        if len == 1 {
            // SAFETY: `dst_start` lies in `self.dst_heap` (kept alive until
            // `flush_and_release`) and `self.src[0]` is a valid CPU descriptor.
            unsafe {
                device.CopyDescriptorsSimple(
                    1,
                    dst_start,
                    self.src[0],
                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                );
            }
        } else {
            let dst_count = len;
            // SAFETY: `dst_start..dst_start+len` lies in `self.dst_heap`, and
            // `self.src[..len]` are `len` valid non-shader-visible CPU descriptors
            // (range size = 1 each because `pSrcDescriptorRangeSizes` is `None`).
            unsafe {
                device.CopyDescriptors(
                    1,
                    &dst_start,
                    Some(&dst_count),
                    len,
                    self.src.as_ptr(),
                    None,
                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                );
            }
        }
    }

    /// Flushes any buffered copies and releases the cached COM heap reference
    /// (called at command-list close / end of thin worker chunk so the global
    /// `ID3D12DescriptorHeap` refcount is never hammered per-draw across CCD1).
    pub(super) fn flush_and_release(&mut self) {
        self.flush();
        self.dst_heap = None;
        self.host_id = 0;
    }

    #[inline(always)]
    pub(super) fn push_src(
        &mut self,
        host: &HostHeap,
        device: Option<&'static ID3D12Device>,
        index: u32,
        handle: D3D12_CPU_DESCRIPTOR_HANDLE,
    ) {
        let len = self.chunk_len;
        if len > 0
            && len < Self::CHUNK
            && self.host_id == host.id
            && index == self.chunk_start.wrapping_add(len)
        {
            #[cfg(feature = "diagnostics")]
            if let Some(w) = host.written.get(index as usize) {
                w.store(
                    crate::host::coarse_ms() as u32,
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
            // SAFETY: `push_src_slow` resizes `self.src` to `Self::CHUNK`
            // whenever `self.chunk_len` transitions from 0 to 1, and `len < Self::CHUNK`.
            unsafe { *self.src.get_unchecked_mut(len as usize) = handle };
            self.chunk_len = len + 1;
            return;
        }
        self.push_src_slow(host, device, index, handle);
    }

    #[cold]
    #[inline(never)]
    fn push_src_slow(
        &mut self,
        host: &HostHeap,
        device: Option<&'static ID3D12Device>,
        index: u32,
        handle: D3D12_CPU_DESCRIPTOR_HANDLE,
    ) {
        if self.chunk_len > 0 {
            self.flush();
        }
        self.device = device;
        if self.host_id != host.id || self.dst_heap.is_none() {
            self.host_id = host.id;
            self.dst_heap = Some(host.heap.clone());
        }
        self.dst_start = host.cpu(index);
        self.chunk_start = index;
        #[cfg(feature = "diagnostics")]
        if let Some(w) = host.written.get(index as usize) {
            w.store(
                crate::host::coarse_ms() as u32,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        if self.src.len() < Self::CHUNK as usize {
            self.src.resize(Self::CHUNK as usize, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: 0 });
        }
        self.src[0] = handle;
        self.chunk_len = 1;
    }

    #[inline]
    pub(super) fn alloc_stage(
        &mut self,
        host: &HostHeap,
        stage: Option<(usize, usize)>,
        index: u32,
    ) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
        let (stage_start, stage_step) = stage?;
        if self.stage_used == Self::CHUNK
            || (self.chunk_len > 0
                && (self.host_id != host.id
                    || self.chunk_len == Self::CHUNK
                    || index != self.chunk_start + self.chunk_len))
        {
            self.flush();
        }
        let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: stage_start + self.stage_used as usize * stage_step,
        };
        self.stage_used += 1;
        Some(handle)
    }
}

impl Drop for PendingTableCopies {
    fn drop(&mut self) {
        self.flush_and_release();
    }
}

thread_local! {
    pub(super) static PENDING_TABLE_COPIES: std::cell::RefCell<PendingTableCopies> =
        const { std::cell::RefCell::new(PendingTableCopies::empty()) };
    pub(super) static DEFER_TABLE_BATCH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(not(test))]
#[inline]
pub(super) fn defer_table_batch_enabled() -> bool {
    crate::toggled!("VICTORY_DEFER_TABLE_BATCH")
}

/// Enables or disables cross-draw descriptor copy batching on the current
/// thread (used by `list::thin` workers translating one command list from start
/// to close), returning the previous state.
#[cfg(not(test))]
#[inline]
pub(crate) fn set_defer_table_batch(defer: bool) -> bool {
    let want = defer && defer_table_batch_enabled();
    DEFER_TABLE_BATCH.replace(want)
}

/// Whether cross-draw batching is active on the current thread (`victory-list`
/// thin worker).
#[cfg(not(test))]
#[inline]
pub(crate) fn defer_table_batch_active() -> bool {
    DEFER_TABLE_BATCH.get()
}

/// Flushes any cross-draw staged fresh-table descriptor copies buffered on the
/// current thread into their destination shader-visible descriptor heap and
/// releases the cached heap reference. Must run before closing a command list
/// (`list::close`, `list::cut`, end of `list::thin::Recording::translate_on`).
#[inline]
pub(crate) fn flush_thread_table_batch() {
    let _ = PENDING_TABLE_COPIES.try_with(|cell| {
        cell.borrow_mut().flush_and_release();
    });
}

/// Lightweight per-table descriptor batcher backed by thread-local
/// [`PENDING_TABLE_COPIES`]: stages up to 256 contiguous fresh-table dynamic
/// slots (mixing `ListViews` cached SRVs/UAVs, per-draw CBVs, direct views,
/// and cached nulls) and coalesces them across consecutive draws in a thin
/// list worker into a single `ID3D12Device::CopyDescriptors` COM call when
/// `raw_twins == false`.
pub(crate) struct FreshTableBatch<'a> {
    pub(super) host: &'a HostHeap,
    pub(super) device: Option<&'static ID3D12Device>,
    pub(super) stage: Option<(usize, usize)>,
    pub(super) frame: u64,
    pub(super) cur_pin: u64,
    pub(super) epoch: (u64, u64),
    pub(super) tex_gen: u64,
    pub(super) write_strides: bool,
}

/// Hoisted invariant snapshot shared across all table misses within a single
/// `tables_with_written` call, avoiding repeated `frame::current()`,
/// `list_views_generation`, `LIST_VIEWS_TEX_GEN`, `staged_batch`, and `host()`
/// lookups on every fresh-table miss.
#[derive(Clone, Copy)]
pub(crate) struct TableBatchContext {
    pub(super) device: Option<&'static ID3D12Device>,
    pub(super) stage: Option<(usize, usize)>,
    pub(super) frame: u64,
    pub(super) epoch: (u64, u64),
    pub(super) tex_gen: u64,
}

impl TableBatchContext {
    #[inline]
    pub(crate) fn current() -> Self {
        let frame = crate::frame::current();
        Self {
            device: host().map(|h| &h.device),
            stage: staged_batch(false),
            frame,
            epoch: list_views_generation(frame),
            tex_gen: LIST_VIEWS_TEX_GEN.load(std::sync::atomic::Ordering::Acquire),
        }
    }

    #[inline]
    pub(crate) fn frame(&self) -> u64 {
        self.frame
    }
}

impl HostHeap {
    /// Begins a [`FreshTableBatch`] over contiguous dynamic slots in this heap.
    #[allow(dead_code)]
    pub(crate) fn begin_table_batch(&self) -> FreshTableBatch<'_> {
        self.begin_table_batch_with(TableBatchContext::current(), true)
    }

    /// Begins a [`FreshTableBatch`] using a pre-captured [`TableBatchContext`].
    /// When `write_strides` is false, skips Write-Combined `SLOT_STRIDES`
    /// stores on dynamic slots (`index >= self.count`) for stages that do not
    /// bind `SLOT_STRIDES` or `SLOT_TABLE_STRIDES`.
    #[inline]
    pub(crate) fn begin_table_batch_with(
        &self,
        ctx: TableBatchContext,
        write_strides: bool,
    ) -> FreshTableBatch<'_> {
        FreshTableBatch {
            host: self,
            device: ctx.device,
            stage: if !self.sampler && self.raw == 0 {
                ctx.stage
            } else {
                None
            },
            frame: ctx.frame,
            cur_pin: (self.id << 32) | (ctx.frame & 0xFFFF_FFFF),
            epoch: ctx.epoch,
            tex_gen: ctx.tex_gen,
            write_strides,
        }
    }

    /// Backfills `SLOT_STRIDES` for dynamic slot `index` from guest descriptor
    /// record `(words, handle)` when a `FreshTable` originally staged for a
    /// non-stride stage is later reused by a stage that binds `SLOT_STRIDES` or
    /// `SLOT_TABLE_STRIDES`.
    pub(crate) fn backfill_dynamic_stride(&self, index: u32, words: Option<[u32; 3]>, handle: u64) {
        if self.sampler || index < self.count {
            return;
        }
        let word = if let Some(words) = words {
            if let Some((_, size)) = crate::descriptor::constant_from_record(words) {
                if constant_bytes(size) > 0 {
                    victory_shader::emit::VIEW_CONSTANT
                } else {
                    0
                }
            } else {
                let key = view_key(words);
                let cached = LIST_VIEWS.with(|views_cell| {
                    views_cell
                        .borrow()
                        .as_ref()
                        .and_then(|v| v.get(key))
                        .map(|m| m.stride_word)
                });
                cached.unwrap_or_else(|| {
                    crate::descriptor::with_view_at(words[1], words[2], view_stride_word).unwrap_or(0)
                })
            }
        } else {
            crate::descriptor::view(handle).map_or(0, |v| view_stride_word(&v))
        };
        self.write_stride(index, word);
    }
}

/// Whole-table session holding one borrow of [`LIST_VIEWS`], [`DYNAMIC_PIN_TLS`],
/// and [`PENDING_TABLE_COPIES`] across all `0..n` slots of a freshly staged
/// descriptor table.
pub(crate) struct FreshTableSession<'a, 'b> {
    pub(super) batch: &'b mut FreshTableBatch<'a>,
    pub(super) views: Option<&'b mut ListViews>,
    pub(super) pin_tls: &'b mut (u64, u64, usize, FastSet<usize>),
    pub(super) pending: &'b mut PendingTableCopies,
}

impl<'a> FreshTableBatch<'a> {
    /// Runs `f` with a [`FreshTableSession`] that acquires [`LIST_VIEWS`],
    /// [`DYNAMIC_PIN_TLS`], and [`PENDING_TABLE_COPIES`] once for the entire
    /// descriptor table rather than once per slot.
    pub(crate) fn with_session<R>(
        &mut self,
        recording: u64,
        f: impl FnOnce(&mut FreshTableSession<'a, '_>) -> R,
    ) -> R {
        let frame = self.frame;
        let epoch = self.epoch;
        let sampler = self.host.sampler;
        PENDING_TABLE_COPIES.with(|pending_cell| {
            let mut pending_guard = pending_cell.borrow_mut();
            LIST_VIEWS.with(|views_cell| {
                let mut views_guard = views_cell.borrow_mut();
                if !sampler {
                    if views_guard.is_none() {
                        *views_guard = ListViews::new();
                    }
                    if let Some(views) = views_guard.as_mut() {
                        prepare_list_views(views, recording, frame, epoch, || pending_guard.flush());
                    }
                }
                DYNAMIC_PIN_TLS.with(|pin_cell| {
                    let mut pin_guard = pin_cell.borrow_mut();
                    let mut session = FreshTableSession {
                        batch: self,
                        views: if sampler { None } else { views_guard.as_mut() },
                        pin_tls: &mut pin_guard,
                        pending: &mut pending_guard,
                    };
                    f(&mut session)
                })
            })
        })
    }
}

#[inline]
pub(super) fn prepare_list_views(
    views: &mut ListViews,
    recording: u64,
    frame: u64,
    epoch: (u64, u64),
    mut on_evict: impl FnMut(),
) {
    if views.epoch != epoch {
        if crate::watch::prof_refresh() {
            LIST_COLD_KIND[4].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        on_evict();
        views.epoch = epoch;
        views.last_frame = frame;
        views.recording = recording;
        views.clear_entries();
        views.cbv_next = 0;
        views.cbv_gen = next_cbv_gen();
        views.cbv_made.clear();
        views.raw_next = 0;
        views.raw_made.clear();
    } else {
        let mut flushed = false;
        if views.last_frame != frame {
            if !views.exact_keys.is_empty() {
                // Keep exact placed-buffer entries that were hit on the previous
                // frame (`last_used_frame + 1 >= frame`) and evict idle transient
                // ring-buffer entries so `EXACT` recycles them promptly.
                let mut i = 0;
                while i < views.exact_keys.len() {
                    let (key, idx) = views.exact_keys[i];
                    let keep = views
                        .entries
                        .get(idx as usize)
                        .and_then(Option::as_ref)
                        .is_some_and(|v| v.is_exact() && u64::from(v.last_used_frame) + 1 >= frame);
                    if keep {
                        i += 1;
                    } else {
                        if !flushed {
                            on_evict();
                            flushed = true;
                        }
                        views.remove(key);
                        views.exact_keys.swap_remove(i);
                    }
                }
            }
            let (due_buckets, due_n) = pb_ring_due_buckets(views.last_frame, frame);
            let any_due = due_buckets[..due_n].iter().any(|&b| !views.pb_ring[b].is_empty());
            if any_due {
                let prof = crate::watch::prof_refresh();
                let ev_t = prof.then(std::time::Instant::now);
                let mut ev_total = 0u64;
                let mut ev_unused = 0u64;
                // Two-tier generational expiry ring (`PB_RING_LEN = 64`):
                // - Never-hit 1-shot dynamic ring-buffer views (`LV_EVER_HIT == 0`)
                //   expire after `PB_COLD_TTL` (4) frames so transient offsets never
                //   bloat the heap.
                // - Proven-reused views (`LV_EVER_HIT != 0`) re-home once to
                //   `(last_used_frame + PB_HOT_TTL) % PB_RING_LEN` (48-frame TTL),
                //   slashing 8-worker Poisson premature re-creations to ~0.2%.
                for &b in &due_buckets[..due_n] {
                    if views.pb_ring[b].is_empty() {
                        continue;
                    }
                    let mut bucket = std::mem::take(&mut views.pb_ring[b]);
                    for (key, idx) in bucket.drain(..) {
                        let next_bucket = views
                            .entries
                            .get(idx as usize)
                            .and_then(Option::as_ref)
                            .and_then(|v| {
                                if !v.is_placed_buf() {
                                    return None;
                                }
                                let ttl = if (v.flags & LV_EVER_HIT) != 0 { PB_HOT_TTL } else { PB_COLD_TTL };
                                let expiry = u64::from(v.last_used_frame) + ttl;
                                (expiry > frame).then_some((expiry as usize) % PB_RING_LEN)
                            });
                        if let Some(nb) = next_bucket {
                            if nb == b {
                                // Only possible on frame jump or non-monotonic frame;
                                // keep directly in `views.pb_ring[b]` after restore.
                                views.pb_ring[b].push((key, idx));
                            } else {
                                views.pb_ring[nb].push((key, idx));
                            }
                        } else {
                            if !flushed {
                                on_evict();
                                flushed = true;
                            }
                            if let Some(old) = views.remove(key)
                                && prof
                            {
                                ev_total += 1;
                                if (old.flags & LV_EVER_HIT) == 0 {
                                    ev_unused += 1;
                                }
                            }
                        }
                    }
                    if views.pb_ring[b].is_empty() {
                        views.pb_ring[b] = bucket;
                    } else {
                        bucket.append(&mut views.pb_ring[b]);
                        views.pb_ring[b] = bucket;
                    }
                }
                if let Some(t) = ev_t {
                    PB_COLD_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
                    if ev_total > 0 {
                        PB_COLD_PROF[3].fetch_add(ev_total, std::sync::atomic::Ordering::Relaxed);
                        PB_COLD_PROF[4].fetch_add(ev_unused, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
            // Periodic high-water mark sweep for non-placed entries idle > 64
            // frames so removing the 32-frame global wipe never leaks views.
            if (frame & 63) == 0 && views.made.len() > 16_384 {
                let stale_keys: Vec<u64> = views
                    .made
                    .iter()
                    .filter_map(|(&key, &idx)| {
                        let keep = views
                            .entries
                            .get(idx as usize)
                            .and_then(Option::as_ref)
                            .is_some_and(|v| u64::from(v.last_used_frame) + 64 >= frame);
                        (!keep).then_some(key)
                    })
                    .collect();
                if !stale_keys.is_empty() {
                    if !flushed {
                        on_evict();
                    }
                    for key in stale_keys {
                        views.remove(key);
                    }
                }
            }
            views.last_frame = frame;
        }
        // Keep `cbv_made` warm across recordings: CBV descriptors depend only
        // on `(gpu_va, bytes)` and recycled scratch chunks reuse the same GPU
        // VAs across lists, avoiding ~210 `PENDING_TABLE_COPIES` flushes and
        // redundant `CreateConstantBufferView` calls per frame.
        views.recording = recording;
    }
}

impl FreshTableSession<'_, '_> {
    #[inline]
    pub(crate) fn frame(&self) -> u64 {
        self.batch.frame
    }

    #[inline]
    pub(crate) fn flush(&mut self) {
        self.pending.flush();
    }

    #[inline]
    pub(super) fn pin_dynamic_ref(&mut self, resource: &ID3D12Resource, retired: &mut Vec<ID3D12Resource>) {
        self.batch.host.pin_dynamic_ref_with(
            self.batch.frame,
            resource,
            self.pin_tls,
            retired,
        );
    }

    #[inline]
    pub(crate) fn stage_listed_with(
        &mut self,
        words: [u32; 3],
        index: u32,
        retired: &mut Vec<ID3D12Resource>,
        on_hit: impl FnOnce(&mut ListView, Option<&std::sync::Arc<crate::shadow::Shadow>>, bool),
    ) -> ListedOutcome {
        if self.batch.host.sampler {
            return ListedOutcome::Empty;
        }
        let Some(views) = self.views.as_mut() else {
            return match crate::descriptor::view_at(words[1], words[2]) {
                Some(v) => ListedOutcome::Direct(v),
                None => ListedOutcome::Empty,
            };
        };
        let frame = self.batch.frame;
        let tex_gen = self.batch.tex_gen;
        let cur_pin = self.batch.cur_pin;
        let batched = self.batch.stage.is_some();
        let is_dynamic = index >= self.batch.host.count;
        let write_stride = !is_dynamic || self.batch.write_strides;
        let key = view_key(words);
        let (heap_start, heap_step) = (views.start, views.step);
        if let Some((made, pb_shadows)) = views.get_mut_with_pool(key)
            && made.valid_for(frame, tex_gen)
        {
            if made.last_used_frame != frame as u32 {
                made.last_used_frame = frame as u32;
                // Promote to `PB_HOT_TTL` (48 frames) ONLY on cross-frame reuse
                // so single-frame dynamic ring-buffer views hit multiple times
                // within one frame expire after `PB_COLD_TTL` (4 frames) instead
                // of bloating `views.made` out of L2 cache.
                made.flags |= LV_EVER_HIT;
            }
            let at = made.at();
            let src_h = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: heap_start + at as usize * heap_step,
            };
            let stride_word = made.stride_word;
            if batched {
                self.pending.push_src(self.batch.host, self.batch.device, index, src_h);
            } else {
                let twin = made.is_twin();
                let twins = self.batch.host.twins.get(index as usize).is_some();
                self.pending.flush();
                self.batch.host.copy_from(index, src_h);
                if twin && twins {
                    let twin_h = D3D12_CPU_DESCRIPTOR_HANDLE {
                        ptr: heap_start + (at + 1) as usize * heap_step,
                    };
                    self.batch.host.copy_from(self.batch.host.raw + index, twin_h);
                    self.batch.host.twins[index as usize]
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                } else if twins {
                    self.batch.host.clear_twin(index);
                }
            }
            if write_stride {
                self.batch.host.write_stride(index, stride_word);
            }
            if is_dynamic {
                if made.pinned != cur_pin {
                    if let Some(res) = made.kept_ref_with(pb_shadows) {
                        self.batch.host.pin_dynamic_ref_with(
                            frame,
                            res,
                            self.pin_tls,
                            retired,
                        );
                    }
                    made.pinned = cur_pin;
                }
            } else {
                let kept_ref = made.kept_ref_with(pb_shadows);
                let slab_pin = made
                    .buf_shadow
                    .as_ref()
                    .filter(|s| s.is_exact_slab())
                    .cloned();
                self.batch
                    .host
                    .keep_ref_slab_batched(index, kept_ref, slab_pin, retired);
            }
            let pooled = made
                .pool_idx()
                .and_then(|pidx| pb_shadows.get(pidx as usize)?.as_ref().map(|slot| &slot.shadow));
            on_hit(made, pooled, true);
            return ListedOutcome::Hit;
        }
        let twins = self.batch.host.twins.get(index as usize).is_some();
        // Zero-copy fast path for inline `PLACED` buffer views (~95% of all
        // cold `ListViews` misses): reads `&'static Shape` directly from
        // `SHAPE_PAGES` without copying 116-byte `Shape` or 128-byte `View::Placed`.
        if let Some((unordered, address, len, desc10)) = crate::descriptor::placed_buffer_ref(words[1], words[2])
            && len > 0
        {
            let twin = twins;
            let prof_pb = crate::watch::prof_refresh();
            let (at, from_free) = match views.peek_slots(twin) {
                Some(s) => s,
                None => {
                    if prof_pb {
                        LIST_COLD_KIND[5].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    self.pending.flush();
                    views.clear_entries();
                    (0, false)
                }
            };
            let twin_slot = twin.then(|| views.slot(at + 1));
            let pb_t0 = prof_pb.then(std::time::Instant::now);
            let slot_h = views.slot(at);
            let resolved = views.resolve_pb_shadow(address, len).and_then(|pidx| {
                let copy = {
                    let base_shadow = views.pb_shadows[pidx as usize].as_ref()?.shadow.as_ref();
                    if unordered {
                        buffer_uav_copy_with_shadow(base_shadow, address, len, uav_desc(desc10), slot_h, twin_slot)
                    } else {
                        buffer_srv_copy_with_shadow(base_shadow, address, len, srv_desc(desc10), slot_h, twin_slot)
                    }
                };
                match copy {
                    Some((exact_override, start, view_len))
                        if view_len > 0 && start >= address && start - address < len =>
                    {
                        Some((pidx, exact_override, start, view_len))
                    }
                    _ => {
                        views.release_pb_shadow(pidx);
                        None
                    }
                }
            });
            if let Some(t) = pb_t0 {
                PB_COLD_PROF[0].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
            }
            if let Some((pidx, exact_override, start, view_len)) = resolved {
                views.commit_slots(twin, from_free);
                let stride_word = buffer_words_stride_word(unordered, desc10);
                if prof_pb {
                    LIST_COLD_KIND[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                let (entry_pool, owned_shadow) = if let Some(exact_sh) = exact_override {
                    views.release_pb_shadow(pidx);
                    (None, Some(exact_sh))
                } else if pidx <= LV_POOL_MAX {
                    (Some(pidx), None)
                } else {
                    let sh = views.pb_shadows[pidx as usize]
                        .as_ref()
                        .expect("pooled shadow live")
                        .shadow
                        .clone();
                    views.release_pb_shadow(pidx);
                    (None, Some(sh))
                };
                let (exact, is_exact_slab) = if let Some(ref sh) = owned_shadow {
                    (sh.is_exact(), sh.is_exact_slab())
                } else {
                    let sh = views.pb_shadows[entry_pool.expect("pooled") as usize]
                        .as_ref()
                        .expect("pooled shadow live")
                        .shadow
                        .as_ref();
                    (sh.is_exact(), sh.is_exact_slab())
                };
                if exact && prof_pb {
                    LIST_COLD_KIND[6].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                if batched {
                    self.pending.push_src(self.batch.host, self.batch.device, index, slot_h);
                } else {
                    self.pending.flush();
                    self.batch.host.copy_from(index, slot_h);
                    if twin && twins {
                        self.batch
                            .host
                            .copy_from(self.batch.host.raw + index, views.slot(at + 1));
                        self.batch.host.twins[index as usize]
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                    } else if twins {
                        self.batch.host.clear_twin(index);
                    }
                }
                if write_stride {
                    self.batch.host.write_stride(index, stride_word);
                }
                let pinned = {
                    let sh_ref: &crate::shadow::Shadow = if let Some(ref sh) = owned_shadow {
                        sh
                    } else {
                        views.pb_shadows[entry_pool.expect("pooled") as usize]
                            .as_ref()
                            .expect("pooled shadow live")
                            .shadow
                            .as_ref()
                    };
                    if is_dynamic {
                        self.batch
                            .host
                            .pin_dynamic_ref_with(frame, &sh_ref.buffer, self.pin_tls, retired);
                        cur_pin
                    } else {
                        let slab_pin = is_exact_slab.then(|| {
                            owned_shadow.clone().unwrap_or_else(|| {
                                views.pb_shadows[entry_pool.expect("pooled") as usize]
                                    .as_ref()
                                    .expect("pooled shadow live")
                                    .shadow
                                    .clone()
                            })
                        });
                        self.batch
                            .host
                            .keep_ref_slab_batched(index, Some(&sh_ref.buffer), slab_pin, retired);
                        0
                    }
                };
                let mut entry = ListView::new_placed_buf(
                    entry_pool,
                    owned_shadow,
                    start,
                    view_len,
                    at,
                    twin,
                    exact,
                    frame,
                    pinned,
                    stride_word,
                    unordered,
                );
                {
                    let pooled = entry_pool
                        .and_then(|ep| views.pb_shadows.get(ep as usize)?.as_ref().map(|s| &s.shadow));
                    on_hit(&mut entry, pooled, false);
                }
                let ins_t0 = prof_pb.then(std::time::Instant::now);
                let (idx, prev) = views.insert(key, entry);
                let prev_exact = prev.as_ref().is_some_and(ListView::is_exact);
                let prev_placed_buf = prev.as_ref().is_some_and(ListView::is_placed_buf);
                if exact {
                    if !prev_exact {
                        views.exact_keys.push((key, idx));
                    }
                } else if !prev_placed_buf {
                    views.pb_ring[((frame + PB_COLD_TTL) as usize) % PB_RING_LEN].push((key, idx));
                }
                if let Some(t) = ins_t0 {
                    PB_COLD_PROF[1].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
                }
                return ListedOutcome::Hit;
            }
        }
        enum ColdStage {
            Direct(View),
            Built {
                entry: ListView,
                exact: bool,
                is_placed_buf: bool,
            },
        }
        // Build `ListView` under `with_view_at` so object-backed `*resource`
        // pointers stay live against concurrent `descriptor::forget`, then
        // release the `VIEW_SHARDS` read guard BEFORE calling `on_hit`.
        // `on_hit` calls `HostHeap::mirror_after` -> `mirror_inner` ->
        // `self.made.lock` -> `with_view_at`, which deadlocks under a
        // writer-preferring `RwLock` if a concurrent `descriptor::forget`
        // queues `shard_write` on the same shard.
        let Some(staged) = crate::descriptor::with_view_at(words[1], words[2], |view| {
            if matches!(view, View::Constant(..)) || tlas_view_va(view).is_some() {
                return ColdStage::Direct(view.clone());
            }
            let twin = twins && twinned(view);
            let (at, from_free) = match views.peek_slots(twin) {
                Some(s) => s,
                None => {
                    if crate::watch::prof_refresh() {
                        LIST_COLD_KIND[5].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    // Flush any staged handles pointing into `views.heap` before recycling slot 0.
                    self.pending.flush();
                    views.clear_entries();
                    (0, false)
                }
            };
            let twin_slot = twin.then(|| views.slot(at + 1));
            let Some((kept, buf_copy)) = make_twinned_listed(view, views.slot(at), twin_slot) else {
                return ColdStage::Direct(view.clone());
            };
            views.commit_slots(twin, from_free);
            let stride_word = view_stride_word(view);
            let placed_buf_kind = match view {
                View::Placed(unordered, r, _) if r[0] == 1 => Some(*unordered),
                _ => None,
            };
            let is_placed_buf = placed_buf_kind.is_some();
            let is_buf = is_placed_buf
                || buf_copy.is_some()
                || matches!(
                    view,
                    View::Shader(r, _) | View::Unordered(r, _, _)
                        if crate::resource::buffer_bytes(*r as crate::object::This).is_some()
                );
            let texture = !is_buf && is_texture_view(view);
            if crate::watch::prof_refresh() {
                let placed = matches!(view, View::Placed(..));
                let idx = (usize::from(placed) << 1) | usize::from(is_buf);
                LIST_COLD_KIND[idx].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            let exact = buf_copy.as_ref().is_some_and(|(s, _, _)| s.is_exact());
            if exact && crate::watch::prof_refresh() {
                LIST_COLD_KIND[6].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            let cross_frame =
                !exact && (is_buf || matches!(view, View::Shader(..) | View::Unordered(..)));
            let (kind, is_buffer_srv) = match placed_buf_kind {
                Some(false) => (Some(victory_shader::ResourceType::Srv), true),
                Some(true) => (Some(victory_shader::ResourceType::Uav), false),
                None => (
                    crate::draw::view_kind(view),
                    is_buf && is_buffer_srv_view(view),
                ),
            };
            if batched {
                self.pending.push_src(self.batch.host, self.batch.device, index, views.slot(at));
            } else {
                self.pending.flush();
                self.batch.host.copy_from(index, views.slot(at));
                if twin && twins {
                    self.batch
                        .host
                        .copy_from(self.batch.host.raw + index, views.slot(at + 1));
                    self.batch.host.twins[index as usize]
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                } else if twins {
                    self.batch.host.clear_twin(index);
                }
            }
            if write_stride {
                self.batch.host.write_stride(index, stride_word);
            }
            let kept_ref = kept
                .as_ref()
                .or_else(|| buf_copy.as_ref().map(|(s, _, _)| &s.buffer));
            let pinned = if is_dynamic {
                if let Some(res) = kept_ref {
                    self.batch.host.pin_dynamic_ref_with(
                        frame,
                        res,
                        self.pin_tls,
                        retired,
                    );
                }
                cur_pin
            } else {
                let slab_pin = buf_copy
                    .as_ref()
                    .filter(|(s, _, _)| s.is_exact_slab())
                    .map(|(s, _, _)| s.clone());
                self.batch
                    .host
                    .keep_ref_slab_batched(index, kept_ref, slab_pin, retired);
                0
            };
            let stored_view = buf_copy.is_none().then(|| view.clone());
            let entry = ListView::new_full(
                stored_view,
                buf_copy,
                at,
                twin,
                is_buf,
                exact,
                !exact && is_placed_buf,
                tex_gen,
                cross_frame,
                frame,
                pinned,
                stride_word,
                kept,
                kind,
                texture,
                is_buffer_srv,
            );
            ColdStage::Built {
                entry,
                exact,
                is_placed_buf,
            }
        }) else {
            return ListedOutcome::Empty;
        };
        match staged {
            ColdStage::Direct(v) => ListedOutcome::Direct(v),
            ColdStage::Built {
                mut entry,
                exact,
                is_placed_buf,
            } => {
                on_hit(&mut entry, None, false);
                let (idx, prev) = views.insert(key, entry);
                let prev_exact = prev.as_ref().is_some_and(ListView::is_exact);
                let prev_placed_buf = prev.as_ref().is_some_and(ListView::is_placed_buf);
                if exact {
                    if !prev_exact {
                        views.exact_keys.push((key, idx));
                    }
                } else if is_placed_buf && !prev_placed_buf {
                    views.pb_ring[((frame + PB_COLD_TTL) as usize) % PB_RING_LEN].push((key, idx));
                }
                ListedOutcome::Hit
            }
        }
    }

    /// Lock-free direct CPU handle fast path for repeat table CBVs: skips the
    /// second `views.cbv_made` HashMap probe when `ListViews` is still on the
    /// same thread, same `cbv_gen`, and same `(host.id, frame)` pin stamp.
    #[inline]
    pub(crate) fn constant_handle_at(
        &mut self,
        index: u32,
        size: u32,
        cached: CachedCbvHandle,
    ) -> bool {
        if cached.handle_ptr == 0
            || self.batch.device.is_none()
            || self.batch.stage.is_none()
            || index < self.batch.host.count
        {
            return false;
        }
        let Some(views) = self.views.as_ref() else {
            return false;
        };
        let cur_pin = (self.batch.host.id << 32) | (self.batch.frame & 0xFFFF_FFFF);
        if views.start != cached.heap_start || views.cbv_gen != cached.cbv_gen || cached.pinned != cur_pin {
            return false;
        }
        self.pending.push_src(
            self.batch.host,
            self.batch.device,
            index,
            D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cached.handle_ptr },
        );
        if self.batch.write_strides {
            let bytes = constant_bytes(size);
            self.batch.host.write_stride(
                index,
                if bytes > 0 {
                    victory_shader::emit::VIEW_CONSTANT
                } else {
                    0
                },
            );
        }
        true
    }

    /// Lock-free repeat-CBV fast path: stages an already-built & already-pinned
    /// CBV descriptor from `views.cbv_made` without touching `HostList::deferred()`
    /// or `ID3D12Resource`. Returns `None` if not cached/pinned so the caller
    /// falls back to `list.with_constants_held(...)` + `constant_at(...)`.
    #[inline]
    pub(crate) fn constant_cached_at(
        &mut self,
        index: u32,
        gpu: u64,
        size: u32,
        res_raw: usize,
    ) -> Option<CachedCbvHandle> {
        if self.batch.device.is_none() || self.batch.stage.is_none() || index < self.batch.host.count {
            return None;
        }
        let views = self.views.as_ref()?;
        let bytes = constant_bytes(size);
        let cur_pin = (self.batch.host.id << 32) | (self.batch.frame & 0xFFFF_FFFF);
        let &(slot, prev_res, pinned) = views.cbv_made.get(&(gpu, bytes))?;
        if prev_res != res_raw || pinned != cur_pin {
            return None;
        }
        let h = views.cbv_slot(slot);
        let out = CachedCbvHandle {
            heap_start: views.start,
            cbv_gen: views.cbv_gen,
            handle_ptr: h.ptr,
            pinned: cur_pin,
        };
        self.pending.push_src(self.batch.host, self.batch.device, index, h);
        if self.batch.write_strides {
            self.batch.host.write_stride(
                index,
                if bytes > 0 {
                    victory_shader::emit::VIEW_CONSTANT
                } else {
                    0
                },
            );
        }
        Some(out)
    }

    #[inline]
    pub(crate) fn constant_at(
        &mut self,
        index: u32,
        buffer: &ID3D12Resource,
        gpu: u64,
        size: u32,
        retired: &mut Vec<ID3D12Resource>,
    ) -> Option<CachedCbvHandle> {
        if let Some(device) = self.batch.device
            && self.batch.stage.is_some()
        {
            let bytes = constant_bytes(size);
            let is_dynamic = index >= self.batch.host.count;
            let cur_pin = (self.batch.host.id << 32) | (self.batch.frame & 0xFFFF_FFFF);
            let res_raw = windows::core::Interface::as_raw(buffer) as usize;
            let mut need_pin = !is_dynamic;
            let mut cached_handle = None;
            let src_h = if let Some(views) = self.views.as_mut() {
                if let Some((slot, prev_res, pinned)) = views.cbv_made.get_mut(&(gpu, bytes)) {
                    let s = *slot;
                    if !need_pin && (*prev_res != res_raw || *pinned != cur_pin) {
                        *prev_res = res_raw;
                        *pinned = cur_pin;
                        need_pin = true;
                    }
                    let h = views.cbv_slot(s);
                    if is_dynamic {
                        cached_handle = Some(CachedCbvHandle {
                            heap_start: views.start,
                            cbv_gen: views.cbv_gen,
                            handle_ptr: h.ptr,
                            pinned: cur_pin,
                        });
                    }
                    Some(h)
                } else {
                    if views.cbv_next >= ListViews::CBV_SLOTS {
                        self.pending.flush();
                        views.cbv_next = 0;
                        views.cbv_gen = next_cbv_gen();
                        views.cbv_made.clear();
                    }
                    let slot = views.cbv_next;
                    views.cbv_next = slot + 1;
                    let h = views.cbv_slot(slot);
                    let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
                        BufferLocation: gpu,
                        SizeInBytes: bytes,
                    };
                    // SAFETY: valid CPU-only CBV slot inside this thread's `ListViews::heap`.
                    unsafe { device.CreateConstantBufferView(Some(&desc), h) };
                    views.cbv_made.insert((gpu, bytes), (slot, res_raw, if is_dynamic { cur_pin } else { 0 }));
                    if is_dynamic {
                        cached_handle = Some(CachedCbvHandle {
                            heap_start: views.start,
                            cbv_gen: views.cbv_gen,
                            handle_ptr: h.ptr,
                            pinned: cur_pin,
                        });
                    }
                    need_pin = true;
                    Some(h)
                }
            } else if let Some(stage_h) = self.pending.alloc_stage(self.batch.host, self.batch.stage, index) {
                let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
                    BufferLocation: gpu,
                    SizeInBytes: bytes,
                };
                // SAFETY: valid CPU-only staging slot in this thread's heap.
                unsafe { device.CreateConstantBufferView(Some(&desc), stage_h) };
                need_pin = true;
                Some(stage_h)
            } else {
                None
            };
            if let Some(h) = src_h {
                self.pending.push_src(self.batch.host, self.batch.device, index, h);
                if !is_dynamic || self.batch.write_strides {
                    self.batch.host.write_stride(
                        index,
                        if bytes > 0 {
                            victory_shader::emit::VIEW_CONSTANT
                        } else {
                            0
                        },
                    );
                }
                if need_pin {
                    if is_dynamic {
                        self.pin_dynamic_ref(buffer, retired);
                    } else {
                        self.batch.host.keep_ref_batched(index, Some(buffer), retired);
                    }
                }
                return cached_handle;
            }
        }
        self.pending.flush();
        self.batch.host.constant_at(index, buffer, gpu, size);
        None
    }

    #[inline]
    pub(crate) fn make_at(
        &mut self,
        index: u32,
        view: &View,
        retired: &mut Vec<ID3D12Resource>,
    ) {
        if let Some(stage_h) = self.pending.alloc_stage(self.batch.host, self.batch.stage, index) {
            let made = make_twinned_pinned(view, stage_h, None);
            let (kept, slab_pin) = match made {
                Some((k, pin)) => (Some(k), pin),
                None => (None, None),
            };
            let stand_in = if kept.is_none() {
                neutral_for(view, stage_h)
            } else {
                None
            };
            self.pending.push_src(self.batch.host, self.batch.device, index, stage_h);
            let is_dynamic = index >= self.batch.host.count;
            if !is_dynamic || self.batch.write_strides {
                self.batch
                    .host
                    .write_stride(index, if kept.is_some() { view_stride_word(view) } else { 0 });
            }
            let held = kept.flatten().or(stand_in);
            if is_dynamic {
                if let Some(res) = held.as_ref() {
                    self.pin_dynamic_ref(res, retired);
                }
            } else {
                self.batch
                    .host
                    .keep_slab_batched(index, held, slab_pin, retired);
            }
            return;
        }
        self.pending.flush();
        self.batch.host.make_at(index, view);
    }

    #[inline]
    pub(crate) fn make_null(&mut self, index: u32, retired: &mut Vec<ID3D12Resource>) {
        if self.batch.stage.is_some()
            && let Some(null_h) = cached_null_view()
        {
            self.pending.push_src(self.batch.host, self.batch.device, index, null_h);
            let is_dynamic = index >= self.batch.host.count;
            if !is_dynamic || self.batch.write_strides {
                self.batch.host.write_stride(index, 0);
            }
            if !is_dynamic
                || self.batch.host.kept_raw.get(index as usize).is_some_and(|h| {
                    h.load(std::sync::atomic::Ordering::Acquire) != 0
                })
            {
                self.batch.host.keep_ref_batched(index, None, retired);
            }
            return;
        }
        self.pending.flush();
        self.batch.host.make_null_with(index, Some(retired));
    }
}

impl FreshTableBatch<'_> {
    /// Flushes any staged contiguous descriptor run into the shader-visible heap.
    #[allow(dead_code)]
    pub(crate) fn flush(&mut self) {
        flush_thread_table_batch();
    }

    /// Finishes this table batch: flushes immediately unless cross-draw
    /// batching is active on the current thin list worker (which flushes
    /// automatically on slab boundary, eviction, or list close).
    #[inline]
    pub(crate) fn finish(self) {
        if !DEFER_TABLE_BATCH.get() {
            flush_thread_table_batch();
        }
    }

    /// Stages slot `index` from thread-local `ListViews` if `words` is cacheable,
    /// running `on_hit` directly on the cached or freshly created `(view, buf_copy, listed, was_hit)`
    /// inside the single `LIST_VIEWS` borrow so callers skip follow-up `LIST_VIEWS`
    /// hash lookups.
    #[allow(dead_code)]
    pub(crate) fn stage_listed_with(
        &mut self,
        recording: u64,
        words: [u32; 3],
        index: u32,
        retired: &mut Vec<ID3D12Resource>,
        on_hit: impl FnOnce(&mut ListView, Option<&std::sync::Arc<crate::shadow::Shadow>>, bool),
    ) -> ListedOutcome {
        self.with_session(recording, |session| {
            session.stage_listed_with(words, index, retired, on_hit)
        })
    }

    /// Stages a CBV at dynamic slot `index`.
    #[allow(dead_code)]
    pub(crate) fn constant_at(
        &mut self,
        index: u32,
        buffer: &ID3D12Resource,
        gpu: u64,
        size: u32,
        retired: &mut Vec<ID3D12Resource>,
    ) {
        PENDING_TABLE_COPIES.with(|pending_cell| {
            let mut pending = pending_cell.borrow_mut();
            if let (Some(device), Some(stage_h)) =
                (self.device, pending.alloc_stage(self.host, self.stage, index))
            {
                let bytes = constant_bytes(size);
                let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
                    BufferLocation: gpu,
                    SizeInBytes: bytes,
                };
                // SAFETY: valid CPU-only staging slot in this thread's heap.
                unsafe { device.CreateConstantBufferView(Some(&desc), stage_h) };
                pending.push_src(self.host, self.device, index, stage_h);
                self.host.write_stride(
                    index,
                    if bytes > 0 {
                        victory_shader::emit::VIEW_CONSTANT
                    } else {
                        0
                    },
                );
                if index >= self.host.count {
                    self.host.pin_dynamic_ref(buffer, retired);
                } else {
                    self.host.keep_ref_batched(index, Some(buffer), retired);
                }
                return;
            }
            pending.flush();
            self.host.constant_at(index, buffer, gpu, size);
        });
    }

    /// Stages a non-listed view (e.g. RTAS/TLAS or `ListViews` overflow) at `index`.
    #[allow(dead_code)]
    pub(crate) fn make_at(
        &mut self,
        index: u32,
        view: &View,
        retired: &mut Vec<ID3D12Resource>,
    ) {
        PENDING_TABLE_COPIES.with(|pending_cell| {
            let mut pending = pending_cell.borrow_mut();
            if let Some(stage_h) = pending.alloc_stage(self.host, self.stage, index) {
                let made = make_twinned_pinned(view, stage_h, None);
                let (kept, slab_pin) = match made {
                    Some((k, pin)) => (Some(k), pin),
                    None => (None, None),
                };
                let stand_in = if kept.is_none() {
                    neutral_for(view, stage_h)
                } else {
                    None
                };
                pending.push_src(self.host, self.device, index, stage_h);
                self.host
                    .write_stride(index, if kept.is_some() { view_stride_word(view) } else { 0 });
                let held = kept.flatten().or(stand_in);
                if index >= self.host.count {
                    if let Some(res) = held.as_ref() {
                        self.host.pin_dynamic_ref(res, retired);
                    }
                } else {
                    self.host.keep_slab_batched(index, held, slab_pin, retired);
                }
                return;
            }
            pending.flush();
            self.host.make_at(index, view);
        });
    }

    /// Stages a cached null descriptor at dynamic slot `index`.
    #[allow(dead_code)]
    pub(crate) fn make_null(&mut self, index: u32, retired: &mut Vec<ID3D12Resource>) {
        PENDING_TABLE_COPIES.with(|pending_cell| {
            let mut pending = pending_cell.borrow_mut();
            if self.stage.is_some()
                && let Some(null_h) = cached_null_view()
            {
                pending.push_src(self.host, self.device, index, null_h);
                self.host.write_stride(index, 0);
                if index < self.host.count
                    || self.host.kept_raw.get(index as usize).is_some_and(|h| {
                        h.load(std::sync::atomic::Ordering::Acquire) != 0
                    })
                {
                    self.host.keep_ref_batched(index, None, retired);
                }
                return;
            }
            pending.flush();
            self.host.make_null_with(index, Some(retired));
        });
    }
}

impl Drop for FreshTableBatch<'_> {
    fn drop(&mut self) {
        if !DEFER_TABLE_BATCH.get() {
            flush_thread_table_batch();
        }
    }
}

