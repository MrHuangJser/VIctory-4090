//! Host DXR acceleration-structure arenas, BLAS pools, liveness tracking,
//! descriptor/instance table rings, and synchronous init queue extracted from `hwrt.rs`.

use super::*;

// ---------------------------------------------------------------------------
// Host DXR Acceleration Structure Manager
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum AsKind {
    Blas,
    Tlas,
}

/// Lifetime-segregated BLAS suballocation arena class:
/// - `Staging`: ephemeral pre-compaction static builds (`!allow_update && !compact_dest`);
///   drains within ~2 frames as `drain_auto_compact` compacts or promotes survivors.
/// - `Update`: long-lived dynamic `ALLOW_UPDATE` BLASes (never compacted).
/// - `Compact`: permanent compacted/promoted static BLASes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ArenaKind {
    Staging,
    Update,
    Compact,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) enum GeomKey {
    Triangles {
        flags: i32,
        has_transform: bool,
        index_format: i32,
        vertex_format: i32,
        index_count: u32,
        vertex_count: u32,
        /// Require identical host IB VA so index topology cannot change under
        /// a DXR 1.1 `PERFORM_UPDATE` refit.
        index_buffer: u64,
    },
    Aabbs {
        flags: i32,
        count: u64,
    },
}

pub(super) fn geom_keys_from_descs(geoms: &[D3D12_RAYTRACING_GEOMETRY_DESC]) -> Vec<GeomKey> {
    geoms
        .iter()
        .map(|g| {
            if g.Type == D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES {
                // SAFETY: `Type == TRIANGLES`.
                let tri = unsafe { &g.Anonymous.Triangles };
                GeomKey::Triangles {
                    flags: g.Flags.0,
                    has_transform: tri.Transform3x4 != 0,
                    index_format: tri.IndexFormat.0,
                    vertex_format: tri.VertexFormat.0,
                    index_count: tri.IndexCount,
                    vertex_count: tri.VertexCount,
                    index_buffer: tri.IndexBuffer,
                }
            } else {
                // SAFETY: `Type == PROCEDURAL_PRIMITIVE_AABBS`.
                let aabb = unsafe { &g.Anonymous.AABBs };
                GeomKey::Aabbs {
                    flags: g.Flags.0,
                    count: aabb.AABBCount,
                }
            }
        })
        .collect()
}

/// Zero-allocation parity check between a cached BLAS's [`GeomKey`] slice and
/// incoming DXR geometry descriptors (hot path for every per-frame BLAS refit).
pub(super) fn geom_keys_match(keys: &[GeomKey], geoms: &[D3D12_RAYTRACING_GEOMETRY_DESC]) -> bool {
    if keys.len() != geoms.len() {
        return false;
    }
    keys.iter().zip(geoms).all(|(k, g)| {
        if g.Type == D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES {
            // SAFETY: `Type == TRIANGLES`.
            let tri = unsafe { &g.Anonymous.Triangles };
            matches!(
                *k,
                GeomKey::Triangles {
                    flags,
                    has_transform,
                    index_format,
                    vertex_format,
                    index_count,
                    vertex_count,
                    index_buffer,
                } if flags == g.Flags.0
                    && has_transform == (tri.Transform3x4 != 0)
                    && index_format == tri.IndexFormat.0
                    && vertex_format == tri.VertexFormat.0
                    && index_count == tri.IndexCount
                    && vertex_count == tri.VertexCount
                    && index_buffer == tri.IndexBuffer
            )
        } else {
            // SAFETY: `Type == PROCEDURAL_PRIMITIVE_AABBS`.
            let aabb = unsafe { &g.Anonymous.AABBs };
            matches!(
                *k,
                GeomKey::Aabbs { flags, count }
                    if flags == g.Flags.0 && count == aabb.AABBCount
            )
        }
    })
}

/// Monotonic instance-count bucket for caching TLAS `PrebuildInfo` sizing.
#[inline]
pub(super) fn tlas_prebuild_bucket(n: u32) -> u32 {
    if n == 0 {
        0
    } else if n <= 256 {
        n.checked_next_multiple_of(64).unwrap_or(n)
    } else {
        n.checked_next_multiple_of(256).unwrap_or(n)
    }
}

pub(super) struct PreparedBlas<'a> {
    pub(super) dest_va: u64,
    pub(super) source_va: u64,
    #[cfg(feature = "diagnostics")]
    pub(super) is_rehydrate: bool,
    pub(super) was_update_req: bool,
    pub(super) flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS,
    pub(super) geoms: Vec<D3D12_RAYTRACING_GEOMETRY_DESC>,
    pub(super) patches: Vec<(usize, u8)>,
    pub(super) postbuild: &'a [(u64, u32)],
}

pub(super) struct ReadyBlas<'a> {
    pub(super) dest_va: u64,
    #[cfg(feature = "diagnostics")]
    pub(super) is_rehydrate: bool,
    pub(super) was_update_req: bool,
    pub(super) is_refit: bool,
    pub(super) flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS,
    pub(super) geoms: Vec<D3D12_RAYTRACING_GEOMETRY_DESC>,
    pub(super) dest_as: AsLease,
    pub(super) src_as: Option<Arc<HostAs>>,
    pub(super) source_gpu_va: u64,
    pub(super) scratch_off: u64,
    pub(super) postbuild: &'a [(u64, u32)],
}

/// Per-TLAS retention state for evicted/replaced BLASes:
/// - `build_seq`: submission-ordered sequence number of the TLAS's latest build.
/// - `referenced`: once that build's `g_seen` readback lands (fence-driven),
///   the exact set of host BLAS GPU VAs that build emitted (`None` while the
///   readback is in flight or when the build could not be sampled).
/// - `graveyard`: BLASes removed from the submitted map that this TLAS's latest
///   build may still reference, deduplicated by host GPU VA.
#[derive(Default)]
pub(super) struct TlasHold {
    pub(super) build_seq: u64,
    pub(super) referenced: Option<HashSet<u64>>,
    pub(super) graveyard: HashMap<u64, Arc<HostAs>>,
}

pub(super) struct HostAs {
    pub(super) kind: AsKind,
    pub(super) buffer: ID3D12Resource,
    pub(super) gpu_va: u64,
    pub(super) size: u64,
    /// Backing `ID3D12Resource` GPU VA bounds `[base, base + width)` used by
    /// [`Outside`] to reject out-of-range BLAS addresses before TLAS remap.
    pub(super) buf_range: (u64, u64),
    pub(super) allow_update: bool,
    pub(super) base_flags: i32,
    pub(super) update_scratch: u64,
    pub(super) geom_keys: Vec<GeomKey>,
    pub(super) num_descs: u32,
    /// [`now_ms`] when it was last built, refitted or (BLAS) named by a sampled
    /// TLAS on the card ([`HwRtManager::harvest`]); a TLAS: when it was last built.
    pub(super) seen_ms: AtomicU64,
    /// TLAS only: exact referenced BLAS set and graveyard for structures let go
    /// while this TLAS's last build may still name them.
    pub(super) hold: Mutex<TlasHold>,
    /// The console address it was made for (`VICTORY_HW_RT_CHECK` reports).
    pub(super) console_va: u64,
    /// Why it left the map ([`check`]'s reasons; 0: it did not, or otherwise).
    pub(super) let_go: AtomicU8,
    /// TLAS only: [`crate::host::now_us`] of the last list that binds it for
    /// tracing ([`tlas_in_use`], `VICTORY_HW_RT_CHECK`).
    pub(super) traced_us: AtomicU64,
    /// True once a list that built (or pre-initialised) this buffer has been
    /// submitted in host queue order: prevents unbuilt buffers from being
    /// refitted across lists or published to earlier frames' TLAS builds.
    pub(super) submitted: AtomicBool,
    /// True once `execute_copy` aliased this `HostAs` under another key:
    /// immutable thereafter so in-place rebuilds/refits allocate a fresh buffer.
    pub(super) shared_copy: AtomicBool,
    /// Active command-list recordings writing into this buffer (`AsLease`).
    pub(super) recording_use: AtomicU32,
    /// Non-zero ring sequence assigned when `emit_postbuild_batch` copied this
    /// BLAS's `COMPACTED_SIZE` into `pool.compact_rb` (`slot = seq & (COMPACT_SLOTS - 1)`).
    pub(super) compact_seq: AtomicU64,
    /// Host submission number of the command list that emitted the `compact_seq`
    /// readback copy (`0` until submitted; safe to read once `finished >= compact_sub`).
    pub(super) compact_sub: AtomicU64,
    /// Which lifetime-segregated arena/pool owns this BLAS slice so drop
    /// returns it to the matching arena/pool without cross-contaminating
    /// ephemeral pre-compaction builds with long-lived dynamic or static BLASes.
    pub(super) arena_kind: ArenaKind,
    /// When `Some((chunk_idx, offset))`, this BLAS slice was suballocated from
    /// [`BlasArena::arena_for(self.arena_kind)`] and returns directly to that
    /// chunk's coalescing free-list on drop so freed holes are reused and
    /// completely drained arenas are released.
    pub(super) arena_slot: Option<(usize, u64)>,
}

impl HostAs {
    pub(super) fn stamp(&self) {
        self.seen_ms.fetch_max(now_ms(), Ordering::Relaxed);
    }

    /// True iff `[gpu_va, gpu_va + size)` lies strictly inside the backing
    /// `ID3D12Resource`'s GPU virtual address range `buf_range`.
    #[inline]
    pub(super) fn gpu_va_in_bounds(&self) -> bool {
        let (from, to) = self.buf_range;
        from < to
            && self.gpu_va >= from
            && self.gpu_va < to
            && self.gpu_va.checked_add(self.size).is_some_and(|end| end <= to)
    }
}

/// Tracks BLAS table entries whose GPU VA falls outside the backing buffer's
/// `[from, to)` range (`instances::OUTSIDE` guard). Rate-limited to once every
/// 30 seconds so malformed addresses are logged without spamming.
#[derive(Default, Debug, PartialEq, Eq)]
pub(super) struct Outside {
    pub(super) count: usize,
    pub(super) first: u64,
}

impl Outside {
    #[inline]
    pub(super) fn look(&mut self, at: u64, size: u64, (from, to): (u64, u64)) -> bool {
        let ok = from < to
            && at >= from
            && at < to
            && at.checked_add(size).is_some_and(|end| end <= to);
        if !ok {
            if self.count == 0 {
                self.first = at;
            }
            self.count += 1;
        }
        ok
    }

    pub(super) fn say(&self, entries: usize) {
        const EVERY_US: u64 = 30_000_000;
        static SAID: AtomicU64 = AtomicU64::new(0);
        if self.count == 0 {
            return;
        }
        let now = crate::host::now_us().max(1);
        let due = |said: u64| (said == 0 || now.saturating_sub(said) >= EVERY_US).then_some(now);
        if SAID.fetch_update(Ordering::Relaxed, Ordering::Relaxed, due).is_ok() {
            tracing::warn!(
                outside = self.count,
                entries,
                first = format_args!("{:#x}", self.first),
                "hwrt: BLAS entries outside backing buffer range excluded from TLAS remap table"
            );
        }
    }
}

/// RAII lease marking a `HostAs` as actively being recorded into by one worker
/// thread so concurrent `VICTORY_THIN=1` translators never alias in-place writes.
pub(super) struct AsLease(pub(super) Arc<HostAs>);

impl AsLease {
    pub(super) fn acquire(entry: Arc<HostAs>) -> Self {
        entry.recording_use.fetch_add(1, Ordering::AcqRel);
        Self(entry)
    }

    /// Atomically claims exclusive in-place recording ownership under a shared
    /// `as_map.read()` lock without taking the global `as_map.write()` mutex.
    pub(super) fn try_acquire_exclusive(entry: &Arc<HostAs>) -> Option<Self> {
        if entry.shared_copy.load(Ordering::Acquire) {
            return None;
        }
        entry
            .recording_use
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        let lease = Self(entry.clone());
        if entry.shared_copy.load(Ordering::Acquire) {
            drop(lease);
            return None;
        }
        Some(lease)
    }
}

impl std::ops::Deref for AsLease {
    type Target = HostAs;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for AsLease {
    fn drop(&mut self) {
        self.0.recording_use.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Milliseconds since the first call: the clock of [`HostAs::seen_ms`].
pub(super) fn now_ms() -> u64 {
    static T0: OnceLock<std::time::Instant> = OnceLock::new();
    T0.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// A BLAS no sampled TLAS named and nothing built or refitted for this long is let
/// go (its build kept, so it is built again if a TLAS names it later);
/// `VICTORY_HW_RT_IDLE_S`, default 300 s (5 min, matching dakisback2 f2617c2 to
/// avoid dangling BLASes inside long-lived secondary TLASes and `remap_missed`
/// dropouts), 0: never (and no idle eviction).
pub(super) fn idle_ms() -> u64 {
    static MS: OnceLock<u64> = OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("VICTORY_HW_RT_IDLE_S")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(300)
            .saturating_mul(1000)
    })
}

/// Whether `VICTORY_HW_RT_IDLE_S` was explicitly set by the caller (bypassing
/// the default 1–1.5 GiB BVH headroom gate in [`HwRtManager::sweep`]).
pub(super) fn idle_ms_explicit() -> bool {
    static SET: OnceLock<bool> = OnceLock::new();
    *SET.get_or_init(|| {
        std::env::var("VICTORY_HW_RT_IDLE_S")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .is_some()
    })
}

/// Effective `(idle_ms, target_bvh)` for [`HwRtManager::sweep`]: keeps
/// unpressured BVH headroom at `1.5 GiB` and tightens to `900 MiB` under
/// `VramZone::Yellow/Red` or critical commit (with a `45 s` idle floor so
/// active driving BLASes never thrash while stale previous-chapter BLASes
/// reclaim `-500 to -750 MB` VRAM in long 4K sessions).
pub(super) fn effective_bvh_idle_ms_for_budget(
    configured_ms: u64,
    explicit: bool,
    pressured: bool,
    bvh_bytes: u64,
    _vram_budget: Option<u64>,
) -> (u64, u64) {
    const PRESSURE_IDLE_MS: u64 = 45_000;
    const OVER_HEADROOM_IDLE_MS: u64 = 90_000;
    let target_bvh: u64 = if pressured {
        900 << 20
    } else {
        1536 << 20
    };
    if explicit || configured_ms == 0 {
        return (configured_ms, target_bvh);
    }
    let effective = if pressured && bvh_bytes > target_bvh {
        configured_ms.min(PRESSURE_IDLE_MS)
    } else if bvh_bytes > target_bvh {
        configured_ms.min(OVER_HEADROOM_IDLE_MS)
    } else {
        configured_ms
    };
    (effective, target_bvh)
}

/// Effective `(idle_ms, target_bvh)` for [`HwRtManager::sweep`] using the
/// default 1 GiB (pressured) / 1.5 GiB (unpressured) headroom tiers.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn effective_bvh_idle_ms(
    configured_ms: u64,
    explicit: bool,
    pressured: bool,
    bvh_bytes: u64,
) -> (u64, u64) {
    effective_bvh_idle_ms_for_budget(configured_ms, explicit, pressured, bvh_bytes, None)
}

/// How often each TLAS (by its address) stamps BLAS liveness from its copied
/// instance table (`g_seen`). The GPU copy itself is fence-driven via
/// [`crate::host::submissions`] rather than a wall-clock delay.
pub(super) const SAMPLE_EVERY_MS: u64 = 150;
/// Readback buffers in flight at most (a sample is skipped when all are busy).
pub(super) const SAMPLE_SLOTS: usize = 32;
/// A TLAS neither built, bound for tracing nor live in any descriptor heap for
/// this long is evicted from `tlas_map` and retired with its graveyard intact.
pub(super) const STALE_TLAS_MS: u64 = 60_000;
/// Minimum TLAS host buffer allocation (1 MiB) so per-frame instance count
/// fluctuations rarely trigger TLAS buffer reallocation.
pub(super) const MIN_TLAS_BYTES: u64 = 1 << 20;

/// Whether `t` (a TLAS) was built or bound for tracing in the last
/// [`STALE_TLAS_MS`] (`now`: [`now_ms`]), or is currently bound in a live
/// shader-visible descriptor heap (`heap_tlases`).
pub(super) fn tlas_in_use(t: &HostAs, now: u64, heap_tlases: &HashSet<u64>) -> bool {
    if heap_tlases.contains(&t.console_va) {
        return true;
    }
    let traced = t.traced_us.load(Ordering::Relaxed);
    now.saturating_sub(t.seen_ms.load(Ordering::Relaxed)) <= STALE_TLAS_MS
        || (traced != 0 && crate::host::now_us().saturating_sub(traced) <= STALE_TLAS_MS * 1000)
}
/// Structures built again from kept builds per harvest at most.
pub(super) const REBUILDS_PER_HARVEST: usize = 256;

/// Shared state linking a recorded [`SeenSlot`] to its list's submission.
pub(super) struct SlotToken {
    /// Host submission number once submitted (`0`: still recording;
    /// `u64::MAX`: list abandoned without submitting).
    pub(super) submission: AtomicU64,
    /// Submission-ordered TLAS build sequence number assigned at submit.
    pub(super) build_seq: AtomicU64,
    /// [`crate::host::now_us`] at submission (for `VICTORY_HW_RT_CHECK`).
    pub(super) build_us: AtomicU64,
}

impl SlotToken {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            submission: AtomicU64::new(0),
            build_seq: AtomicU64::new(0),
            build_us: AtomicU64::new(0),
        })
    }
}

/// Held by the TLAS list's submit callback: marks the [`SeenSlot`] submitted
/// with its host submission number, or abandoned on drop if the list is never
/// submitted (preventing readback slot leaks).
pub(super) struct SlotCommit {
    pub(super) token: Arc<SlotToken>,
    pub(super) committed: AtomicBool,
}

impl SlotCommit {
    pub(super) fn new(token: Arc<SlotToken>) -> Self {
        Self {
            token,
            committed: AtomicBool::new(false),
        }
    }

    pub(super) fn commit(&self, submission: u64, build_seq: u64, build_us: u64) {
        self.token.build_seq.store(build_seq, Ordering::Relaxed);
        self.token.build_us.store(build_us, Ordering::Relaxed);
        self.token.submission.store(submission, Ordering::Release);
        self.committed.store(true, Ordering::Release);
    }
}

impl Drop for SlotCommit {
    fn drop(&mut self) {
        if !self.committed.load(Ordering::Acquire) {
            self.token.submission.store(u64::MAX, Ordering::Release);
        }
    }
}

/// One sampled TLAS build's instance BLAS addresses on their way back.
pub(super) struct SeenSlot {
    pub(super) rb: ID3D12Resource,
    pub(super) ptr: *const u64,
    pub(super) cap: u64,
    /// Instances copied (0: the slot is free).
    pub(super) n: u32,
    pub(super) recorded_ms: u64,
    /// The TLAS (console address) and weak ref to the host TLAS built.
    pub(super) tlas_va: u64,
    pub(super) tlas: Weak<HostAs>,
    /// Fence/submission state from the list's submit callback.
    pub(super) token: Option<Arc<SlotToken>>,
    /// Due a liveness sample ([`SAMPLE_EVERY_MS`]): its addresses stamp what they
    /// name. Others still prune `TlasHold::graveyard` and feed `VICTORY_HW_RT_CHECK`.
    pub(super) stamp: bool,
}

/// The liveness sampling's buffers and clocks ([`HwRtManager::harvest`]).
#[derive(Default)]
pub(super) struct Liveness {
    /// Where the remap shader writes the console and host BLAS address of every
    /// instance when sampling (UAV state between lists).
    pub(super) seen: Option<(ID3D12Resource, u64)>,
    pub(super) slots: Vec<SeenSlot>,
    /// TLAS address and when it was last liveness-stamped.
    pub(super) sampled: Vec<(u64, u64)>,
    /// The first and the last harvest that named a structure we have (0: none
    /// yet): nothing is let go for being idle unless sampling works.
    pub(super) first_ok_ms: u64,
    pub(super) last_ok_ms: u64,
    pub(super) last_sweep_ms: u64,
}

// SAFETY: D3D12 resources are free-threaded; the mapped pointers are only read
// under the `Mutex`.
unsafe impl Send for Liveness {}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for HostAs {}
// SAFETY: as above.
unsafe impl Sync for HostAs {}

/// Largest BLAS buffer pooled for reuse; larger BLASes remain dedicated.
pub(super) const BLAS_POOL_MAX_ITEM: u64 = 16 << 20;
/// Minimum dedicated BLAS pool bucket size (matches D3D12 64 KiB default-heap alignment).
pub(super) const BLAS_POOL_MIN_ITEM: u64 = 64 << 10;
/// Maximum idle VRAM retained in [`BLAS_POOL`] (build/dynamic slices) when VRAM is not pressured.
pub(super) const BLAS_POOL_MAX_BYTES: u64 = 192 << 20;
/// Maximum idle VRAM retained in [`COMPACT_POOL`] (compacted static slices) when VRAM is not pressured.
pub(super) const COMPACT_POOL_MAX_BYTES: u64 = 64 << 20;
/// Minimum submission lag before a dropped BLAS buffer may be overwritten or
/// released from [`BLAS_POOL`] / [`COMPACT_POOL`] (~3 frames of submissions).
pub(super) const BLAS_POOL_REUSE_LAG: u64 = 64;

/// Size of each shared D3D12 `DEFAULT` buffer used to suballocate BLASes (8 MiB).
/// Collapses ~3,000 committed WDDM kernel allocations into ~100 arena allocations
/// while halving worst-case per-chunk stranded tail compared to 16 MiB chunks.
pub(super) const BLAS_ARENA_BYTES: u64 = 8 << 20;
/// Minimum suballocated BLAS slice size (4 KiB: 16x smaller than committed 64 KiB
/// granularity while remaining 256-byte DXR-aligned and keeping bucket count bounded).
pub(super) const BLAS_ARENA_MIN_ITEM: u64 = 4 << 10;
/// Largest BLAS suballocated from a shared arena (4 MiB); larger BLASes use
/// dedicated committed buffers via [`blas_alloc_size`].
pub(super) const BLAS_ARENA_MAX_ITEM: u64 = 4 << 20;

pub(super) fn blas_alloc_size(need: u64) -> u64 {
    if need <= BLAS_POOL_MIN_ITEM {
        return BLAS_POOL_MIN_ITEM;
    }
    if need <= 128 << 10 {
        return 128 << 10;
    }
    if need <= BLAS_POOL_MAX_ITEM {
        // 64 KiB-aligned half-step buckets (192K, 256K, 384K, 512K, 768K, 1M, ...)
        // keep committed D3D12 default buffers page-aligned while cutting internal
        // slack and letting 40-50% BLAS compactions drop into smaller buckets.
        let p = need.next_power_of_two();
        let mid = p - (p >> 2);
        if need <= mid { mid } else { p }
    } else {
        need.next_multiple_of(BLAS_POOL_MIN_ITEM)
    }
}

pub(super) fn blas_poolable(size: u64) -> bool {
    (BLAS_POOL_MIN_ITEM..=BLAS_POOL_MAX_ITEM).contains(&size) && size == blas_alloc_size(size)
}

/// 256-byte-aligned half-step bucket size for suballocated BLAS slices
/// (`4K, 6K, 8K, 12K, 16K, 24K, 32K, 48K, 64K, 96K, 128K, 192K, ..., 4M`).
pub(super) fn blas_arena_size(need: u64) -> u64 {
    if need <= BLAS_ARENA_MIN_ITEM {
        return BLAS_ARENA_MIN_ITEM;
    }
    let p = need.next_power_of_two();
    let mid = p - (p >> 2);
    if need <= mid { mid } else { p }
}

/// Whether `size` is a valid pooled BLAS bucket (either an arena slice bucket
/// in `4 KiB..=4 MiB` or a dedicated committed bucket in `64 KiB..=16 MiB`).
#[cfg(test)]
pub(super) fn blas_slice_poolable(size: u64) -> bool {
    ((BLAS_ARENA_MIN_ITEM..=BLAS_ARENA_MAX_ITEM).contains(&size) && size == blas_arena_size(size))
        || blas_poolable(size)
}

/// One 16 MiB backing arena chunk with coalescing free-interval tracking.
pub(super) struct ArenaChunk<T> {
    pub(super) buffer: T,
    pub(super) base_va: u64,
    pub(super) free_bytes: u64,
    /// Coalesced free byte intervals (`offset -> len`), all 256-byte aligned.
    pub(super) free: BTreeMap<u64, u64>,
}

/// Fullest-chunk-first coalescing free-list allocator over fixed-size chunks
/// (`BLAS_ARENA_BYTES`). Freed slices rest in `resting` until `finished >=
/// ready_sub`, then coalesce back into their owning chunk's `BTreeMap`. Empty
/// chunks beyond `max_spares` are released immediately outside the lock, so
/// open-world BLAS churn never strands Swiss-cheese holes across 16 MiB arenas.
pub(super) struct ArenaPacker<T> {
    pub(super) chunks: Vec<Option<ArenaChunk<T>>>,
    /// Chunks currently being evacuated by sparse-chunk defragmentation:
    /// excluded from `alloc_existing` so new slices never re-pin them.
    pub(super) draining: HashSet<usize>,
    /// `(ready_sub, chunk_idx, offset, len)` awaiting GPU completion.
    pub(super) resting: VecDeque<(u64, usize, u64, u64)>,
    pub(super) last_ready_sub: u64,
    pub(super) resting_bytes: u64,
    pub(super) chunk_bytes: u64,
    pub(super) chunks_created: u64,
    pub(super) live_chunks: u64,
}

impl<T: Clone> ArenaPacker<T> {
    pub(super) fn new(chunk_bytes: u64) -> Self {
        Self {
            chunks: Vec::new(),
            draining: HashSet::new(),
            resting: VecDeque::new(),
            last_ready_sub: 0,
            resting_bytes: 0,
            chunk_bytes,
            chunks_created: 0,
            live_chunks: 0,
        }
    }

    /// Reclaims all resting slices with `ready_sub <= finished`, coalesces
    /// adjacent free intervals, and releases empty chunks above `max_spares`.
    /// Returns `(dropped_chunk_buffers, reclaimed_resting_bytes)`.
    pub(super) fn reclaim_ready(&mut self, finished: u64, max_spares: usize) -> (Vec<T>, u64) {
        let mut reclaimed = 0u64;
        while let Some(&(ready_sub, chunk_idx, offset, len)) = self.resting.front() {
            if ready_sub > finished {
                break;
            }
            self.resting.pop_front();
            self.resting_bytes = self.resting_bytes.saturating_sub(len);
            reclaimed = reclaimed.saturating_add(len);
            let Some(Some(chunk)) = self.chunks.get_mut(chunk_idx) else {
                continue;
            };
            let mut start = offset;
            let mut size = len;
            if let Some((&before, &before_len)) = chunk.free.range(..start).next_back()
                && before + before_len == start
            {
                chunk.free.remove(&before);
                start = before;
                size += before_len;
            }
            if let Some(after_len) = chunk.free.remove(&(start + size)) {
                size += after_len;
            }
            chunk.free.insert(start, size);
            chunk.free_bytes = chunk.free_bytes.saturating_add(len);
        }
        let mut empty_seen = 0usize;
        let mut dropped = Vec::new();
        for (idx, slot) in self.chunks.iter_mut().enumerate() {
            if slot.as_ref().is_some_and(|c| c.free_bytes == self.chunk_bytes) {
                self.draining.remove(&idx);
                empty_seen += 1;
                if empty_seen > max_spares
                    && let Some(chunk) = slot.take()
                {
                    self.live_chunks = self.live_chunks.saturating_sub(1);
                    dropped.push(chunk.buffer);
                }
            }
        }
        (dropped, reclaimed)
    }

    /// Selects a sparse chunk to evacuate (at least `min_free_bytes` free and
    /// enough aggregate free space in other non-draining chunks to absorb its
    /// live bytes without creating a new chunk). Returns an already-draining
    /// live chunk first so one victim finishes before another starts.
    pub(super) fn pick_draining_chunk(&mut self, min_free_bytes: u64) -> Option<usize> {
        self.draining.retain(|&idx| {
            self.chunks
                .get(idx)
                .and_then(Option::as_ref)
                .is_some_and(|c| c.free_bytes < self.chunk_bytes)
        });
        if let Some(&active) = self.draining.iter().min() {
            return Some(active);
        }
        if self.live_chunks < 3 {
            return None;
        }
        let mut total_free = 0u64;
        let mut best: Option<(u64, usize)> = None;
        for (idx, slot) in self.chunks.iter().enumerate() {
            let Some(c) = slot.as_ref() else { continue };
            total_free = total_free.saturating_add(c.free_bytes);
            if c.free_bytes >= min_free_bytes && c.free_bytes < self.chunk_bytes {
                let better = best.is_none_or(|(bf, bi)| c.free_bytes > bf || (c.free_bytes == bf && idx < bi));
                if better {
                    best = Some((c.free_bytes, idx));
                }
            }
        }
        let (victim_free, victim_idx) = best?;
        let victim_live = self.chunk_bytes.saturating_sub(victim_free);
        let other_free = total_free.saturating_sub(victim_free);
        if other_free < victim_live {
            return None;
        }
        self.draining.insert(victim_idx);
        Some(victim_idx)
    }

    /// Returns `(live_chunks, total_free_bytes, draining_chunks)` for telemetry.
    pub(super) fn stats(&self) -> (u64, u64, u64) {
        let mut free_bytes = 0u64;
        for c in self.chunks.iter().flatten() {
            free_bytes = free_bytes.saturating_add(c.free_bytes);
        }
        (self.live_chunks, free_bytes, self.draining.len() as u64)
    }

    /// Attempts to suballocate `size` bytes from the fullest existing live
    /// chunk that has a contiguous free interval `>= size`.
    #[allow(clippy::type_complexity)]
    pub(super) fn alloc_existing(
        &mut self,
        size: u64,
        finished: u64,
        max_spares: usize,
    ) -> (Option<(usize, u64, T, u64)>, Vec<T>, u64) {
        debug_assert!(size > 0 && size <= self.chunk_bytes && size.is_multiple_of(256));
        let (dropped, reclaimed) = self.reclaim_ready(finished, max_spares);
        // Fullest chunk first (fewest free_bytes >= size) so partially-used
        // chunks pack tightly and nearly-empty chunks drain and free.
        let best = self
            .chunks
            .iter()
            .enumerate()
            .filter_map(|(idx, slot)| {
                if self.draining.contains(&idx) {
                    return None;
                }
                let c = slot.as_ref()?;
                if c.free_bytes < size {
                    return None;
                }
                let (&off, &len) = c.free.iter().find(|&(_, &l)| l >= size)?;
                Some((c.free_bytes, idx, off, len))
            })
            .min_by_key(|&(free_bytes, idx, _, _)| (free_bytes, idx));
        let Some((_, idx, off, len)) = best else {
            return (None, dropped, reclaimed);
        };
        let chunk = self.chunks[idx].as_mut().expect("selected live arena chunk");
        chunk.free.remove(&off);
        if len > size {
            chunk.free.insert(off + size, len - size);
        }
        chunk.free_bytes -= size;
        let va = chunk.base_va + off;
        let buf = chunk.buffer.clone();
        (Some((idx, off, buf, va)), dropped, reclaimed)
    }

    /// Inserts a newly created chunk and carves `[0, size)` from it.
    pub(super) fn insert_chunk_and_alloc(&mut self, buffer: T, base_va: u64, size: u64) -> (usize, u64, T, u64) {
        debug_assert!(size > 0 && size <= self.chunk_bytes && size.is_multiple_of(256));
        let mut free = BTreeMap::new();
        let rem = self.chunk_bytes.saturating_sub(size);
        if rem > 0 {
            free.insert(size, rem);
        }
        let chunk = ArenaChunk {
            buffer: buffer.clone(),
            base_va,
            free_bytes: rem,
            free,
        };
        let idx = if let Some(pos) = self.chunks.iter().position(Option::is_none) {
            self.chunks[pos] = Some(chunk);
            self.draining.remove(&pos);
            pos
        } else {
            let pos = self.chunks.len();
            self.chunks.push(Some(chunk));
            pos
        };
        self.chunks_created += 1;
        self.live_chunks += 1;
        (idx, 0, buffer, base_va)
    }

    /// Allocates `size` bytes from an existing chunk or creates a new one via `create`.
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub(super) fn alloc_with<F>(
        &mut self,
        size: u64,
        finished: u64,
        max_spares: usize,
        create: F,
    ) -> Option<(usize, u64, T, u64, Vec<T>, u64)>
    where
        F: FnOnce(u64) -> Option<(T, u64)>,
    {
        let (hit, dropped, reclaimed) = self.alloc_existing(size, finished, max_spares);
        if let Some((idx, off, buf, va)) = hit {
            return Some((idx, off, buf, va, dropped, reclaimed));
        }
        let (buf, base_va) = create(self.chunks_created)?;
        let (idx, off, buf, va) = self.insert_chunk_and_alloc(buf, base_va, size);
        Some((idx, off, buf, va, dropped, reclaimed))
    }

    /// Schedules a freed slice `[offset, offset + size)` to return once GPU
    /// submissions reach `ready_sub`.
    pub(super) fn free(&mut self, chunk_idx: usize, offset: u64, size: u64, mut ready_sub: u64) {
        ready_sub = ready_sub.max(self.last_ready_sub);
        self.last_ready_sub = ready_sub;
        self.resting.push_back((ready_sub, chunk_idx, offset, size));
        self.resting_bytes = self.resting_bytes.saturating_add(size);
    }
}

pub(super) struct BlasArena {
    pub(super) label: &'static str,
    pub(super) packer: ArenaPacker<ID3D12Resource>,
}

// SAFETY: `ID3D12Resource` is free-threaded; accessed under `Mutex<BlasArena>`.
unsafe impl Send for BlasArena {}

impl BlasArena {
    pub(super) fn new(label: &'static str) -> Self {
        Self {
            label,
            packer: ArenaPacker::new(BLAS_ARENA_BYTES),
        }
    }

    pub(super) fn arena_for(kind: ArenaKind) -> &'static Mutex<Self> {
        match kind {
            ArenaKind::Staging => &BLAS_ARENA,
            ArenaKind::Update => &UPDATE_ARENA,
            ArenaKind::Compact => &COMPACT_ARENA,
        }
    }

    pub(super) fn pick_draining_chunk(arena: &Mutex<Self>, min_free_bytes: u64) -> Option<usize> {
        arena
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .packer
            .pick_draining_chunk(min_free_bytes)
    }

    pub(super) fn stats(arena: &Mutex<Self>) -> (u64, u64, u64) {
        arena
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .packer
            .stats()
    }

    /// Allocates `size` bytes from `arena`, dropping the mutex across
    /// `CreateCommittedResource` if a fresh 16 MiB chunk must be created.
    /// Returns `(chunk_idx, offset, buffer, gpu_va, reused_existing)`.
    pub(super) fn alloc(
        arena: &Mutex<Self>,
        device: &ID3D12Device,
        size: u64,
        finished: u64,
        max_spares: usize,
    ) -> Option<(usize, u64, ID3D12Resource, u64, bool)> {
        let (hit, dropped, reclaimed, label, chunk_bytes, next_idx) = {
            let mut guard = arena.lock().unwrap_or_else(|e| e.into_inner());
            let (hit, dropped, reclaimed) = guard.packer.alloc_existing(size, finished, max_spares);
            (
                hit,
                dropped,
                reclaimed,
                guard.label,
                guard.packer.chunk_bytes,
                guard.packer.chunks_created,
            )
        };
        if reclaimed > 0 {
            BVH_POOL_BYTES.fetch_sub(reclaimed, Ordering::Relaxed);
        }
        if !dropped.is_empty() {
            STATS[26].fetch_sub(dropped.len() as u64, Ordering::Relaxed);
            retire_resources(dropped);
        }
        if let Some((idx, off, buf, va)) = hit {
            return Some((idx, off, buf, va, true));
        }
        let fresh = create_default_buffer(
            device,
            chunk_bytes,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
            || format!("hwrt {label} arena #{next_idx} ({} MiB)", chunk_bytes >> 20),
        )
        .ok()?;
        // SAFETY: live resource.
        let base_va = unsafe { fresh.GetGPUVirtualAddress() };
        let (res, extra, dropped2, reclaimed2, grew) = {
            let mut guard = arena.lock().unwrap_or_else(|e| e.into_inner());
            let (hit2, dropped2, reclaimed2) = guard.packer.alloc_existing(size, finished, max_spares);
            if let Some(h) = hit2 {
                (h, Some(fresh), dropped2, reclaimed2, false)
            } else {
                let h = guard.packer.insert_chunk_and_alloc(fresh, base_va, size);
                (h, None, dropped2, reclaimed2, true)
            }
        };
        if reclaimed2 > 0 {
            BVH_POOL_BYTES.fetch_sub(reclaimed2, Ordering::Relaxed);
        }
        if grew {
            STATS[26].fetch_add(1, Ordering::Relaxed);
        }
        if !dropped2.is_empty() {
            STATS[26].fetch_sub(dropped2.len() as u64, Ordering::Relaxed);
            retire_resources(dropped2);
        }
        drop(extra);
        Some((res.0, res.1, res.2, res.3, !grew))
    }

    pub(super) fn free(arena: &Mutex<Self>, chunk_idx: usize, offset: u64, size: u64, ready_sub: u64) {
        arena
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .packer
            .free(chunk_idx, offset, size, ready_sub);
        BVH_POOL_BYTES.fetch_add(size, Ordering::Relaxed);
    }

    pub(super) fn trim(arena: &Mutex<Self>, finished: u64, max_spares: usize) -> Vec<ID3D12Resource> {
        let (dropped, reclaimed) = arena
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .packer
            .reclaim_ready(finished, max_spares);
        if reclaimed > 0 {
            BVH_POOL_BYTES.fetch_sub(reclaimed, Ordering::Relaxed);
        }
        if !dropped.is_empty() {
            STATS[26].fetch_sub(dropped.len() as u64, Ordering::Relaxed);
        }
        dropped
    }
}

pub(super) static BLAS_ARENA: std::sync::LazyLock<Mutex<BlasArena>> =
    std::sync::LazyLock::new(|| Mutex::new(BlasArena::new("staging")));
pub(super) static UPDATE_ARENA: std::sync::LazyLock<Mutex<BlasArena>> =
    std::sync::LazyLock::new(|| Mutex::new(BlasArena::new("update")));
pub(super) static COMPACT_ARENA: std::sync::LazyLock<Mutex<BlasArena>> =
    std::sync::LazyLock::new(|| Mutex::new(BlasArena::new("compact")));
/// Currently draining `UPDATE_ARENA` chunk index (`usize::MAX` when none).
/// Checked with a single `Relaxed` atomic load on the hot `PERFORM_UPDATE`
/// refit path so refits natively evacuate draining chunks out-of-place.
pub(super) static UPDATE_DRAIN_CHUNK: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(usize::MAX);

pub(super) struct PooledBlas {
    pub(super) ready_sub: u64,
    pub(super) size: u64,
    pub(super) buffer: ID3D12Resource,
    pub(super) gpu_va: u64,
    pub(super) from_arena: bool,
}

// SAFETY: D3D12 resources are free-threaded; accessed under `BLAS_POOL` mutex.
unsafe impl Send for PooledBlas {}

pub(super) struct BlasPool {
    pub(super) buckets: BTreeMap<u64, VecDeque<PooledBlas>>,
    pub(super) bytes: u64,
    pub(super) last_ready_sub: u64,
}

impl BlasPool {
    pub(super) const fn new() -> Self {
        Self {
            buckets: BTreeMap::new(),
            bytes: 0,
            last_ready_sub: 0,
        }
    }

    pub(super) fn take(&mut self, size: u64, finished: u64) -> Option<(ID3D12Resource, u64, u64, bool)> {
        // Exact bucket first, then fall back to the smallest ready half-step
        // bucket up to `2 * size` so finer 64 KiB buckets never fragment reuse.
        let max_size = size.saturating_mul(2).min(BLAS_POOL_MAX_ITEM);
        for (_, q) in self.buckets.range_mut(size..=max_size) {
            if q.front().is_some_and(|e| e.ready_sub <= finished) {
                let entry = q.pop_front()?;
                self.bytes = self.bytes.saturating_sub(entry.size);
                BVH_POOL_BYTES.fetch_sub(entry.size, Ordering::Relaxed);
                return Some((entry.buffer, entry.gpu_va, entry.size, entry.from_arena));
            }
        }
        None
    }

    pub(super) fn give(&mut self, mut entry: PooledBlas, cap: u64) -> Vec<ID3D12Resource> {
        let mut evicted = Vec::new();
        // Clamp `ready_sub` monotonically so shrinking `queue::queued()` never
        // orders a newer entry ahead of an older one in any bucket queue.
        entry.ready_sub = entry.ready_sub.max(self.last_ready_sub);
        self.last_ready_sub = entry.ready_sub;
        let sz = entry.size;
        self.bytes = self.bytes.saturating_add(sz);
        BVH_POOL_BYTES.fetch_add(sz, Ordering::Relaxed);
        self.buckets.entry(sz).or_default().push_back(entry);
        while self.bytes > cap {
            let oldest_bucket = self
                .buckets
                .iter()
                .filter_map(|(&bsize, q)| q.front().map(|e| (e.ready_sub, bsize)))
                .min_by_key(|&(sub, _)| sub)
                .map(|(_, bsize)| bsize);
            let Some(bsize) = oldest_bucket else {
                break;
            };
            if let Some(q) = self.buckets.get_mut(&bsize)
                && let Some(old) = q.pop_front()
            {
                self.bytes = self.bytes.saturating_sub(old.size);
                BVH_POOL_BYTES.fetch_sub(old.size, Ordering::Relaxed);
                evicted.push(old.buffer);
            }
        }
        evicted
    }

    pub(super) fn trim_ready(&mut self, finished: u64, target_bytes: u64) -> Vec<ID3D12Resource> {
        let mut dropped = Vec::new();
        if self.bytes <= target_bytes {
            return dropped;
        }
        // Pass 1: release ready dedicated committed buffers first — each frees
        // real VRAM immediately without stranding holes inside a 16 MiB arena.
        for q in self.buckets.values_mut() {
            let mut i = 0;
            while i < q.len() && self.bytes > target_bytes {
                if q[i].ready_sub <= finished && !q[i].from_arena {
                    if let Some(old) = q.remove(i) {
                        self.bytes = self.bytes.saturating_sub(old.size);
                        BVH_POOL_BYTES.fetch_sub(old.size, Ordering::Relaxed);
                        dropped.push(old.buffer);
                    }
                } else {
                    i += 1;
                }
            }
        }
        if self.bytes <= target_bytes {
            return dropped;
        }
        // Pass 2: for suballocated 16 MiB arena slices, only drop an arena's
        // ready slices when every remaining COM reference to that arena buffer
        // lives in ready pool entries (no live `HostAs`, no open packer chunk,
        // and no non-ready pool entry pins it). Dropping individual slices from
        // a still-live arena frees 0 bytes of VRAM and strands reusable holes.
        let mut ready_by_arena: HashMap<usize, (u32, ID3D12Resource)> = HashMap::new();
        for q in self.buckets.values() {
            for e in q.iter() {
                if e.from_arena && e.ready_sub <= finished {
                    let raw = windows::core::Interface::as_raw(&e.buffer) as usize;
                    ready_by_arena
                        .entry(raw)
                        .and_modify(|(cnt, _)| *cnt += 1)
                        .or_insert_with(|| (1, e.buffer.clone()));
                }
            }
        }
        let mut reclaimable_arenas: HashSet<usize> = HashSet::new();
        for (raw, (ready_cnt, sample)) in ready_by_arena {
            // `sample` holds one temporary COM reference during the probe.
            let total_refs = crate::host::references(&sample);
            if total_refs <= ready_cnt.saturating_add(1) {
                reclaimable_arenas.insert(raw);
            }
        }
        if reclaimable_arenas.is_empty() {
            return dropped;
        }
        for q in self.buckets.values_mut() {
            let mut i = 0;
            while i < q.len() {
                let raw = windows::core::Interface::as_raw(&q[i].buffer) as usize;
                if q[i].from_arena && q[i].ready_sub <= finished && reclaimable_arenas.contains(&raw) {
                    if let Some(old) = q.remove(i) {
                        self.bytes = self.bytes.saturating_sub(old.size);
                        BVH_POOL_BYTES.fetch_sub(old.size, Ordering::Relaxed);
                        dropped.push(old.buffer);
                    }
                } else {
                    i += 1;
                }
            }
        }
        dropped
    }
}

pub(super) static BLAS_POOL: Mutex<BlasPool> = Mutex::new(BlasPool::new());
pub(super) static COMPACT_POOL: Mutex<BlasPool> = Mutex::new(BlasPool::new());
pub(super) static BVH_BYTES: AtomicU64 = AtomicU64::new(0);
pub(super) static BVH_POOL_BYTES: AtomicU64 = AtomicU64::new(0);
pub(super) static DECODED_IB_BYTES: AtomicU64 = AtomicU64::new(0);

impl Drop for HostAs {
    fn drop(&mut self) {
        BVH_BYTES.fetch_sub(self.size, Ordering::Relaxed);
        if self.kind == AsKind::Blas && check_on() && self.submitted.load(Ordering::Acquire) {
            check::buried(self.gpu_va, self.console_va, self.size, self.let_go.load(Ordering::Relaxed));
        }
        if self.kind == AsKind::Blas
            && let Some((chunk_idx, offset)) = self.arena_slot
        {
            let (started, _) = crate::host::submissions();
            let lag = crate::host::bury_lag().max(BLAS_POOL_REUSE_LAG);
            let ready_sub = started
                .saturating_add(crate::queue::queued())
                .saturating_add(lag);
            let arena = BlasArena::arena_for(self.arena_kind);
            BlasArena::free(arena, chunk_idx, offset, self.size, ready_sub);
            return;
        }
        if self.kind == AsKind::Blas && blas_poolable(self.size) {
            let (started, _) = crate::host::submissions();
            let lag = crate::host::bury_lag().max(BLAS_POOL_REUSE_LAG);
            let ready_sub = started
                .saturating_add(crate::queue::queued())
                .saturating_add(lag);
            let entry = PooledBlas {
                ready_sub,
                size: self.size,
                buffer: self.buffer.clone(),
                gpu_va: self.gpu_va,
                from_arena: false,
            };
            let evicted = if self.arena_kind == ArenaKind::Compact {
                COMPACT_POOL
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .give(entry, COMPACT_POOL_MAX_BYTES)
            } else {
                BLAS_POOL
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .give(entry, BLAS_POOL_MAX_BYTES)
            };
            if !evicted.is_empty() {
                retire_resources(evicted);
            }
            return;
        }
        // Defer GPU resource release past in-flight submissions.
        retire_resource(self.buffer.clone());
    }
}

/// Number of versioned BLAS remap hash-table slots inside one persistent
/// [`TableRing`] upload buffer (`64` comfortably exceeds max in-flight relay
/// submissions so concurrent GPU flights never alias table memory).
pub(super) const TABLE_RING_SLOTS: usize = 64;
/// Minimum entries per ring slot (`16,384 × 16 B = 256 KiB/slot`, `16 MiB` total
/// in host RAM, covering up to 12,288 live BLASes with zero ring resizes).
pub(super) const TABLE_RING_MIN_CAP: u32 = 16_384;

pub(super) struct RingState {
    pub(super) last_version: u64,
    pub(super) last_cap: u32,
    pub(super) last_slot: usize,
    pub(super) slot_done_sub: [u64; TABLE_RING_SLOTS],
}

impl Default for RingState {
    fn default() -> Self {
        Self {
            last_version: 0,
            last_cap: 0,
            last_slot: TABLE_RING_SLOTS - 1,
            slot_done_sub: [0; TABLE_RING_SLOTS],
        }
    }
}

/// Persistent versioned GPU upload ring holding up to [`TABLE_RING_SLOTS`]
/// `console_va -> host_va` BLAS remap hash tables. Unchanged `as_map_version`
/// TLAS builds reuse the already-resident ring slot with zero `plane_upload`
/// allocation and zero 128–256 KiB WC `memcpy`.
pub(super) struct TableRing {
    pub(super) buffer: ID3D12Resource,
    pub(super) gpu_va: u64,
    pub(super) ptr: *mut [u64; 2],
    pub(super) slot_cap: u32,
    pub(super) state: Mutex<RingState>,
}

// SAFETY: `ID3D12Resource` is free-threaded, `ptr` is persistently mapped for
// the lifetime of `buffer`, and CPU writes to ring slots are serialized under
// `HwRtManager::blas_table` -> `TableRing::state` and gated on GPU completion.
unsafe impl Send for TableRing {}
// SAFETY: as above.
unsafe impl Sync for TableRing {}

/// Number of 8-byte `COMPACTED_SIZE` readback slots in `ScratchPool::compact_rb`
/// (`16,384 × 8 B = 128 KiB`, power of two for bitmask indexing).
pub(super) const COMPACT_SLOTS: usize = 16_384;

pub(super) struct ScratchPool {
    pub(super) scratch: Option<(ID3D12Resource, u64)>,
    pub(super) instances: Option<(ID3D12Resource, u64)>,
    pub(super) table_ring: Option<Arc<TableRing>>,
    pub(super) postbuild: ID3D12Resource,
    pub(super) compact_rb: Option<(ID3D12Resource, *const u64)>,
    pub(super) stats: ID3D12Resource,
    pub(super) stats_rb: Option<(ID3D12Resource, *const u32)>,
}

// SAFETY: D3D12 resources and persistently mapped readback pointer are
// free-threaded; accessed under `Mutex`.
unsafe impl Send for ScratchPool {}

/// CPU-cached linear-probing BLAS remap hash table (`console_va -> host_va`).
/// Updated incrementally in O(1) on BLAS inserts/replacements and rebuilt in
/// full only on evictions or capacity changes, then published once per version
/// into [`TableRing`].
#[derive(Default)]
pub(super) struct CachedBlasTable {
    pub(super) version: u64,
    pub(super) cap: u32,
    pub(super) inserted: usize,
    pub(super) entries: Vec<[u64; 2]>,
}

impl CachedBlasTable {
    pub(super) fn rebuild_full(&mut self, map: &BTreeMap<u64, Arc<HostAs>>, cap: u32) {
        let mut outside = Outside::default();
        let mut pairs: Vec<(u64, u64)> = Vec::with_capacity(map.len());
        let mut total = 0usize;
        for (&c_va, e) in map.iter() {
            if e.kind != AsKind::Blas || c_va == 0 {
                continue;
            }
            total += 1;
            if outside.look(e.gpu_va, e.size, e.buf_range) {
                pairs.push((c_va, e.gpu_va));
            }
        }
        outside.say(total);
        self.rebuild_from_pairs(pairs, cap);
    }

    pub(super) fn rebuild_from_pairs(&mut self, pairs: impl IntoIterator<Item = (u64, u64)>, cap: u32) {
        self.entries.resize(cap as usize, [0, 0]);
        self.entries.fill([0, 0]);
        self.inserted = 0;
        let mask = (cap - 1) as usize;
        let limit = (cap as usize * 3) / 4;
        for (c_va, gpu_va) in pairs {
            if c_va == 0 {
                continue;
            }
            if self.inserted >= limit {
                break;
            }
            let mut slot = (hash_u64(c_va) as usize) & mask;
            for _ in 0..64 {
                let k = self.entries[slot][0];
                if k == 0 {
                    self.entries[slot] = [c_va, gpu_va];
                    self.inserted += 1;
                    break;
                }
                if k == c_va {
                    self.entries[slot][1] = gpu_va;
                    break;
                }
                slot = (slot + 1) & mask;
            }
        }
        self.cap = cap;
    }

    /// Incrementally inserts or updates `(console_va, host_gpu_va)` entries
    /// without clearing or walking `submitted_blas_map`. Returns `false` if
    /// load factor or the 64-probe limit would be exceeded.
    pub(super) fn apply_incremental(&mut self, pending: &[(u64, u64)]) -> bool {
        if self.cap == 0 || self.entries.len() != self.cap as usize {
            return false;
        }
        let mask = (self.cap - 1) as usize;
        let limit = (self.cap as usize * 3) / 4;
        for &(c_va, gpu_va) in pending {
            if c_va == 0 {
                continue;
            }
            let mut slot = (hash_u64(c_va) as usize) & mask;
            let mut placed = false;
            for _ in 0..64 {
                let k = self.entries[slot][0];
                if k == c_va {
                    self.entries[slot][1] = gpu_va;
                    placed = true;
                    break;
                }
                if k == 0 {
                    if self.inserted >= limit {
                        return false;
                    }
                    self.entries[slot] = [c_va, gpu_va];
                    self.inserted += 1;
                    placed = true;
                    break;
                }
                slot = (slot + 1) & mask;
            }
            if !placed {
                return false;
            }
        }
        true
    }
}

/// Pending incremental mutations to [`CachedBlasTable`], updated strictly as a
/// leaf lock under `submitted_blas_map` so `(submitted_blas_map, table_delta,
/// as_map_version)` stays strictly linearizable with zero lock-order cycles.
#[derive(Default)]
pub(super) struct TableDelta {
    pub(super) needs_full: bool,
    pub(super) pending: Vec<(u64, u64)>,
}

impl TableDelta {
    #[inline]
    pub(super) fn note_insert(&mut self, console_va: u64, gpu_va: u64) {
        if self.needs_full || console_va == 0 {
            return;
        }
        if self.pending.len() >= 1024 {
            self.needs_full = true;
            self.pending.clear();
            return;
        }
        self.pending.push((console_va, gpu_va));
    }

    #[inline]
    pub(super) fn note_evict(&mut self) {
        self.needs_full = true;
        self.pending.clear();
    }

    #[inline]
    pub(super) fn take(&mut self) -> (bool, Vec<(u64, u64)>) {
        let full = std::mem::replace(&mut self.needs_full, false);
        let pending = std::mem::take(&mut self.pending);
        (full, pending)
    }
}

pub(super) struct DecodedIb {
    pub(super) buffer: ID3D12Resource,
    pub(super) gpu_va: u64,
    pub(super) icount: u32,
    pub(super) bytes: u64,
    /// [`now_ms`] of its last use: one unused for [`idle_ms`] is let go (`sweep`).
    pub(super) used_ms: AtomicU64,
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for DecodedIb {}
// SAFETY: as above.
unsafe impl Sync for DecodedIb {}

impl Drop for DecodedIb {
    fn drop(&mut self) {
        DECODED_IB_BYTES.fetch_sub(self.bytes, Ordering::Relaxed);
        retire_resource(self.buffer.clone());
    }
}

pub(super) struct InitQueue {
    pub(super) queue: ID3D12CommandQueue,
    pub(super) alloc: ID3D12CommandAllocator,
    pub(super) list: ID3D12GraphicsCommandList4,
    pub(super) fence: ID3D12Fence,
    pub(super) event: HANDLE,
    pub(super) value: u64,
    pub(super) scratch: ID3D12Resource,
}

// SAFETY: D3D12 objects are free-threaded; the event handle and command
// allocator are only accessed while holding `HwRtManager::init_queue`.
unsafe impl Send for InitQueue {}

impl Drop for InitQueue {
    fn drop(&mut self) {
        if !self.event.is_invalid() {
            // SAFETY: owned Win32 event created by `CreateEventW` in `InitQueue::new`.
            unsafe {
                let _ = CloseHandle(self.event);
            }
        }
    }
}

impl InitQueue {
    pub(super) fn new(device: &ID3D12Device, device5: &ID3D12Device5) -> windows::core::Result<Self> {
        let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
            Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
            NumDescs: 0,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                InstanceDescs: 0,
            },
        };
        let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        // SAFETY: valid inputs and out pointer.
        unsafe { device5.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
        let scratch = create_default_buffer(
            device,
            info.ScratchDataSizeInBytes.max(256),
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            || "hwrt init scratch".into(),
        )?;
        // SAFETY: persistent COMPUTE queue/list/fence/event created once at HwRtManager init.
        unsafe {
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_COMPUTE,
                ..Default::default()
            })?;
            let alloc: ID3D12CommandAllocator =
                device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COMPUTE)?;
            let list: ID3D12GraphicsCommandList4 =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COMPUTE, &alloc, None)?;
            crate::host::name(&list, || "hwrt init list".into());
            list.Close()?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            let event = CreateEventW(None, false, false, None)?;
            Ok(Self {
                queue,
                alloc,
                list,
                fence,
                event,
                value: 0,
                scratch,
            })
        }
    }

    /// Initialises a newly created TLAS buffer with a valid 0-instance DXR TLAS
    /// on our persistent `COMPUTE` queue so no temporary `DIRECT` queue is ever
    /// created or destroyed mid-frame inside Streamline.
    pub(super) fn init_empty_tlas(&mut self, gpu_va: u64) -> windows::core::Result<()> {
        let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
            Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
            NumDescs: 0,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                InstanceDescs: 0,
            },
        };
        // SAFETY: exclusive access under `init_queue` mutex; prior build completed
        // before returning, and `scratch` + `gpu_va` remain live for the wait.
        unsafe {
            self.alloc.Reset()?;
            self.list.Reset(&self.alloc, None)?;
            self.list.BuildRaytracingAccelerationStructure(
                &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                    DestAccelerationStructureData: gpu_va,
                    Inputs: inputs,
                    SourceAccelerationStructureData: 0,
                    ScratchAccelerationStructureData: self.scratch.GetGPUVirtualAddress(),
                },
                None,
            );
            self.list.Close()?;
            let cl: ID3D12CommandList = self.list.cast()?;
            #[cfg(feature = "diagnostics")]
            crate::host::wbi_check_host_removed("hwrt_init_before");
            crate::residency::execute_command_lists(&self.queue, &[Some(cl)]);
            self.value += 1;
            self.queue.Signal(&self.fence, self.value)?;
            if let Err(err) = crate::host::wait_fence_checked(
                crate::host::host().map(|h| &h.device),
                &self.fence,
                self.value,
                self.event,
                "hwrt_init_empty",
            ) {
                tracing::warn!(?err, target = self.value, "hwrt init_empty fence wait failed");
                return Err(windows::core::Error::from_hresult(windows::core::HRESULT(
                    0x887A_0005u32 as i32,
                )));
            }
            #[cfg(feature = "diagnostics")]
            crate::host::wbi_check_host_removed("hwrt_init_after");
        }
        Ok(())
    }
}

