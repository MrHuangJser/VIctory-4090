//! Pooled and 4 MiB slab-suballocated exact buffer views (`exact` / `exact_suballoc`) and loose-window recycling.

use super::*;

/// Minimum bucket size for recycled [`exact`] buffers: D3D12 committed
/// resources already align to 64 KiB in virtual and physical memory, so
/// rounding small views up lets all views up to 64 KiB share one bucket at no
/// extra RAM cost.
pub(super) const EXACT_MIN_ALLOC: u64 = 64 << 10;
/// Largest view length [`exact`] accepts.
pub(super) const EXACT_MOST: u64 = 64 << 20;
/// Cached exact views before throttled pruning begins.
pub(super) const EXACT_MANY: usize = 256;
/// Maximum creation ticks between throttled [`ExactStore::maybe_prune`] sweeps
/// so a large transient spike cannot defer reclamation for thousands of views.
pub(super) const EXACT_PRUNE_STEP_MAX: u64 = 512;
/// Minimum ready-pool byte floor kept even under host memory pressure so
/// per-frame ring-buffer exact views keep recycling instead of thrashing
/// `CreateCommittedResource` and ballooning driver private commit.
pub(super) const EXACT_PRESSURED_POOL_FLOOR: u64 = 32 << 20;
/// Frames an unreferenced exact view stays cached before moving to quarantine.
pub(super) const EXACT_IDLE_FRAMES: u64 = 4;
/// Frames an unreferenced slab-backed exact view stays cached before quarantine
/// (longer than `DynamicPinRing`'s 4-frame window so dynamic slots never race
/// with slot reuse).
pub(super) const EXACT_SLAB_IDLE_FRAMES: u64 = 6;
/// Additional frames an evicted exact buffer stays in quarantine before reuse
/// (on top of waiting for all GPU submissions started or queued at eviction).
pub(super) const EXACT_QUARANTINE_FRAMES: u64 = 1;
/// Size of each backing shared buffer for small read-only [`exact_suballoc`]
/// views (4 MiB: packs up to 16,384 × 256 B views into one D3D12 resource / VMA).
pub(super) const EXACT_SLAB_BYTES: u64 = 4 << 20;
/// Minimum and maximum slot sizes handled by [`ExactSlabPool`] (7 power-of-two
/// buckets from 256 B through 16 KiB; views larger than 16 KiB use dedicated
/// pooled 64 KiB+ buffers).
pub(super) const EXACT_SLAB_MIN_SLOT: u64 = 256;
pub(super) const EXACT_SLAB_MAX_SLOT: u64 = 16 << 10;
/// Maximum number of completely empty 4 MiB slabs kept warm globally under host
/// memory pressure.
pub(super) const EXACT_SLAB_PRESSURED_IDLE_SLABS: usize = 2;

/// `VICTORY_EXACT_SLAB` (on by default; `0` falls back to dedicated per-view
/// buffers for every `exact` view).
pub(super) fn exact_slab_enabled() -> bool {
    crate::toggled!("VICTORY_EXACT_SLAB")
}

/// Power-of-two slot size inside an [`ExactSlabBacking`] for a read-only view
/// of `len` bytes (`None` if `len` exceeds [`EXACT_SLAB_MAX_SLOT`]).
pub(super) fn exact_slab_slot_size(len: u64) -> Option<u64> {
    if len == 0 || len > EXACT_SLAB_MAX_SLOT {
        return None;
    }
    Some(len.max(EXACT_SLAB_MIN_SLOT).next_power_of_two())
}

/// Power-of-two host allocation size for a pooled [`exact`] view of `len` bytes.
pub(super) fn exact_bucket(len: u64) -> u64 {
    len.max(EXACT_MIN_ALLOC).next_power_of_two().min(EXACT_MOST)
}

/// Host allocation size [`exact`] uses for `len` bytes under the current
/// pooling policy (`exact_bucket(len)` when pooled, `len.next_multiple_of(256)`
/// when `VICTORY_EXACT_POOL_MB=0`).
#[cfg(test)]
pub(crate) fn exact_alloc_size(len: u64) -> u64 {
    if exact_pool_limit() > 0 {
        exact_bucket(len)
    } else {
        len.next_multiple_of(256)
    }
}

/// Underlying `ID3D12Resource` width used by [`exact_suballoc`] for `len` bytes
/// under the current slab and pooling policy (for tests).
#[cfg(test)]
pub(crate) fn exact_suballoc_resource_width(len: u64) -> u64 {
    if exact_slab_enabled() && exact_pool_limit() > 0 && exact_slab_slot_size(len).is_some() {
        EXACT_SLAB_BYTES
    } else {
        exact_alloc_size(len)
    }
}

/// Shared 4 MiB write-back backing buffer carved into fixed-size
/// 256-byte-aligned slots for small read-only [`exact_suballoc`] views.
pub(super) struct ExactSlabBacking {
    pub(super) id: u64,
    pub(super) buffer: ID3D12Resource,
    /// Persistent CPU write-back mapping of `buffer`, valid while `buffer` lives.
    pub(super) data: usize,
    pub(super) gpu: u64,
}

// SAFETY: `ID3D12Resource` is free-threaded COM and `data` is its persistent mapping.
unsafe impl Send for ExactSlabBacking {}
// SAFETY: concurrent CPU writes target disjoint 256-byte-aligned slots.
unsafe impl Sync for ExactSlabBacking {}

/// Suballocated slot handle owned by a slab-backed [`Shadow`].
pub(super) struct ExactSlabSlot {
    pub(super) backing: Arc<ExactSlabBacking>,
    pub(super) bias: u64,
    pub(super) slot_size: u64,
}

/// One 4 MiB slab in [`ExactSlabPool`] serving a single power-of-two `slot_size`.
pub(super) struct SlabEntry {
    pub(super) backing: Arc<ExactSlabBacking>,
    pub(super) capacity: u32,
    pub(super) bump: u32,
    /// Retired `(bias, dirty_len)` pairs ready for immediate reuse.
    pub(super) free: Vec<(u64, u64)>,
    /// Live + quarantined slots; `0` means the entire 4 MiB slab is idle.
    pub(super) in_use: u32,
}

/// Evicted slab slot waiting for both frame lag and GPU submission retirement.
pub(super) struct QuarantinedSlabSlot {
    pub(super) evicted_frame: u64,
    pub(super) retired_sub: u64,
    pub(super) slot_size: u64,
    pub(super) slab_id: u64,
    pub(super) bias: u64,
    pub(super) dirty_len: u64,
    /// Keeps the backing resource alive while quarantined.
    pub(super) _backing: Arc<ExactSlabBacking>,
}

/// Power-of-two suballocator for small read-only `exact` views (`256 B..=16 KiB`).
/// Packs thousands of small static/dynamic off-element views into a few 4 MiB
/// D3D12 buffers, eliminating per-view 64 KiB granularity waste, driver private
/// commit overhead, and process VMA explosion.
pub(super) struct ExactSlabPool {
    pub(super) next_id: u64,
    pub(super) buckets: BTreeMap<u64, Vec<SlabEntry>>,
    pub(super) quarantine: std::collections::VecDeque<QuarantinedSlabSlot>,
    pub(super) live_slots: usize,
}

impl ExactSlabPool {
    pub(super) const fn new() -> Self {
        Self {
            next_id: 1,
            buckets: BTreeMap::new(),
            quarantine: std::collections::VecDeque::new(),
            live_slots: 0,
        }
    }

    pub(super) fn graduate(&mut self, now_frame: u64, finished_sub: u64) {
        while let Some(front) = self.quarantine.front() {
            if now_frame < front.evicted_frame.saturating_add(EXACT_QUARANTINE_FRAMES)
                || finished_sub < front.retired_sub
            {
                break;
            }
            if let Some(done) = self.quarantine.pop_front()
                && let Some(slabs) = self.buckets.get_mut(&done.slot_size)
                && let Some(slab) = slabs.iter_mut().find(|s| s.backing.id == done.slab_id)
            {
                slab.free.push((done.bias, done.dirty_len));
                slab.in_use = slab.in_use.saturating_sub(1);
            }
        }
    }

    /// Tries to carve a slot from an existing slab in `slot_size`'s bucket,
    /// returning `(slot, dirty_len_to_zero)`.
    pub(super) fn try_alloc(&mut self, slot_size: u64, now_frame: u64, finished_sub: u64) -> Option<(ExactSlabSlot, u64)> {
        self.graduate(now_frame, finished_sub);
        let slabs = self.buckets.get_mut(&slot_size)?;
        for slab in slabs.iter_mut() {
            if let Some((bias, dirty_len)) = slab.free.pop() {
                slab.in_use += 1;
                self.live_slots += 1;
                return Some((
                    ExactSlabSlot {
                        backing: slab.backing.clone(),
                        bias,
                        slot_size,
                    },
                    dirty_len,
                ));
            }
            if slab.bump < slab.capacity {
                let bias = u64::from(slab.bump) * slot_size;
                slab.bump += 1;
                slab.in_use += 1;
                self.live_slots += 1;
                return Some((
                    ExactSlabSlot {
                        backing: slab.backing.clone(),
                        bias,
                        slot_size,
                    },
                    0,
                ));
            }
        }
        None
    }

    /// Registers a freshly allocated 4 MiB backing buffer (created outside the
    /// lock) and carves its first slot, unless a racing thread already added
    /// capacity — in which case returns `Err(buffer)` for the caller to drop
    /// outside the lock while still returning a valid slot.
    pub(super) fn insert_and_alloc(
        &mut self,
        slot_size: u64,
        buffer: ID3D12Resource,
        data: usize,
        gpu: u64,
        now_frame: u64,
        finished_sub: u64,
    ) -> ((ExactSlabSlot, u64), Option<ID3D12Resource>) {
        if let Some(existing) = self.try_alloc(slot_size, now_frame, finished_sub) {
            return (existing, Some(buffer));
        }
        let id = self.next_id;
        self.next_id += 1;
        let capacity = (EXACT_SLAB_BYTES / slot_size) as u32;
        let backing = Arc::new(ExactSlabBacking {
            id,
            buffer,
            data,
            gpu,
        });
        let slot = ExactSlabSlot {
            backing: backing.clone(),
            bias: 0,
            slot_size,
        };
        self.buckets.entry(slot_size).or_default().push(SlabEntry {
            backing,
            capacity,
            bump: 1,
            free: Vec::new(),
            in_use: 1,
        });
        self.live_slots += 1;
        ((slot, 0), None)
    }

    pub(super) fn push_quarantine(
        &mut self,
        evicted_frame: u64,
        retired_sub: u64,
        slot: ExactSlabSlot,
        dirty_len: u64,
    ) {
        self.live_slots = self.live_slots.saturating_sub(1);
        let slab_id = slot.backing.id;
        self.quarantine.push_back(QuarantinedSlabSlot {
            evicted_frame,
            retired_sub,
            slot_size: slot.slot_size,
            slab_id,
            bias: slot.bias,
            dirty_len,
            _backing: slot.backing,
        });
    }

    /// Returns a slot that lost an insert race (never exposed to any GPU command).
    pub(super) fn return_unused(&mut self, slot: ExactSlabSlot) {
        self.live_slots = self.live_slots.saturating_sub(1);
        if let Some(slabs) = self.buckets.get_mut(&slot.slot_size)
            && let Some(slab) = slabs.iter_mut().find(|s| s.backing.id == slot.backing.id)
        {
            slab.free.push((slot.bias, 0));
            slab.in_use = slab.in_use.saturating_sub(1);
        }
    }

    /// Graduates retired slots and detaches redundant completely-empty 4 MiB slabs
    /// so the caller can retire them outside the lock and return RAM to the OS.
    pub(super) fn trim(&mut self, now_frame: u64, finished_sub: u64, pressured: bool) -> Vec<Arc<ExactSlabBacking>> {
        self.graduate(now_frame, finished_sub);
        let mut released = Vec::new();
        let mut kept_empty_global = 0usize;
        for slabs in self.buckets.values_mut() {
            let mut kept_empty_bucket = 0usize;
            slabs.retain(|slab| {
                if slab.in_use > 0 {
                    return true;
                }
                let keep = if pressured {
                    kept_empty_bucket == 0 && kept_empty_global < EXACT_SLAB_PRESSURED_IDLE_SLABS
                } else {
                    kept_empty_bucket == 0
                };
                if keep {
                    kept_empty_bucket += 1;
                    kept_empty_global += 1;
                    true
                } else {
                    released.push(slab.backing.clone());
                    false
                }
            });
        }
        self.buckets.retain(|_, slabs| !slabs.is_empty());
        released
    }

    pub(super) fn snapshot(&self) -> (usize, u64, usize, usize) {
        let slab_count: usize = self.buckets.values().map(Vec::len).sum();
        let slab_bytes = slab_count as u64 * EXACT_SLAB_BYTES;
        (slab_count, slab_bytes, self.live_slots, self.quarantine.len())
    }
}

/// Byte budget for quarantined + ready recycled buffers in [`exact`]
/// (`VICTORY_EXACT_POOL_MB`; `0` disables pooling and bucket rounding; unset
/// defaults to 64 MiB on a small host, 256 MiB under limited host RAM, else
/// 320 MiB — a small host's L0 must not fill what Windows lets the card
/// share, issue #1520).
pub(super) fn exact_pool_limit_from(small_ram: bool, limited_ram: bool, override_mb: Option<u64>) -> u64 {
    match override_mb {
        Some(mb) => mb.saturating_mul(1 << 20),
        None if small_ram => 64 << 20,
        None if limited_ram => 256 << 20,
        None => 320 << 20,
    }
}

pub(super) fn exact_pool_limit() -> u64 {
    static LIMIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        let asked = std::env::var("VICTORY_EXACT_POOL_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok());
        exact_pool_limit_from(crate::residency::small_host_ram(), crate::residency::limited_host_ram(), asked)
    })
}

/// An evicted buffer waiting for both frame lag and GPU submission retirement
/// before re-entering the ready pool.
pub(super) struct Quarantined<B> {
    pub(super) evicted_frame: u64,
    pub(super) retired_sub: u64,
    pub(super) bucket: u64,
    pub(super) item: B,
}

/// Quarantined and ready-to-reuse buffers for [`exact`], bounded by a byte
/// budget across both stages.
pub(super) struct ExactPool<B> {
    pub(super) quarantine: std::collections::VecDeque<Quarantined<B>>,
    pub(super) ready: BTreeMap<u64, Vec<B>>,
    pub(super) bytes: u64,
}

impl<B> ExactPool<B> {
    pub(super) const fn new() -> Self {
        Self {
            quarantine: std::collections::VecDeque::new(),
            ready: BTreeMap::new(),
            bytes: 0,
        }
    }

    /// Moves quarantined buffers whose frame quarantine AND GPU submissions
    /// have both completed into the ready pool.
    pub(super) fn graduate(&mut self, now_frame: u64, finished_sub: u64) {
        while let Some(front) = self.quarantine.front() {
            if now_frame < front.evicted_frame.saturating_add(EXACT_QUARANTINE_FRAMES)
                || finished_sub < front.retired_sub
            {
                break;
            }
            if let Some(done) = self.quarantine.pop_front() {
                self.ready.entry(done.bucket).or_default().push(done.item);
            }
        }
    }

    /// Places a newly evicted buffer into quarantine if `limit` allows; returns
    /// `Err(item)` if the pool is at capacity (caller must retire it).
    pub(super) fn push_quarantine(
        &mut self,
        evicted_frame: u64,
        retired_sub: u64,
        bucket: u64,
        item: B,
        limit: u64,
    ) -> Result<(), B> {
        if self.bytes.saturating_add(bucket) > limit {
            return Err(item);
        }
        self.bytes += bucket;
        self.quarantine.push_back(Quarantined {
            evicted_frame,
            retired_sub,
            bucket,
            item,
        });
        Ok(())
    }

    /// Returns a buffer that was never exposed to any GPU command (e.g. lost an
    /// insert race) directly to the ready pool if `limit` allows.
    pub(super) fn push_ready(&mut self, bucket: u64, item: B, limit: u64) -> Result<(), B> {
        if self.bytes.saturating_add(bucket) > limit {
            return Err(item);
        }
        self.bytes += bucket;
        self.ready.entry(bucket).or_default().push(item);
        Ok(())
    }

    /// Pops a ready buffer of exact `bucket` bytes after graduating eligible
    /// quarantined entries.
    pub(super) fn pop_ready(&mut self, bucket: u64, now_frame: u64, finished_sub: u64) -> Option<B> {
        self.graduate(now_frame, finished_sub);
        let item = self.ready.get_mut(&bucket).and_then(Vec::pop)?;
        self.bytes = self.bytes.saturating_sub(bucket);
        Some(item)
    }

    /// Drains all already-retired ready buffers (used under host memory
    /// pressure), leaving still-quarantined entries safely untouched.
    #[cfg(test)]
    pub(super) fn drain_ready(&mut self) -> Vec<B> {
        self.drain_ready_to(0)
    }

    /// Drains already-retired ready buffers (largest buckets first) until total
    /// pooled bytes (quarantined + ready) are at or below `keep_bytes`, leaving
    /// still-quarantined entries safely untouched.
    pub(super) fn drain_ready_to(&mut self, keep_bytes: u64) -> Vec<B> {
        let mut drained = Vec::new();
        if self.bytes <= keep_bytes {
            return drained;
        }
        let buckets: Vec<u64> = self.ready.keys().copied().rev().collect();
        for bucket in buckets {
            if self.bytes <= keep_bytes {
                break;
            }
            if let Some(items) = self.ready.get_mut(&bucket) {
                while self.bytes > keep_bytes {
                    let Some(item) = items.pop() else { break };
                    self.bytes = self.bytes.saturating_sub(bucket);
                    drained.push(item);
                }
                if items.is_empty() {
                    self.ready.remove(&bucket);
                }
            }
        }
        drained
    }

    pub(super) fn quarantined_count(&self) -> usize {
        self.quarantine.len()
    }
}

/// Persistently mapped host buffer held inside [`ExactPool`].
pub(super) struct RecycledBuffer {
    pub(super) buffer: ID3D12Resource,
    /// Persistent CPU write-back mapping of `buffer`, valid while `buffer` lives.
    pub(super) data: usize,
    /// Upper bound of bytes previously touched in this buffer (`<= bucket`),
    /// zeroed before the buffer is handed out for a new view.
    pub(super) dirty_len: u64,
}

/// Resets `pruning` to `false` even if a sweep unwinds.
pub(super) struct PruneGuard<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for PruneGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Tuning knobs for an [`ExactStore`] lookup.
#[derive(Clone, Copy)]
pub(super) struct ExactPolicy {
    pub(super) many: usize,
    pub(super) pool_limit: u64,
    pub(super) count_global: bool,
}

/// Lock-stratified cache, quarantined buffer pool, and 4 MiB suballocator for
/// [`exact`] / [`exact_suballoc`]:
/// - Read hits take only `map.read()` (no serialization across list threads).
/// - `map`, `pool`, and `slabs` are never held simultaneously (deadlock-free).
/// - D3D12 buffer creation (`shared_buffer`) and overflow retirement run
///   outside every lock.
/// - GPU retirement watermarks are sampled after evicting entries from `map`,
///   so submissions started before eviction cannot race past quarantine.
pub(super) struct ExactStore {
    pub(super) map: RwLock<BTreeMap<(u64, u64, bool), (Arc<Shadow>, AtomicU64)>>,
    pub(super) pool: Mutex<ExactPool<RecycledBuffer>>,
    pub(super) slabs: Mutex<ExactSlabPool>,
    pub(super) count: std::sync::atomic::AtomicUsize,
    pub(super) tick: AtomicU64,
    pub(super) next_prune: AtomicU64,
    pub(super) pruning: std::sync::atomic::AtomicBool,
    /// `[asked, newly_allocated_d3d12_resources, reused_or_suballocated]` since the last frame line.
    pub(super) stats: [AtomicU64; 3],
}

impl ExactStore {
    pub(super) const fn new() -> Self {
        Self {
            map: RwLock::new(BTreeMap::new()),
            pool: Mutex::new(ExactPool::new()),
            slabs: Mutex::new(ExactSlabPool::new()),
            count: std::sync::atomic::AtomicUsize::new(0),
            tick: AtomicU64::new(0),
            next_prune: AtomicU64::new(0),
            pruning: std::sync::atomic::AtomicBool::new(false),
            stats: [const { AtomicU64::new(0) }; 3],
        }
    }

    /// Evicts idle, unreferenced entries from `map` (at most one thread at a
    /// time, throttled by `next_prune` unless `force` is true), sampling the GPU
    /// retirement watermark after removal so submissions begun before eviction
    /// are covered, then moving entries into quarantine up to `policy.pool_limit`
    /// and retiring any overflow outside all locks.
    pub(super) fn prune_inner(
        &self,
        now_tick: u64,
        now_frame: u64,
        policy: ExactPolicy,
        force: bool,
        sample_retired: impl FnOnce() -> u64,
        finished_sub: impl FnOnce() -> u64,
    ) {
        let min_count = if force { 1 } else { policy.many };
        if self.count.load(Ordering::Relaxed) < min_count
            || (!force && now_tick < self.next_prune.load(Ordering::Relaxed))
            || self
                .pruning
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        let _guard = PruneGuard(&self.pruning);
        let dead: Vec<Arc<Shadow>> = {
            let mut map = self.map.write().unwrap_or_else(|e| e.into_inner());
            if map.len() < min_count {
                self.count.store(map.len(), Ordering::Relaxed);
                return;
            }
            let keys: Vec<(u64, u64, bool)> = map
                .iter()
                .filter_map(|(&key, (shadow, last_frame))| {
                    let idle_need = if shadow.is_exact_slab() {
                        EXACT_SLAB_IDLE_FRAMES
                    } else {
                        EXACT_IDLE_FRAMES
                    };
                    let idle = now_frame
                        >= last_frame.load(Ordering::Relaxed).saturating_add(idle_need);
                    let unused = if shadow.is_exact_slab() {
                        // Static descriptor slots pin slab shadows in
                        // `HostHeap::slab_pins`, list recordings pin them in
                        // `ListViews` + `HostList`, and `EXACT_SLAB_IDLE_FRAMES`
                        // exceeds `DynamicPinRing`'s 4-frame window.
                        Arc::strong_count(shadow) == 1
                    } else {
                        Arc::strong_count(shadow) == 1
                            && crate::host::references(&shadow.buffer) == 1
                    };
                    (idle && unused).then_some(key)
                })
                .collect();
            let mut removed = Vec::with_capacity(keys.len());
            for key in keys {
                if let Some((shadow, _)) = map.remove(&key) {
                    removed.push(shadow);
                }
            }
            let remaining = map.len();
            self.count.store(remaining, Ordering::Relaxed);
            let step = (remaining as u64 / 4).clamp(policy.many as u64, EXACT_PRUNE_STEP_MAX);
            self.next_prune.store(now_tick.saturating_add(step), Ordering::Relaxed);
            removed
        };
        if dead.is_empty() {
            return;
        }
        // Sample after `map.remove` + write-lock release so no lookup can hand
        // out any entry in `dead` again and any submission begun in between is
        // included in `retired_sub`.
        let retired_sub = sample_retired();
        let finished = finished_sub();
        let mut dead_slab: Vec<(ExactSlabSlot, u64)> = Vec::new();
        let mut dead_dedicated: Vec<Arc<Shadow>> = Vec::new();
        for shadow in dead {
            if let Some(slot) = shadow.slab.as_ref() {
                let reclaimed = ExactSlabSlot {
                    backing: slot.backing.clone(),
                    bias: slot.bias,
                    slot_size: slot.slot_size,
                };
                let dirty_len = shadow.len.next_multiple_of(256).min(slot.slot_size);
                drop(shadow);
                dead_slab.push((reclaimed, dirty_len));
            } else {
                dead_dedicated.push(shadow);
            }
        }
        if !dead_slab.is_empty() {
            let mut slabs = self.slabs.lock().unwrap_or_else(|e| e.into_inner());
            slabs.graduate(now_frame, finished);
            for (slot, dirty_len) in dead_slab {
                slabs.push_quarantine(now_frame, retired_sub, slot, dirty_len);
            }
        }
        let mut to_retire: Vec<Arc<Shadow>> = Vec::new();
        if !dead_dedicated.is_empty() {
            if policy.pool_limit > 0 {
                let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
                pool.graduate(now_frame, finished);
                for shadow in dead_dedicated {
                    let bucket = exact_bucket(shadow.len);
                    let dirty_len = shadow.len.next_multiple_of(256).min(bucket);
                    if pool.bytes.saturating_add(bucket) <= policy.pool_limit {
                        let recycled = RecycledBuffer {
                            buffer: shadow.buffer.clone(),
                            data: shadow.data as usize,
                            dirty_len,
                        };
                        drop(shadow);
                        let _ = pool.push_quarantine(
                            now_frame,
                            retired_sub,
                            bucket,
                            recycled,
                            policy.pool_limit,
                        );
                    } else {
                        to_retire.push(shadow);
                    }
                }
            } else {
                to_retire = dead_dedicated;
            }
        }
        for shadow in to_retire {
            crate::host::retire(shadow);
        }
    }

    pub(super) fn maybe_prune(
        &self,
        now_tick: u64,
        now_frame: u64,
        policy: ExactPolicy,
        sample_retired: impl FnOnce() -> u64,
        finished_sub: impl FnOnce() -> u64,
    ) {
        self.prune_inner(now_tick, now_frame, policy, false, sample_retired, finished_sub);
    }

    /// Unconditionally sweeps idle, unreferenced entries during the periodic
    /// submission sweep even when no new misses are tripping `next_prune`.
    pub(super) fn prune_idle(
        &self,
        now_frame: u64,
        policy: ExactPolicy,
        sample_retired: impl FnOnce() -> u64,
        finished_sub: impl FnOnce() -> u64,
    ) {
        let now_tick = self.tick.load(Ordering::Relaxed);
        self.prune_inner(now_tick, now_frame, policy, true, sample_retired, finished_sub);
    }

    pub(super) fn get_or_create(
        &self,
        address: u64,
        len: u64,
        now_frame: u64,
        policy: ExactPolicy,
        sample_retired: impl FnOnce() -> u64,
        finished_sub: impl Fn() -> u64,
    ) -> Option<Arc<Shadow>> {
        self.get_or_create_inner(address, len, false, now_frame, policy, sample_retired, finished_sub)
    }

    pub(super) fn get_or_create_suballoc(
        &self,
        address: u64,
        len: u64,
        now_frame: u64,
        policy: ExactPolicy,
        sample_retired: impl FnOnce() -> u64,
        finished_sub: impl Fn() -> u64,
    ) -> Option<Arc<Shadow>> {
        self.get_or_create_inner(address, len, true, now_frame, policy, sample_retired, finished_sub)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn get_or_create_inner(
        &self,
        address: u64,
        len: u64,
        suballoc: bool,
        now_frame: u64,
        policy: ExactPolicy,
        sample_retired: impl FnOnce() -> u64,
        finished_sub: impl Fn() -> u64,
    ) -> Option<Arc<Shadow>> {
        if len == 0 || len > EXACT_MOST || !address.is_multiple_of(4) {
            return None;
        }
        self.stats[0].fetch_add(1, Ordering::Relaxed);

        let slab_slot_size = if suballoc && exact_slab_enabled() && policy.pool_limit > 0 {
            exact_slab_slot_size(len)
        } else {
            None
        };
        let use_slab = slab_slot_size.is_some();
        let key = (address, len, use_slab);

        // Fast path: concurrent read hits take only the shared lock.
        {
            let map = self.map.read().unwrap_or_else(|e| e.into_inner());
            if let Some((shadow, last_frame)) = map.get(&key) {
                last_frame.store(now_frame, Ordering::Relaxed);
                shadow.used.store(crate::host::moment(), Ordering::Relaxed);
                return Some(shadow.clone());
            }
        }

        let now_tick = self.tick.fetch_add(1, Ordering::Relaxed) + 1;
        self.maybe_prune(now_tick, now_frame, policy, sample_retired, &finished_sub);

        let (shadow, from_pool, alloc_size) = if let Some(slot_size) = slab_slot_size {
            let finished = finished_sub();
            let existing = {
                let mut slabs = self.slabs.lock().unwrap_or_else(|e| e.into_inner());
                slabs.try_alloc(slot_size, now_frame, finished)
            };
            let ((slot, dirty_len), reused_resource) = if let Some(found) = existing {
                (found, true)
            } else {
                // Allocate the 4 MiB write-back slab buffer completely outside all
                // locks. Keep small exact views in cached SysRAM rather than WC BAR
                // (`a110b-diag`: WC BAR added +4 ms CPU copy/sfence overhead with 0 ms
                // GPU gain since 28 MiB of exact views fits in the 4090's 72 MiB L2).
                let (buffer, data) = host()?.shared_buffer(EXACT_SLAB_BYTES)?;
                crate::host::name(&buffer, || format!("exact slab {slot_size}B"));
                // SAFETY: a live buffer.
                let gpu = unsafe { buffer.GetGPUVirtualAddress() };
                let (alloc, redundant) = {
                    let mut slabs = self.slabs.lock().unwrap_or_else(|e| e.into_inner());
                    slabs.insert_and_alloc(slot_size, buffer, data as usize, gpu, now_frame, finished)
                };
                let won_new_slab = redundant.is_none();
                drop(redundant);
                (alloc, !won_new_slab)
            };
            // SAFETY: `slot.bias + slot.slot_size <= EXACT_SLAB_BYTES` and
            // `slot.backing.data` is persistently mapped for `EXACT_SLAB_BYTES`.
            let data = unsafe { (slot.backing.data as *mut u8).add(slot.bias as usize) };
            if dirty_len > 0 {
                let clear = (dirty_len as usize).min(slot.slot_size as usize);
                // SAFETY: `data` points to an exclusive `slot_size`-byte region
                // that graduated past frame quarantine and GPU retirement.
                unsafe { std::ptr::write_bytes(data, 0, clear) };
            }
            let gpu = slot.backing.gpu + slot.bias;
            let mut s = Shadow::new(slot.backing.buffer.clone(), data, gpu, address, len);
            let _ = s.desc_info.set((slot.bias + slot.slot_size, false));
            s.exact = true;
            s.slab = Some(slot);
            (Arc::new(s), reused_resource, slot_size)
        } else {
            let alloc_size = if policy.pool_limit > 0 {
                exact_bucket(len)
            } else {
                len.next_multiple_of(256)
            };
            let pooled = if policy.pool_limit > 0 {
                let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
                pool.pop_ready(alloc_size, now_frame, finished_sub())
            } else {
                None
            };

            let (shadow, from_pool) = if let Some(recycled) = pooled {
                let data = recycled.data as *mut u8;
                if recycled.dirty_len > 0 {
                    let clear = (recycled.dirty_len as usize).min(alloc_size as usize);
                    // SAFETY: `data` is persistently mapped for `alloc_size` bytes
                    // and this buffer graduated past frame quarantine and GPU
                    // submission completion with no remaining references.
                    unsafe { std::ptr::write_bytes(data, 0, clear) };
                }
                crate::host::name(&recycled.buffer, || format!("title view {address:#x}+{len:#x}"));
                // SAFETY: a live buffer recycled after GPU retirement.
                let gpu = unsafe { recycled.buffer.GetGPUVirtualAddress() };
                let mut s = Shadow::new(recycled.buffer, data, gpu, address, len);
                s.exact = true;
                (Arc::new(s), true)
            } else {
                // Allocate completely outside all locks so list threads never
                // serialize on D3D12 resource creation.
                let (buffer, data) = host()?.shared_buffer(alloc_size)?;
                crate::host::name(&buffer, || format!("title view {address:#x}+{len:#x}"));
                // SAFETY: a live buffer.
                let gpu = unsafe { buffer.GetGPUVirtualAddress() };
                let mut s = Shadow::new(buffer, data, gpu, address, len);
                s.exact = true;
                (Arc::new(s), false)
            };
            (shadow, from_pool, alloc_size)
        };

        let mut lost_race: Option<Arc<Shadow>> = None;
        let out = {
            let mut map = self.map.write().unwrap_or_else(|e| e.into_inner());
            if let Some((existing, last_frame)) = map.get(&key) {
                last_frame.store(now_frame, Ordering::Relaxed);
                existing.used.store(crate::host::moment(), Ordering::Relaxed);
                lost_race = Some(shadow);
                existing.clone()
            } else {
                map.insert(key, (shadow.clone(), AtomicU64::new(now_frame)));
                self.count.store(map.len(), Ordering::Relaxed);
                if from_pool {
                    self.stats[2].fetch_add(1, Ordering::Relaxed);
                } else {
                    self.stats[1].fetch_add(1, Ordering::Relaxed);
                    if policy.count_global {
                        OWN_MADE.fetch_add(1, Ordering::Relaxed);
                    }
                }
                shadow
            }
        };

        if let Some(unused) = lost_race {
            // Never seen by any GPU command: return directly to the slab free
            // list or ready pool (already zeroed), or drop outside locks.
            if let Some(slot) = unused.slab.as_ref() {
                let returned = ExactSlabSlot {
                    backing: slot.backing.clone(),
                    bias: slot.bias,
                    slot_size: slot.slot_size,
                };
                drop(unused);
                self.slabs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .return_unused(returned);
            } else if policy.pool_limit > 0 {
                let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
                if pool.bytes.saturating_add(alloc_size) <= policy.pool_limit {
                    let recycled = RecycledBuffer {
                        buffer: unused.buffer.clone(),
                        data: unused.data as usize,
                        dirty_len: 0,
                    };
                    drop(unused);
                    let _ = pool.push_ready(alloc_size, recycled, policy.pool_limit);
                } else {
                    drop(pool);
                    drop(unused);
                }
            } else {
                drop(unused);
            }
        }

        Some(out)
    }

    /// Graduates retired entries and, under host memory pressure, drops ready
    /// pooled buffers and redundant empty slabs outside the lock.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn trim(&self, now_frame: u64, finished_sub: u64, pressured: bool) {
        self.trim_to(now_frame, finished_sub, if pressured { 0 } else { u64::MAX }, pressured);
    }

    /// Graduates retired entries and drops ready pooled buffers above
    /// `keep_bytes` (plus redundant empty slabs) outside the lock.
    pub(super) fn trim_to(&self, now_frame: u64, finished_sub: u64, keep_bytes: u64, pressured: bool) {
        let drained = {
            let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            pool.graduate(now_frame, finished_sub);
            if keep_bytes < u64::MAX {
                pool.drain_ready_to(keep_bytes)
            } else {
                Vec::new()
            }
        };
        drop(drained);
        let retired_slabs = {
            let mut slabs = self.slabs.lock().unwrap_or_else(|e| e.into_inner());
            slabs.trim(now_frame, finished_sub, pressured)
        };
        for backing in retired_slabs {
            crate::host::retire(backing);
        }
    }

    pub(super) fn snapshot(&self) -> (usize, usize, u64) {
        let kept = self.count.load(Ordering::Relaxed);
        let pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        (kept, pool.quarantined_count(), pool.bytes)
    }

    pub(super) fn slab_snapshot(&self) -> (usize, u64, usize, usize) {
        self.slabs.lock().unwrap_or_else(|e| e.into_inner()).snapshot()
    }
}

/// Copies of single buffer views' own bytes ([`exact`]), with concurrent read
/// lookup and a GPU-quarantined recycling pool.
pub(super) static EXACT: ExactStore = ExactStore::new();

pub(super) struct LooseSpare {
    pub(super) ready_after: u64,
    pub(super) alloc: u64,
    pub(super) buffer: ID3D12Resource,
    pub(super) data: usize,
}

// SAFETY: `ID3D12Resource` is free-threaded COM and `data` is its persistent mapping.
unsafe impl Send for LooseSpare {}

/// Reusable pool of already-mapped L0 `shared_buffer`s retired from idle
/// non-carded `LOOSE` windows (`<= 4 MiB`, capped at 64 MiB; trimmed to 0 under
/// host memory pressure). Eliminates `CreateCommittedResource` + `resident()` +
/// `host::mapped()` Copy-queue stalls when loose windows churn.
pub(super) const LOOSE_POOL_MAX: u64 = WINDOW;
pub(super) const LOOSE_POOL_BYTES_MAX: u64 = 64 << 20;
pub(super) static LOOSE_SPARE: Mutex<(Vec<LooseSpare>, u64)> = Mutex::new((Vec::new(), 0));

pub(super) fn take_loose_spare(len: u64) -> Option<(ID3D12Resource, *mut u8)> {
    take_loose_spare_at(len, crate::host::submissions().1)
}

pub(super) fn take_loose_spare_at(len: u64, finished: u64) -> Option<(ID3D12Resource, *mut u8)> {
    if len == 0 || len > LOOSE_POOL_MAX {
        return None;
    }
    let entry = {
        let mut guard = LOOSE_SPARE.lock().unwrap_or_else(|e| e.into_inner());
        let pos = guard
            .0
            .iter()
            .rposition(|e| e.alloc == len && e.ready_after <= finished)?;
        let entry = guard.0.swap_remove(pos);
        guard.1 = guard.1.saturating_sub(entry.alloc);
        entry
    };
    let ptr = entry.data as *mut u8;
    // Match fresh D3D12 zero-initialized buffer semantics outside the pool lock.
    // SAFETY: `entry` is rested past `finished`, uniquely owned, and persistently mapped for `len` bytes.
    unsafe { std::ptr::write_bytes(ptr, 0, len as usize) };
    Some((entry.buffer, ptr))
}

pub(super) fn trim_loose_spares() {
    let drained = {
        let mut guard = LOOSE_SPARE.lock().unwrap_or_else(|e| e.into_inner());
        if guard.0.is_empty() {
            return;
        }
        guard.1 = 0;
        std::mem::take(&mut guard.0)
    };
    crate::host::retire(drained);
}

pub(super) fn recycle_loose_windows(evicted: Vec<Arc<Shadow>>, active_pressure: bool) {
    if evicted.is_empty() {
        return;
    }
    // Under host-RAM pressure or Yellow/Red watermark, hand the whole batch
    // directly to async retirement (`victory-bury` + `victory-unmap`) in one
    // lock so D3D12 COM release and file unmapping never stall frame threads.
    if active_pressure {
        crate::host::retire(evicted);
        return;
    }
    let ready_after = crate::host::submissions()
        .0
        .saturating_add(crate::queue::queued())
        .saturating_add(crate::host::bury_lag());
    let mut to_keep = Vec::new();
    let mut to_retire = Vec::new();
    for shadow in evicted {
        if shadow.place.is_some()
            || shadow.mapped
            || shadow.card.is_some()
            || shadow.len == 0
            || shadow.len > LOOSE_POOL_MAX
        {
            to_retire.push(shadow);
            continue;
        }
        match Arc::try_unwrap(shadow) {
            Ok(owned) => {
                let alloc = owned.len;
                let buffer = owned.buffer.clone();
                let data = owned.data as usize;
                drop(owned);
                to_keep.push(LooseSpare {
                    ready_after,
                    alloc,
                    buffer,
                    data,
                });
            }
            Err(shadow) => to_retire.push(shadow),
        }
    }
    if !to_keep.is_empty() {
        let mut overflow = Vec::new();
        {
            let mut guard = LOOSE_SPARE.lock().unwrap_or_else(|e| e.into_inner());
            for entry in to_keep {
                if guard.1 + entry.alloc <= LOOSE_POOL_BYTES_MAX {
                    guard.1 += entry.alloc;
                    guard.0.push(entry);
                } else {
                    overflow.push(entry.buffer);
                }
            }
        }
        crate::host::retire_resources(overflow);
    }
    for shadow in to_retire {
        crate::host::retire(shadow);
    }
}

/// Called by [`let_go_idle`] during the once-per-second submission sweep.
pub(super) fn trim_exact_pool(pressured: bool) {
    let now_frame = crate::frame::current();
    let pool_limit = exact_pool_limit();
    let keep_bytes = if pressured {
        pool_limit.min(EXACT_PRESSURED_POOL_FLOOR)
    } else {
        pool_limit
    };
    EXACT.prune_idle(
        now_frame,
        ExactPolicy {
            many: EXACT_MANY,
            pool_limit: keep_bytes,
            count_global: true,
        },
        || {
            let (started, _) = crate::host::submissions();
            started.saturating_add(crate::queue::queued())
        },
        || crate::host::submissions().1,
    );
    let (_, finished_sub) = crate::host::submissions();
    EXACT.trim_to(now_frame, finished_sub, keep_bytes, pressured);
    trim_bar_heaps(pressured);
    if pressured {
        let dropped_loose: Vec<LooseSpare> = {
            let mut guard = LOOSE_SPARE.lock().unwrap_or_else(|e| e.into_inner());
            guard.1 = 0;
            std::mem::take(&mut guard.0)
        };
        if !dropped_loose.is_empty() {
            crate::host::retire(dropped_loose);
        }
    }
}

/// A copy of the title memory `[address, address + len)` that starts at
/// `address` itself: for a buffer view whose bytes do not start on an
/// element of the copy its buffer has (`descriptor/host.rs` `view_home`).
/// A host view counts its first element from its buffer's start; a console
/// view starts at any address, and the title places views at ring
/// positions inside its big GPU heap. Such a view was refused and its slot
/// read zeros ("buffer view not on an element of its host copy", in every
/// run; upstream VIctory 86a5ed6 found its meshlet culling constants and
/// colour-bake parameter blocks among them and gives each a copy of its
/// own bytes, as here).
///
/// The copy is brought up to date and written back like any other (a list
/// refreshes the copy its view's slot shows, `buffer_copy`). Kept by
/// (start, bytes) for as long as a list or a slot holds it; idle entries are
/// pruned periodically into a GPU-quarantined power-of-two pool so ring-buffer
/// turnover reuses host buffers without per-frame D3D12 allocations.
pub(crate) fn exact(address: u64, len: u64) -> Option<Arc<Shadow>> {
    EXACT.get_or_create(
        address,
        len,
        crate::frame::current(),
        ExactPolicy {
            many: EXACT_MANY,
            pool_limit: exact_pool_limit(),
            count_global: true,
        },
        || {
            let (started, _) = crate::host::submissions();
            started.saturating_add(crate::queue::queued())
        },
        || crate::host::submissions().1,
    )
}

/// As [`exact`], but packs small read-only views (`<= 16 KiB`) into shared
/// 256-byte-aligned 4 MiB [`ExactSlabBacking`] buffers instead of allocating a
/// 64 KiB `ID3D12Resource` per view. Callers must only use this for read-only
/// SRV/CBV views whose element alignment divides 256 bytes (never UAVs).
pub(crate) fn exact_suballoc(address: u64, len: u64) -> Option<Arc<Shadow>> {
    EXACT.get_or_create_suballoc(
        address,
        len,
        crate::frame::current(),
        ExactPolicy {
            many: EXACT_MANY,
            pool_limit: exact_pool_limit(),
            count_global: true,
        },
        || {
            let (started, _) = crate::host::submissions();
            started.saturating_add(crate::queue::queued())
        },
        || crate::host::submissions().1,
    )
}

/// Copies of single views' bytes made since the start.
pub(crate) static OWN_MADE: AtomicU64 = AtomicU64::new(0);

/// With the frame line: the buffer views that got a copy of their own
/// bytes ([`exact`] / [`exact_suballoc`]), per frame over `frames`, and the
/// copies kept/pooled/suballocated now. Nothing while there are none.
pub(crate) fn exact_line(frames: f64) {
    let [asked, made, reused] = [0, 1, 2].map(|i| EXACT.stats[i].swap(0, Ordering::Relaxed));
    if asked == 0 {
        return;
    }
    let (kept, quarantined, pooled_bytes) = EXACT.snapshot();
    let (slab_count, slab_bytes, slab_live, slab_quar) = EXACT.slab_snapshot();
    tracing::info!(
        "buffer views off their copy's elements: \
         {:.1} asked for per frame, {:.1} new + {:.1} recycled copies per frame, \
         {kept} kept ({quarantined} quarantined, {} MiB pooled; {slab_count} slabs / {} MiB, {slab_live} live, {slab_quar} quar)",
        asked as f64 / frames,
        made as f64 / frames,
        reused as f64 / frames,
        pooled_bytes >> 20,
        slab_bytes >> 20,
    );
}

