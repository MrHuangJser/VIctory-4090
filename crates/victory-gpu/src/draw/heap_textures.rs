//! Asynchronous and batched bindless heap-texture streaming pass (`run_heap_textures`).

use super::*;

/// Per-reason retry delay (in frames) for refused first-upload slots (`P1-B12`, Wave 2A):
/// - `NotVisible` / `RoomRefused`: full `most` (4–8 s, low priority or hard VRAM cap).
/// - `HostPressureRefused`: ~500 ms when `!critical_commit` (OS cache dip so new
///   visible `!has_its_texture` terrain slots are not starved black), or ~1.5 s
///   under hard `critical_commit`.
/// - `WindowRefusedBytes` / `WindowRefusedCount`: time-based ~500 ms retry matching
///   the smooth token bucket refill step (`took_ms` = current frame duration ms).
/// - `OversizedWaiting`: time-based ~1000 ms retry for large-texture credit refill.
pub(super) fn first_upload_retry_frames(
    decision: FirstUploadDecision,
    most: u64,
    took_ms: u64,
    critical_commit: bool,
) -> u64 {
    let frame_ms = took_ms.max(1);
    match decision {
        FirstUploadDecision::WindowRefusedBytes | FirstUploadDecision::WindowRefusedCount => {
            (500 / frame_ms).clamp(2, most)
        }
        FirstUploadDecision::OversizedWaiting => (1000 / frame_ms).clamp(4, most),
        FirstUploadDecision::HostPressureRefused => {
            if critical_commit {
                (1500 / frame_ms).clamp(8, most)
            } else {
                (500 / frame_ms).clamp(2, most)
            }
        }
        FirstUploadDecision::NotVisible
        | FirstUploadDecision::RoomRefused(_)
        | FirstUploadDecision::WindowReserved
        | FirstUploadDecision::Admitted => most,
    }
}

/// Finalizes over-the-line first-upload accounting strictly AFTER
/// `residency::admit_texture_pass(required)` returns `admit_ok`:
/// - When `!admit_ok`: never increments `first_full` (`HEAP_TEXTURES_FIRST_FULL`)
///   or `admitted`; records `HostPressureRefused` only for genuine first-upload
///   attempts (`first_upload_attempt == true`).
/// - When `admit_ok && first_upload`: increments `first_full` (returning the
///   new count for periodic logging) and records `Admitted` at `now_ms`.
pub(super) fn finalize_first_upload_admission(
    first_upload_attempt: bool,
    first_upload: bool,
    admit_ok: bool,
    stats: &FirstUploadStats,
    first_full: &AtomicU64,
    now_ms: u64,
) -> Option<u64> {
    if !admit_ok {
        if first_upload_attempt {
            stats.record(FirstUploadDecision::HostPressureRefused, 0);
        }
        return None;
    }
    if first_upload {
        stats.record(FirstUploadDecision::Admitted, now_ms);
        return Some(first_full.fetch_add(1, Ordering::Relaxed) + 1);
    }
    None
}

/// Shared reference wrapper allowing scoped marina catch-up workers to call
/// read-only and internally-synchronized methods on `Heap` and `HostHeap`
/// while `SHADER_HEAPS.read()` is held by the parent `victory-heap-textures`
/// thread.
pub(super) struct ParallelHeapRef<'a> {
    pub(super) heap: &'a crate::descriptor::Heap,
    pub(super) host: &'a crate::descriptor::host::HostHeap,
}

// SAFETY: `Heap` and `HostHeap` are already shared concurrently across all
// `SHADER_HEAPS.read()` holders (`victory-list-*`, `victory-heap-textures`,
// `uploads ahead`); `prep_fresh_ahead_slot` invokes only atomic/read-only
// queries and internally-locked per-slot helpers (`show_later`, `ahead`).
unsafe impl Sync for ParallelHeapRef<'_> {}

pub(super) enum FreshSlotOutcome {
    Skipped,
    Away(u32, u64),
    Same {
        index: u32,
        write: u64,
        handle: u64,
        recheck: Option<(u64, u64, u64)>,
    },
    Ahead {
        index: u32,
        write: u64,
        bytes: u64,
        recheck: (u64, u64, u64),
    },
    Fallback(u32, u64),
    Stop,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TexPrepMode {
    Fresh,
    Recheck,
}

pub(super) enum RecheckOutcome {
    Unchanged(u32, u64, crate::descriptor::host::Checked),
    Changed(u32, u64, crate::descriptor::host::Checked),
    Stop,
}

/// Persistent worker pool (`victory-tex-prep-0..N`) for parallel fresh-texture
/// staging/ahead-upload prep and read-only recheck fingerprinting, eliminating
/// per-chunk `CreateThread` + kernel affinity/priority syscalls during loading
/// and high-speed driving/warp bursts. Workers steal 8-slot micro-batches via
/// an atomic cursor so a single large 4K texture never stalls the rest of a
/// chunk.
pub(super) struct TexPrepPool {
    run_lock: std::sync::Mutex<()>,
    state: std::sync::Mutex<TexPrepState>,
    wake: std::sync::Condvar,
    done: std::sync::Condvar,
    capacity: usize,
    spawned: std::sync::atomic::AtomicUsize,
}

struct TexPrepState {
    epoch: u64,
    mode: TexPrepMode,
    active_workers: usize,
    completed: usize,
    heap_ptr: usize,
    host_ptr: usize,
    items: Vec<(u32, u64)>,
    recheck_items: Vec<(u32, u64, crate::descriptor::host::Checked)>,
    cursor: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    results: Vec<Vec<FreshSlotOutcome>>,
    recheck_results: Vec<Vec<RecheckOutcome>>,
}

const TEX_PREP_STEAL_BATCH: usize = 8;

pub(super) fn check_recheck_slot(
    index: u32,
    write: u64,
    expected: crate::descriptor::host::Checked,
) -> RecheckOutcome {
    if BAKE_IN_FLIGHT.load(Ordering::Acquire) > 0 {
        return RecheckOutcome::Stop;
    }
    let looked = timed(0, || crate::texture::fingerprint(expected.0, expected.1));
    if looked == expected.2 {
        RecheckOutcome::Unchanged(index, write, expected)
    } else {
        RecheckOutcome::Changed(index, write, expected)
    }
}

impl TexPrepPool {
    pub(super) fn global(min_workers: usize) -> &'static Self {
        static POOL: std::sync::OnceLock<TexPrepPool> = std::sync::OnceLock::new();
        POOL.get_or_init(|| {
            let capacity = tex_prep_workers_override()
                .map_or(4, |n| n.clamp(1, 8))
                .max(min_workers.clamp(1, 8));
            TexPrepPool {
                run_lock: std::sync::Mutex::new(()),
                state: std::sync::Mutex::new(TexPrepState {
                    epoch: 0,
                    mode: TexPrepMode::Fresh,
                    active_workers: 0,
                    completed: 0,
                    heap_ptr: 0,
                    host_ptr: 0,
                    items: Vec::new(),
                    recheck_items: Vec::new(),
                    cursor: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    results: Vec::new(),
                    recheck_results: Vec::new(),
                }),
                wake: std::sync::Condvar::new(),
                done: std::sync::Condvar::new(),
                capacity,
                spawned: std::sync::atomic::AtomicUsize::new(0),
            }
        })
    }

    fn ensure_started(&'static self) -> usize {
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            let mut ok_count = 0usize;
            for wi in 0..self.capacity {
                let pool = self;
                let worker_id = ok_count;
                let spawned = std::thread::Builder::new()
                    .name(format!("victory-tex-prep-{wi}"))
                    .spawn(move || {
                        crate::cores::keep_streaming_worker(
                            "victory-tex-prep",
                            windows_sys::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL,
                        );
                        pool.worker_loop(worker_id);
                    });
                match spawned {
                    Ok(_) => ok_count += 1,
                    Err(e) => {
                        tracing::warn!(worker = wi, error = %e, "could not start persistent victory-tex-prep worker");
                    }
                }
            }
            self.spawned.store(ok_count, Ordering::Release);
        });
        self.spawned.load(Ordering::Acquire)
    }

    fn worker_loop(&self, worker_id: usize) {
        let mut seen_epoch = 0u64;
        loop {
            let (epoch, mode, heap_ptr, host_ptr, items_ptr, items_len, recheck_ptr, recheck_len, cursor) = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                while st.epoch == seen_epoch || worker_id >= st.active_workers {
                    st = self.wake.wait(st).unwrap_or_else(|e| e.into_inner());
                }
                seen_epoch = st.epoch;
                (
                    st.epoch,
                    st.mode,
                    st.heap_ptr,
                    st.host_ptr,
                    st.items.as_ptr(),
                    st.items.len(),
                    st.recheck_items.as_ptr(),
                    st.recheck_items.len(),
                    st.cursor.clone(),
                )
            };
            match mode {
                TexPrepMode::Fresh => {
                    // SAFETY: `run()` holds `run_lock` and blocks on `done` until every
                    // active worker finishes `epoch`, so `heap_ptr`, `host_ptr` (protected
                    // by the caller's `SHADER_HEAPS.read()`), and `st.items` remain
                    // live and immutable for the entire duration of this batch.
                    let refs = unsafe {
                        ParallelHeapRef {
                            heap: &*(heap_ptr as *const crate::descriptor::Heap),
                            host: &*(host_ptr as *const crate::descriptor::host::HostHeap),
                        }
                    };
                    // SAFETY: `st.items` is not mutated until `run()` observes `completed == active_workers`.
                    let slice = unsafe { std::slice::from_raw_parts(items_ptr, items_len) };
                    let mut local_out = Vec::with_capacity(items_len / self.capacity.max(1) + TEX_PREP_STEAL_BATCH);
                    loop {
                        let start = cursor.fetch_add(TEX_PREP_STEAL_BATCH, Ordering::Relaxed);
                        if start >= items_len {
                            break;
                        }
                        let end = (start + TEX_PREP_STEAL_BATCH).min(items_len);
                        for &(index, write) in &slice[start..end] {
                            local_out.push(prep_fresh_ahead_slot(&refs, index, write));
                        }
                    }
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    debug_assert_eq!(st.epoch, epoch);
                    st.results.push(local_out);
                    st.completed += 1;
                    if st.completed == st.active_workers {
                        self.done.notify_one();
                    }
                }
                TexPrepMode::Recheck => {
                    // SAFETY: `run_rechecks()` holds `run_lock` and blocks on `done` until
                    // every active worker finishes `epoch`, so `st.recheck_items` remains
                    // live and immutable for the entire duration of this batch.
                    let slice = unsafe { std::slice::from_raw_parts(recheck_ptr, recheck_len) };
                    let mut local_out = Vec::with_capacity(recheck_len / self.capacity.max(1) + TEX_PREP_STEAL_BATCH);
                    'steal: loop {
                        let start = cursor.fetch_add(TEX_PREP_STEAL_BATCH, Ordering::Relaxed);
                        if start >= recheck_len {
                            break;
                        }
                        let end = (start + TEX_PREP_STEAL_BATCH).min(recheck_len);
                        for &(index, write, expected) in &slice[start..end] {
                            let res = check_recheck_slot(index, write, expected);
                            let stop = matches!(res, RecheckOutcome::Stop);
                            local_out.push(res);
                            if stop {
                                break 'steal;
                            }
                        }
                    }
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    debug_assert_eq!(st.epoch, epoch);
                    st.recheck_results.push(local_out);
                    st.completed += 1;
                    if st.completed == st.active_workers {
                        self.done.notify_one();
                    }
                }
            }
        }
    }

    fn run(
        &'static self,
        refs: &ParallelHeapRef<'_>,
        chunk: &[(u32, u64)],
        requested_workers: usize,
    ) -> Vec<Vec<FreshSlotOutcome>> {
        let available = self.ensure_started();
        if available == 0 {
            let out = chunk.iter().map(|&(i, w)| prep_fresh_ahead_slot(refs, i, w)).collect();
            return vec![out];
        }
        let _guard = self.run_lock.lock().unwrap_or_else(|e| e.into_inner());
        let active = requested_workers.clamp(1, available).min(chunk.len().max(1));
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.mode = TexPrepMode::Fresh;
            st.heap_ptr = std::ptr::from_ref(refs.heap) as usize;
            st.host_ptr = std::ptr::from_ref(refs.host) as usize;
            st.items.clear();
            st.items.extend_from_slice(chunk);
            st.cursor.store(0, Ordering::Relaxed);
            st.results.clear();
            st.results.reserve(active);
            st.active_workers = active;
            st.completed = 0;
            st.epoch = st.epoch.wrapping_add(1);
        }
        self.wake.notify_all();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.completed < st.active_workers {
            st = self.done.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.active_workers = 0;
        std::mem::take(&mut st.results)
    }

    pub(super) fn run_rechecks(
        &'static self,
        chunk: &[(u32, u64, crate::descriptor::host::Checked)],
        requested_workers: usize,
    ) -> Vec<Vec<RecheckOutcome>> {
        let available = self.ensure_started();
        if available == 0 {
            let out = chunk
                .iter()
                .map(|&(i, w, expected)| check_recheck_slot(i, w, expected))
                .collect();
            return vec![out];
        }
        let _guard = self.run_lock.lock().unwrap_or_else(|e| e.into_inner());
        let active = requested_workers.clamp(1, available).min(chunk.len().max(1));
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.mode = TexPrepMode::Recheck;
            st.recheck_items.clear();
            st.recheck_items.extend_from_slice(chunk);
            st.cursor.store(0, Ordering::Relaxed);
            st.recheck_results.clear();
            st.recheck_results.reserve(active);
            st.active_workers = active;
            st.completed = 0;
            st.epoch = st.epoch.wrapping_add(1);
        }
        self.wake.notify_all();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.completed < st.active_workers {
            st = self.done.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.active_workers = 0;
        std::mem::take(&mut st.recheck_results)
    }
}

pub(super) fn tex_prep_workers_override() -> Option<usize> {
    static N: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_TEX_PREP_WORKERS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
    })
}

/// Selects parallel `victory-tex-prep` worker count based on backlog depth and
/// whether streaming workers can spill onto idle CCD0 cores (`VICTORY_STREAMING_SPILL`).
/// Large loading/world-entry backlogs (>= 512 fresh slots) scale to 4 workers
/// when spill is enabled; driving bursts (>= 32) use 3 workers at `BELOW_NORMAL`
/// so texture streaming drains promptly without saturating CCD1 or preempting
/// `NORMAL` title threads.
pub(super) fn prep_workers_for(configured: Option<usize>, fresh_due: usize, spill_on: bool) -> usize {
    if let Some(n) = configured {
        return n.clamp(1, 8);
    }
    if fresh_due >= 512 {
        if spill_on { 4 } else { 3 }
    } else if fresh_due >= 32 && spill_on {
        3
    } else {
        2
    }
}

/// Time slice (ms) for a single `victory-heap-textures` background pass.
/// Kept tight (`32 ms` catchup, `16 ms` normal/burst) so `SHADER_HEAPS.read()`
/// yields 2-3x more often during gameplay warps and streaming bursts.
pub(super) fn async_bg_span_ms(catchup_active: bool, _async_bg_burst: bool, _fresh_due: usize) -> u64 {
    if catchup_active {
        32
    } else {
        16
    }
}

/// Whether `victory-heap-textures` should immediately chain another chunk
/// without sleeping until the next frame. Counting `progressed_now` (in
/// addition to `uploaded_now`) during `catchup_active` prevents loading-screen
/// passes dominated by unmapped `Away` or already-present `Same` slots from
/// pausing before reaching mapped textures behind them.
#[allow(clippy::too_many_arguments)]
pub(super) fn should_chain_burst(
    catchup_active: bool,
    async_bg_burst: bool,
    due_count: u64,
    uploaded_now: usize,
    progressed_now: usize,
    hit_bytes: bool,
    bg_unbounded_frame: bool,
    room: bool,
    critical: bool,
) -> bool {
    let made_progress = uploaded_now > 0 || (catchup_active && progressed_now > 0);
    ((catchup_active && due_count >= 512) || async_bg_burst)
        && made_progress
        && (!hit_bytes || bg_unbounded_frame)
        && room
        && !critical
}

pub(super) fn prep_fresh_ahead_slot(
    refs: &ParallelHeapRef<'_>,
    index: u32,
    write: u64,
) -> FreshSlotOutcome {
    if BAKE_IN_FLIGHT.load(Ordering::Acquire) > 0 {
        return FreshSlotOutcome::Stop;
    }
    let mark = refs.host.texture_slot_write(index);
    if mark == Some(0) {
        return FreshSlotOutcome::Skipped;
    }
    if mark.is_some_and(|cur| cur != write) {
        return FreshSlotOutcome::Fallback(index, write);
    }
    let Some(handle) = refs.heap.handle(index) else {
        return FreshSlotOutcome::Fallback(index, write);
    };
    let Some(held) = crate::descriptor::view(handle) else {
        return FreshSlotOutcome::Fallback(index, write);
    };
    let View::Placed(false, resource_desc, desc) = &held else {
        return FreshSlotOutcome::Fallback(index, write);
    };
    if resource_desc[0] == 1 {
        return FreshSlotOutcome::Fallback(index, write);
    }
    let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
    let first = crate::resource::first_mip(desc);
    let len = crate::resource::placed_bytes_from(resource_desc, first).unwrap_or(1);
    let mapped = timed(1, || crate::texture::mapped_bytes(address as *const u8, len as usize));
    if mapped == 0 {
        return FreshSlotOutcome::Away(index, write);
    }
    if mapped < len {
        return FreshSlotOutcome::Fallback(index, write);
    }
    if !crate::residency::admit_texture_pass(false) {
        return FreshSlotOutcome::Stop;
    }
    if refs.host.texture_slot_made_from(index, handle) {
        return FreshSlotOutcome::Fallback(index, write);
    }
    let placed = timed(6, || crate::descriptor::host::placed_texture(&held));
    if crate::residency::upload_refused() {
        return FreshSlotOutcome::Stop;
    }
    let Some(View::Shader(resource, _)) = placed else {
        return FreshSlotOutcome::Fallback(index, write);
    };
    let resource = resource as This;
    if crate::texture::has_seed_pending(resource) {
        return FreshSlotOutcome::Fallback(index, write);
    }
    let texture = timed(5, || crate::resource::host_resource(resource));
    if crate::residency::upload_refused() {
        return FreshSlotOutcome::Stop;
    }
    let Some(texture) = texture else {
        return FreshSlotOutcome::Fallback(index, write);
    };
    // Check cheap flags BEFORE `unchanged()` so non-fresh / staged / host-written
    // textures never pay a full digest only to fall back to the sequential loop.
    if !crate::texture::title_written(texture) || crate::texture::is_staged(resource) {
        return FreshSlotOutcome::Fallback(index, write);
    }
    if let Some(recheck) = timed(2, || crate::texture::unchanged_with_fingerprint(resource, first)) {
        // Complete `Same` directly here instead of returning `Fallback` (which
        // previously forced the sequential loop to re-hash the same texture a
        // second time, wasting 1.6-3.8 s per 5 s while driving).
        let needs_show_after = crate::pool::fresh(texture) && !crate::texture::ahead::there(resource);
        if needs_show_after {
            return FreshSlotOutcome::Fallback(index, write);
        }
        return FreshSlotOutcome::Same { index, write, handle, recheck: Some(recheck) };
    }
    if !crate::pool::fresh(texture) {
        return FreshSlotOutcome::Fallback(index, write);
    }
    let _ = crate::residency::take_staging_deferred();
    let Some(taken) = rest(3, || crate::texture::ahead::take(resource, first, mapped)) else {
        let _ = crate::residency::take_staging_deferred();
        if crate::residency::upload_refused() {
            return FreshSlotOutcome::Stop;
        }
        return FreshSlotOutcome::Fallback(index, write);
    };
    use crate::texture::ahead::Taken;
    let (job, is_new) = match &taken {
        Taken::New(job) => (job, true),
        Taken::Known(job) => (job, false),
    };
    rest(3, || refs.host.texture_slot_show_ahead(job, index, handle));
    let (at, staged_len) = job.staged_memory();
    let bytes = if is_new {
        rest(3, || crate::texture::ahead::send(job));
        rest(6, || crate::texture::unstage(resource));
        job.staged_bytes()
    } else {
        0
    };
    let print = rest(2, || crate::texture::fingerprint(at, staged_len));
    FreshSlotOutcome::Ahead { index, write, bytes, recheck: (at, staged_len, print) }
}

pub(super) fn run_heap_textures(
    list: &HostList,
    heap: &crate::descriptor::Heap,
    host: &crate::descriptor::host::HostHeap,
    mut sync: Option<&mut BakeSync>,
    async_bg: bool,
    ahead_only: bool,
) -> (bool, bool) {
    if async_bg && BAKE_IN_FLIGHT.load(Ordering::Acquire) > 0 {
        return (false, false);
    }
        /// Marks this thread as the pass's while it runs
        /// (`crate::descriptor::IN_TEXTURE_PASS`).
        struct InPass(bool);
        impl Drop for InPass {
            fn drop(&mut self) {
                crate::descriptor::IN_TEXTURE_PASS.set(self.0);
            }
        }
        let _in_pass = InPass(crate::descriptor::IN_TEXTURE_PASS.replace(true));
        let entered = std::time::Instant::now();
        let mut memory = crate::host::host().and_then(|h| h.video_memory());
        // `VICTORY_TEXTURE_STAGE_MB` sets it: a backlog of tens of thousands of
        // textures (a scene's first minutes) then drains in fewer frames.
        static PER_FRAME_MB: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
        let asked = *PER_FRAME_MB.get_or_init(|| {
            std::env::var("VICTORY_TEXTURE_STAGE_MB").ok().and_then(|v| v.trim().parse::<u64>().ok())
        });
        let per_frame = match asked {
            Some(mb) => mb << 20,
            None => {
                let base = staging_budget_per_frame(memory.map(|[budget, ..]| budget));
                if crate::residency::limited_host_ram() {
                    base.min(128 << 20)
                } else {
                    base
                }
            }
        };
        static FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
        static SPENT: AtomicU64 = AtomicU64::new(0);
        let frame = crate::frame::current();
        if FRAME.swap(frame, Ordering::Relaxed) != frame {
            SPENT.store(0, Ordering::Relaxed);
        }
        // No more of them are made while the card has no room
        // (`resource::room`): by what is alive now, not by what was ever
        // staged (4 GB in all, after which later textures stayed empty for
        // the run). The ones nothing names any more are let go, which
        // makes room again: so the slots are still looked at (the pass
        // returned here, and a slot whose texture had been streamed out
        // kept its host copy for as long as the card was full).
        let mut room = crate::resource::room(memory);
        // Bytes uploaded by this pass since the card was last asked
        // whether it has room: asked again every 32 MiB (a pass may upload
        // 192 MB and more, and one asking a pass let the queue run some
        // 400 MB past its line while the world loaded: run 193).
        let mut since_asked = 0u64;
        if !room {
            HEAP_TEXTURES_FULL.fetch_add(1, Ordering::Relaxed);
            once!("textures picked by index: the card has no room for more; they wait");
        }
        let mut refused = 0;
        let baking = crate::texture::BAKING.get();
        let required = PASS_BUDGET.get().is_some_and(|(_, _, bake)| bake);
        let frame_pass = !required && !baking && sync.is_none();
        static CATCHUP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let catchup = *CATCHUP.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_CATCHUP").is_none_or(|v| v != "0"));
        let pressured = crate::residency::pressured();
        let critical = crate::residency::critical_commit();
        let vram_budget = memory.map(|[budget, ..]| budget);
        // With `VICTORY_DUE_INDEX=1` and `VICTORY_TEXSPK_PASS_MS` set, skip the
        // queue prep and due snapshot when this frame's pass time ceiling is
        // already spent (even under catch-up scaling), while still flipping
        // views whose uploads finished. Gate the time ceiling on `critical`
        // commit exhaustion rather than soft `pressured` (`avail_phys <= 3 GiB`),
        // because soft physical pressure is permanent on 32 GiB hosts with
        // plenty of commit/VRAM and throttled scene-load catch-up to 8 ms/frame.
        if crate::descriptor::host::due_index()
            && frame_pass
            && !async_bg
            && let Some(cap) = texspk_pass_ms()
            && PASS_FRAME.load(Ordering::Relaxed) == frame
        {
            let max_cap = texspk_cap_ms(cap, vram_budget, room, critical, catchup && room && !critical);
            if PASS_FRAME_NANOS.load(Ordering::Relaxed) >= max_cap.saturating_mul(1_000_000) {
                before(1, || {
                    host.texture_views_remade();
                    host.texture_slots_flip();
                });
                return (false, false);
            }
        }
        before(0, || {
            // Room again: the slots held back while the card was full are
            // due now (`full_card_pass`).
            if room {
                host.texture_slots_room(frame);
            }
            // Slots whose texture's memory the runtime mapped, unmapped or
            // wrote since the last pass are due again.
            host.texture_slots_remapped(frame);
            if baking {
                host.texture_slots_bake_written(frame);
            }
            host.texture_slots_short(frame);
        });
        before(1, || {
            // The slots of textures whose first level with memory (levels
            // on demand), or whose host copy for one with more levels,
            // changed since the last pass are made again from it; those
            // whose new view's upload has run are made from that.
            host.texture_views_remade();
            host.texture_slots_flip();
        });
        // And with room, the textures whose upload left a held level
        // without the card's memory are uploaded again.
        if room {
            before(0, || host.texture_slots_waiting(frame));
        }
        // (And what the queue knew of each, `known`, plus the exact range of
        // genuinely brand-new `fresh` slots excluding `Away` retries.)
        let due_cap = if baking { 1 << 16 } else if async_bg { 8192 } else { 4096 };
        let (mut due, mut known, fresh_range, census) = before(2, || host.texture_slots_due_known_fresh(frame, due_cap));
        // (Those that are due later after all that are due.)
        let on_time = due.len();
        if baking {
            before(2, || {
                let taken: std::collections::HashSet<u32> = due.iter().map(|&(index, _)| index).collect();
                static AHEAD: AtomicU64 = AtomicU64::new(u64::MAX);
                let again = AHEAD.swap(frame, Ordering::Relaxed) == frame;
                let (ahead, ahead_known, _) = host.texture_slots_due_known(frame + BAKE_AHEAD[usize::from(again)], 1 << 16);
                for (slot, knew) in ahead.into_iter().zip(ahead_known) {
                    if !taken.contains(&slot.0) {
                        due.push(slot);
                        known.push(knew);
                    }
                }
            });
        }
        HEAP_TEXTURES_WAITING.store(census[0], Ordering::Relaxed);
        for (count, now) in HEAP_TEXTURES_QUEUE.iter().zip(census) {
            count.store(now, Ordering::Relaxed);
        }
        // Where the card's memory is, and what the due slots would need
        // (`VICTORY_CARD_ACCOUNTING=1`; a line when the card first has no
        // room, and every five seconds after it).
        State::card_accounting(heap, host, frame, room);
        // The frames in about eight seconds, between 32 and 512: how long a
        // slot with nothing to upload waits at most for its next polling look.
        // Because `xmem` already wakes mapped slots via `texture_slots_remapped`,
        // a wider ceiling cuts wasted `memory not there` polling probes by ~2-4x
        // during high-speed open-world driving while preserving a safety fallback.
        static PASSED: AtomicU64 = AtomicU64::new(0);
        let now = crate::host::now_ms();
        let took = now.saturating_sub(PASSED.swap(now, Ordering::Relaxed)).max(1);
        let most = (8000 / took).clamp(32, 512);
        let mut first_upload_stopped = false;
        let mut consec_byte_refusals = 0usize;
        let rate_retry_frames =
            first_upload_retry_frames(FirstUploadDecision::WindowRefusedBytes, most, took, false);
        // What a table entry of a texture a shader samples says.
        let sampled = UsedResource {
            kind: ResourceType::Srv,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 8,
            user_data: 0,
            slot: 0,
        };
        // Also within a time per pass: the pass runs on a thread that
        // records the frame, and making and staging 192 MB of textures took
        // 1.6-2.2 s of each of the world's first twenty frames (run 20).
        // The rest waits for the next frames, as it does past the bytes.
        static SPAN_MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let span = std::time::Duration::from_millis(*SPAN_MS.get_or_init(|| {
            let unset = if cfg!(test) { 250 } else { 64 };
            std::env::var("VICTORY_TEXTURE_STAGE_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(unset)
        }));
        // A backlog of never-uploaded textures (e.g. world entry: 38,000 fresh
        // slots causing untextured white/clay models) gets an aggressive catch-up
        // burst until the fresh backlog drains, while keeping calm gameplay
        // recheck bursts at the normal cap. Gate the time budget on `critical`
        // commit exhaustion rather than soft `pressured` (`prefetch_limit` below
        // still keeps staging bytes capped under soft pressure);
        // `VICTORY_TEXTURE_CATCHUP=0` keeps the plain budget.
        // Count ONLY genuinely never-seen `fresh` slots (excluding 16k-20k
        // previously-unmapped `Away` open-world slots that used to falsely
        // latch `catchup_active` on every driving frame).
        let fresh_due = fresh_range.len();
        let catchup_active = catchup && fresh_due >= 512 && on_time >= 512 && room && !critical;
        // High-speed driving streams 32-450 fresh road/grass/building mips per
        // frame (below the 512 world-entry cliff). Give the dedicated background
        // `victory-heap-textures` worker (`async_bg`) a driving burst tier from
        // 32 fresh slots upward without relaxing foreground frame caps.
        let async_bg_burst = async_bg && catchup && fresh_due >= 32 && room && !critical;
        let (per_frame, span) = if catchup_active { (per_frame * 3, span * 3) } else { (per_frame, span) };
        // A run made early (`State::early_textures`) has a budget of its
        // own: its bytes on top of what the frame has spent so far.
        // (Not `most`: that is the longest wait between looks, used below.)
        let (span, bytes_at_most) = match PASS_BUDGET.get() {
            Some((ms, bytes, _)) => {
                (std::time::Duration::from_millis(ms), SPENT.load(Ordering::Relaxed).saturating_add(bytes))
            }
            None => (span, per_frame),
        };
        // Apply the shared frame ceiling after early-pass and catch-up budgets.
        // A bake samples its inputs immediately and cannot retry that draw.
        // During a fresh-texture catch-up burst with free VRAM and plenty of
        // commit (`!critical`) while the reusable staging pool is small
        // (< 256 MiB), allow up to 192 MiB/frame even under soft physical
        // pressure so scene-load backlogs clear without hitting the 64 MiB cap.
        let bytes_at_most = if required || asked.is_some() {
            bytes_at_most
        } else {
            let staging = crate::texture::live_staging_bytes();
            let acute_tight = !room && crate::residency::acute_physical_pressure();
            let capped = crate::residency::prefetch_limit(
                bytes_at_most,
                pressured,
                critical || acute_tight,
                crate::residency::limited_host_ram(),
                staging,
            );
            if (catchup_active || async_bg_burst) && !critical && staging < (256 << 20) {
                let burst = if async_bg { 384 << 20 } else { 192 << 20 };
                capped.max(bytes_at_most.min(burst))
            } else {
                capped
            }
        };

        // A frame's runs of the pass (its own and the early ones, not those
        // before a bake) within `VICTORY_TEXSPK_PASS_MS` together
        // ([`texspk_pass_ms`]). On the dedicated background worker during a
        // fresh marina/streaming backlog (`catchup_active`), slice into 100 ms
        // chunks so `texture_slots_due_known` lock overhead drops ~4x while
        // `SHADER_HEAPS.read()` still yields promptly.
        // Dedicated background worker (`async_bg`) never blocks `victory-submit`
        // or `victory-list-*`, so give it its own 32 ms (driving/catch-up burst)
        // or 16 ms (calm) slice instead of sharing the foreground 8 ms
        // `VICTORY_TEXSPK_PASS_MS` ceiling.
        let span = if async_bg {
            std::time::Duration::from_millis(async_bg_span_ms(catchup_active, async_bg_burst, fresh_due))
        } else {
            match texspk_pass_ms() {
                Some(cap) if frame_pass => {
                    if PASS_FRAME.swap(frame, Ordering::Relaxed) != frame {
                        PASS_FRAME_NANOS.store(0, Ordering::Relaxed);
                    }
                    let cap = texspk_cap_ms(cap, vram_budget, room, critical, catchup_active);
                    pass_span_left(span, cap, PASS_FRAME_NANOS.load(Ordering::Relaxed))
                }
                _ => span,
            }
        };
        let began = std::time::Instant::now();
        HEAP_TEXTURE_REST[7].fetch_add(began.duration_since(entered).as_nanos() as u64, Ordering::Relaxed);
        // The frame's pass, the early one, or the one before a bake.
        let kind = match PASS_BUDGET.get() {
            None => 0,
            Some((_, _, false)) => 1,
            Some((_, _, true)) => 2,
        };
        HEAP_TEXTURE_PASSES[kind].fetch_add(1, Ordering::Relaxed);
        if sync.is_none() {
            BAKE_SERVED.store(0, Ordering::Relaxed);
        }
        let mut served = true;
        let mut hit_bytes = false;
        let mut uploaded_now = 0usize;
        let mut progressed_now = 0usize;
        let mut pass_bytes = 0u64;
        let mut tells = Tells { host, told: Vec::with_capacity(Tells::BATCH), rechecks: Vec::new() };
        use crate::descriptor::host::Told;
        let bg_unbounded_frame = async_bg
            && (catchup_active || async_bg_burst)
            && !critical
            && room
            && crate::texture::live_staging_bytes() < (256 << 20);
        // Parallel fresh marina/world-entry and high-speed driving catch-up,
        // plus parallel read-only `Recheck` fingerprinting: spread
        // `CreatePlacedResource` + staging + `ahead::take` + `fingerprint`
        // across streaming workers so both loading/scene loads (35k+) and
        // driving/warp bursts drain promptly without saturating CCD1.
        enum SeqRecheck {
            Pending(Option<crate::descriptor::host::Checked>),
            AlreadyChanged(crate::descriptor::host::Checked),
        }
        let mut seq_items: Vec<((u32, u64), SeqRecheck)> = Vec::new();
        let mut recheck_items: Vec<(u32, u64, crate::descriptor::host::Checked)> = Vec::new();
        let parallel_enabled = crate::toggled!("VICTORY_PARALLEL_TEX_CATCHUP");
        let prep_workers = prep_workers_for(
            tex_prep_workers_override(),
            fresh_due,
            crate::cores::streaming_spill_enabled(),
        );
        let use_parallel = parallel_enabled
            && async_bg
            && (catchup_active || async_bg_burst)
            && !baking
            && sync.is_none()
            && room
            && crate::descriptor::host::show_after()
            && crate::texture::ahead::on()
            && fresh_due >= 32
            && prep_workers > 1;
        let can_parallel_recheck = parallel_enabled && async_bg && !baking && sync.is_none();
        let mut stopped = false;
        if use_parallel || can_parallel_recheck {
            let mut fresh_items = if use_parallel { Vec::with_capacity(fresh_due) } else { Vec::new() };
            seq_items.reserve(due.len().saturating_sub(if use_parallel { fresh_due } else { 0 }));
            for (pos, (item, knew)) in due.into_iter().zip(known).enumerate() {
                if use_parallel && fresh_range.contains(&pos) && knew.is_none() {
                    fresh_items.push(item);
                } else if can_parallel_recheck && let Some(expected) = knew {
                    recheck_items.push((item.0, item.1, expected));
                } else {
                    seq_items.push((item, SeqRecheck::Pending(knew)));
                }
            }
            if use_parallel {
                let refs = ParallelHeapRef { heap, host };
                let workers = prep_workers;
                for chunk in fresh_items.chunks(512) {
                    if BAKE_IN_FLIGHT.load(Ordering::Acquire) > 0 {
                        served = false;
                        stopped = true;
                        break;
                    }
                    let at_time = began.elapsed() > span;
                    let at_bytes = if bg_unbounded_frame {
                        pass_bytes >= (384 << 20)
                    } else {
                        SPENT.load(Ordering::Relaxed) >= bytes_at_most
                    };
                    if at_time || at_bytes || !room {
                        HEAP_TEXTURE_PASSES[if at_time { 6 } else { 7 }].fetch_add(1, Ordering::Relaxed);
                        served = false;
                        hit_bytes = at_bytes && !at_time;
                        stopped = true;
                        break;
                    }
                    let pool = TexPrepPool::global(workers);
                    let batch_results = pool.run(&refs, chunk, workers);
                    for worker_out in batch_results {
                        for res in worker_out {
                            match res {
                                FreshSlotOutcome::Skipped => {}
                                FreshSlotOutcome::Away(index, write) => {
                                    outcome(slot_outcome::TAKEN);
                                    HEAP_TEXTURES_AWAY.fetch_add(1, Ordering::Relaxed);
                                    outcome(slot_outcome::AWAY);
                                    rest(0, || host.texture_slot_gone(index));
                                    tells.tell(index, write, Told::Later(frame, most));
                                    progressed_now += 1;
                                }
                                FreshSlotOutcome::Same { index, write, handle, recheck } => {
                                    outcome(slot_outcome::TAKEN);
                                    HEAP_TEXTURES_SAME.fetch_add(1, Ordering::Relaxed);
                                    outcome(slot_outcome::SAME);
                                    rest(0, || host.texture_slot_here(index));
                                    shown(0, || {
                                        let _ = host.mirror(index, handle, true);
                                    });
                                    tells.tell(index, write, match recheck {
                                        Some((at, slen, print)) => {
                                            let (wait, looks) = first_look(at, RECHECK_FRAMES[0], 0);
                                            Told::Recheck(frame + wait, (at, slen), print, looks, frame)
                                        }
                                        None => Told::Done(None),
                                    });
                                    progressed_now += 1;
                                }
                                FreshSlotOutcome::Ahead { index, write, bytes, recheck: (at, len, print) } => {
                                    outcome(slot_outcome::TAKEN);
                                    outcome(slot_outcome::AHEAD);
                                    rest(0, || host.texture_slot_here(index));
                                    SPENT.fetch_add(bytes, Ordering::Relaxed);
                                    pass_bytes += bytes;
                                    since_asked += bytes;
                                    if room && since_asked >= 32 << 20 {
                                        since_asked = 0;
                                        (memory, room) = rest(6, || {
                                            let current = crate::host::host().and_then(|h| h.video_memory());
                                            (current, crate::resource::room(current))
                                        });
                                    }
                                    HEAP_TEXTURE_BYTES.fetch_add(bytes, Ordering::Relaxed);
                                    HEAP_TEXTURES.fetch_add(1, Ordering::Relaxed);
                                    uploaded_now += 1;
                                    progressed_now += 1;
                                    let (wait, looks) = first_look(at, RECHECK_FRAMES[0], 0);
                                    tells.tell(index, write, Told::Recheck(frame + wait, (at, len), print, looks, frame));
                                }
                                FreshSlotOutcome::Fallback(index, write) => {
                                    if ahead_only {
                                        served = false;
                                    } else {
                                        seq_items.push(((index, write), SeqRecheck::Pending(None)));
                                    }
                                }
                                FreshSlotOutcome::Stop => {
                                    served = false;
                                    stopped = true;
                                }
                            }
                        }
                    }
                    if stopped {
                        break;
                    }
                }
            }
            if !stopped {
                let recheck_workers = prep_workers_for(
                    tex_prep_workers_override(),
                    recheck_items.len(),
                    crate::cores::streaming_spill_enabled(),
                );
                if recheck_items.len() >= 32 && recheck_workers > 1 {
                    let pool = TexPrepPool::global(recheck_workers);
                    let mut claimed_chunk: Vec<(u32, u64, crate::descriptor::host::Checked)> = Vec::with_capacity(256);
                    for chunk in recheck_items.chunks(256) {
                        if BAKE_IN_FLIGHT.load(Ordering::Acquire) > 0 {
                            served = false;
                            stopped = true;
                            break;
                        }
                        if began.elapsed() > span {
                            HEAP_TEXTURE_PASSES[6].fetch_add(1, Ordering::Relaxed);
                            served = false;
                            stopped = true;
                            break;
                        }
                        claimed_chunk.clear();
                        for &(index, write, expected) in chunk {
                            let mark = host.texture_slot_write(index);
                            if mark == Some(0) {
                                continue;
                            }
                            if mark.is_some_and(|cur| cur != write) {
                                seq_items.push(((index, write), SeqRecheck::Pending(Some(expected))));
                                continue;
                            }
                            if frame_pass {
                                let Some(claim) = host.claim_texture_recheck(index, write, frame, expected) else {
                                    continue;
                                };
                                tells.rechecks.push(claim);
                            }
                            claimed_chunk.push((index, write, expected));
                        }
                        if claimed_chunk.is_empty() {
                            continue;
                        }
                        let batch_results = pool.run_rechecks(&claimed_chunk, recheck_workers);
                        for worker_out in batch_results {
                            for res in worker_out {
                                match res {
                                    RecheckOutcome::Unchanged(index, write, (at, len, print, looks, uploaded)) => {
                                        outcome(slot_outcome::TAKEN);
                                        HEAP_TEXTURES_RECHECKED[0].fetch_add(1, Ordering::Relaxed);
                                        outcome(slot_outcome::UNCHANGED);
                                        let next = if looks == PAINTED && painted_every() > 0 {
                                            Some((painted_every(), PAINTED))
                                        } else {
                                            RECHECK_FRAMES.get(usize::from(looks) + 1).map(|&wait| (wait, looks + 1))
                                        };
                                        tells.tell(index, write, match next {
                                            Some((wait, looks)) => Told::Recheck(frame + wait, (at, len), print, looks, uploaded),
                                            None => Told::Done(None),
                                        });
                                    }
                                    RecheckOutcome::Changed(index, write, expected) => {
                                        seq_items.push(((index, write), SeqRecheck::AlreadyChanged(expected)));
                                    }
                                    RecheckOutcome::Stop => {
                                        served = false;
                                        stopped = true;
                                    }
                                }
                            }
                        }
                        if stopped {
                            break;
                        }
                    }
                } else {
                    for (index, write, expected) in recheck_items {
                        seq_items.push(((index, write), SeqRecheck::Pending(Some(expected))));
                    }
                }
            }
            if stopped {
                seq_items.clear();
            }
        } else {
            seq_items = due
                .into_iter()
                .zip(known)
                .map(|(item, knew)| (item, SeqRecheck::Pending(knew)))
                .collect();
        }
        for ((index, write), seq_recheck) in seq_items {
            if async_bg && BAKE_IN_FLIGHT.load(Ordering::Acquire) > 0 {
                served = false;
                break;
            }
            let at_time = began.elapsed() > span;
            let at_bytes = if bg_unbounded_frame {
                pass_bytes >= (384 << 20)
            } else {
                SPENT.load(Ordering::Relaxed) >= bytes_at_most
            };
            if at_time || at_bytes {
                HEAP_TEXTURE_PASSES[if at_time { 6 } else { 7 }].fetch_add(1, Ordering::Relaxed);
                served = false;
                hit_bytes = at_bytes && !at_time;
                break;
            }
            let mark = host.texture_slot_write(index);
            if !baking && sync.is_none() && mark == Some(0) {
                // Already left the queue (finished by a concurrent pass, read
                // through a table, made stale, or overwritten with a non-texture):
                // nothing to tell back (`TextureQueue::same` would drop it).
                continue;
            }
            outcome(slot_outcome::TAKEN);
            // A placed texture whose memory is not mapped (not streamed in
            // yet, or streamed out again: the heap keeps tens of thousands
            // of such views) gets no host texture; looked at again soon (a
            // title writes a texture's view before its pages are mapped,
            // and the pass runs early in a frame). One of which some is
            // mapped (a texture streaming in: its smaller mips lie at the
            // start of its memory and arrive first) is uploaded with what
            // is there, and again when more is. (It was uploaded again
            // every 120 frames, changed or not; and asked by its first
            // page alone, one whose first page is the one missing counted
            // as not there.)
            // A slot uploaded whole is looked at again a few times
            // (`RECHECK_FRAMES`): the title writes a texture's view, and
            // may fill the texture's memory itself only afterwards, with
            // no descriptor write and nothing from the runtime to tell of
            // it. The host copy then kept what the memory held at the
            // first look for the rest of the run. The look reads 48 KiB;
            // only a changed texture is uploaded again.
            // `VICTORY_HEAP_RECHECK=0`: uploaded once, as before.
            // One found changed by such a look is looked at in the next frame
            // again: the textures left that change unnoticed are ones the
            // title paints all the time through another view of their pages
            // (all their blocks are shown at other addresses too), and each
            // was shown four frames late, over and over.
            let mut again_in = RECHECK_FRAMES[0];
            // The look count the upload's next look starts from ([`PAINTED`]).
            let mut looks_next = 0;
            // What the queue knew of it when the slots due were taken, while
            // its marks say it holds the write handed out still; else (or with
            // `VICTORY_QUEUE_BATCH=0`) asked now. Parallel recheck workers
            // already verified `AlreadyChanged` slots and hold their claim in
            // `tells.rechecks`.
            let changed_expected = match seq_recheck {
                SeqRecheck::AlreadyChanged(expected) => Some(expected),
                SeqRecheck::Pending(knew) => {
                    let checked = match mark {
                        Some(cur) if cur == write => knew,
                        Some(0) => None,
                        _ => rest(0, || host.texture_slot_checked(index)),
                    };
                    if let Some(expected @ (at, len, print, looks, uploaded)) = checked {
                        // An ordinary pass can leave a recheck to another pass.
                        // Bakes must record their own inputs before sampling them.
                        if frame_pass {
                            let Some(claim) = host.claim_texture_recheck(index, write, frame, expected) else {
                                continue;
                            };
                            tells.rechecks.push(claim);
                        }
                        let looked = timed(0, || crate::texture::fingerprint(at, len));
                        if looked == print {
                            HEAP_TEXTURES_RECHECKED[0].fetch_add(1, Ordering::Relaxed);
                            outcome(slot_outcome::UNCHANGED);
                            let next = if looks == PAINTED && painted_every() > 0 {
                                Some((painted_every(), PAINTED))
                            } else {
                                RECHECK_FRAMES.get(usize::from(looks) + 1).map(|&wait| (wait, looks + 1))
                            };
                            tells.tell(index, write, match next {
                                Some((wait, looks)) => Told::Recheck(frame + wait, (at, len), print, looks, uploaded),
                                None => Told::Done(None),
                            });
                            continue;
                        }
                        Some(expected)
                    } else {
                        None
                    }
                }
            };
            if let Some((at, len, _print, looks, uploaded)) = changed_expected {
                again_in = 1;
                if painted_every() > 0 {
                    (again_in, looks_next) = (painted_every(), PAINTED);
                    painted_at(at);
                }
                let n = HEAP_TEXTURES_RECHECKED[1].fetch_add(1, Ordering::Relaxed);
                if n < 200 || n.is_multiple_of(1000) {
                    // Whether its pages are the title's at other addresses
                    // too: what is written there is told of there alone.
                    let elsewhere = crate::inplace::shown_elsewhere(at as usize & !0xffff, (at + len) as usize);
                    let first = heap.handle(index).and_then(crate::descriptor::view).map_or(0, |view| match view {
                        View::Placed(false, _, desc) => crate::resource::first_mip(&desc),
                        _ => 0,
                    });
                    tracing::warn!(
                        first_level = first,
                        blocks_shown_elsewhere = elsewhere.len(),
                        slot = index,
                        address = format_args!("{at:#x}"),
                        bytes = len,
                        frames_after_upload = frame.saturating_sub(uploaded),
                        looks,
                        changed = n + 1,
                        "a texture picked by index changed after its upload with nothing to tell of it: uploaded again"
                    );
                }
            }
            let mut partly = None;
            let mut there = None;
            let mut placed_len = 1u64;
            let mut is_texture = false;
            let mut first_upload = false;
            // The view the slot holds now, read once for the looks below.
            let held = rest(1, || heap.handle(index).and_then(crate::descriptor::view));
            if let Some(View::Placed(false, resource, desc)) = &held && resource[0] != 1 {
                is_texture = true;
                let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                let first = crate::resource::first_mip(desc);
                let len = crate::resource::placed_bytes_from(resource, first).unwrap_or(1);
                placed_len = len;
                let mapped = timed(1, || crate::texture::mapped_bytes(address as *const u8, len as usize));
                if mapped == 0 {
                    HEAP_TEXTURES_AWAY.fetch_add(1, Ordering::Relaxed);
                    outcome(slot_outcome::AWAY);
                    // Streamed out: what the slot showed is let go.
                    rest(0, || host.texture_slot_gone(index));
                    tells.tell(index, write, Told::Later(frame, most));
                    progressed_now += 1;
                    continue;
                }
                rest(0, || host.texture_slot_here(index));
                there = Some(mapped);
                if mapped < len {
                    if mapped <= rest(0, || host.texture_slot_mapped(index)) {
                        HEAP_TEXTURES_PARTLY[0].fetch_add(1, Ordering::Relaxed);
                        outcome(slot_outcome::NO_MORE);
                        tells.tell(index, write, Told::Later(frame, most));
                        continue;
                    }
                    if !crate::texture::committed(address as *const u8, 1) {
                        HEAP_TEXTURES_PARTLY[2].fetch_add(1, Ordering::Relaxed);
                    }
                    partly = Some(mapped);
                }
            } else if let Some(View::Shader(object, _)) = &held
                && let Some(len) = crate::resource::object_texture_bytes(*object as This)
            {
                placed_len = len.max(1);
            }
            // A texture object the host renders to or writes holds the
            // host's own contents: nothing to bring up to date, and this
            // pass is no use of it (its host copy is made when something
            // uses it, and its slots then: `descriptor::make_waiting`).
            if let Some(View::Shader(object, _)) = held
                && crate::resource::buffer_bytes(object as This).is_none()
            {
                if !crate::resource::title_fills(object as This) {
                    outcome(slot_outcome::NOTHING);
                    HEAP_TEXTURE_NOTHING[0].fetch_add(1, Ordering::Relaxed);
                    tells.tell(index, write, Told::Done(None));
                    continue;
                }
                is_texture = true;
                placed_len = crate::resource::texture_bytes(object as This).unwrap_or(1);
            }
            // From here on a host texture is made: not without room. The
            // slot stays due.
            // Not so a slot already made from this very view: its host
            // texture exists, and uploading it again takes none of the
            // card's memory. It was refused all the same, so a texture the
            // title filled after its first upload kept its empty host copy
            // from the moment the card reached the line, which is the first
            // world frame in eight launches of nine: the same slots were
            // found changed again at every pass and never uploaded (run
            // 179: 33,000 such findings), and the main character's face
            // had its colour only in the launches that entered the world
            // under the line. `VICTORY_REUPLOAD_WHEN_FULL=0`: refused, as
            // before.
            let mut first_upload_attempt = false;
            let mut reuse_reservation: Option<crate::pool::TextureReuseReservation> = None;
            if !room && is_texture {
                let has_its_texture = rest(1, || heap.handle(index).is_some_and(|handle| host.texture_slot_made_from(index, handle)));
                if !has_its_texture {
                    first_upload_attempt = true;
                    // Once the temporary rate limit has fired in this pass,
                    // park remaining brand-new slots cheaply WITHOUT breaking
                    // out of the loop so later `mapped == 0` slots still run
                    // `texture_slot_gone` (reclaiming VRAM) and existing
                    // `has_its_texture == true` slots still reupload (`P1-B12`).
                    if first_upload_stopped {
                        if baking {
                            served = false;
                        }
                        refused += 1;
                        outcome(slot_outcome::HELD);
                        tells.tell(index, write, Told::Held(frame + rate_retry_frames));
                        if refused >= 4096 {
                            served = false;
                            break;
                        }
                        continue;
                    }
                    // A slot with no host texture at all is the black face:
                    // `has_its_texture` cannot help it. Admit a bounded
                    // number of first uploads just over the line, up to the
                    // hard 80% ceiling that keeps the target/buffer reserves.
                    let reserve = placed_len;
                    let visible = crate::sampled::sampled_lately(index, 120).unwrap_or(true);
                    let mut acute_refused = false;
                    let decision = if !visible {
                        FIRST_UPLOAD_STATS.note_visibility(false);
                        FirstUploadDecision::NotVisible
                    } else {
                        FIRST_UPLOAD_STATS.note_visibility(true);
                        let why = rest(6, || crate::resource::room_for_first_upload_why(memory, reserve));
                        if why != crate::resource::FirstUpload::Allow {
                            FirstUploadDecision::RoomRefused(why)
                        } else {
                            FIRST_UPLOAD_STATS.note_room_allowed();
                            // Try the independent bounded pool-reuse lane first
                            // (`P0-B2` + `P0-B5`): requires `HostRamZone::Green`,
                            // no shared spill, and an actual pre-reserved slice in
                            // an already-resident texture pool block (zero VRAM growth).
                            if let Some(res) = try_reserve_first_upload_reuse(reserve, memory) {
                                reuse_reservation = Some(res);
                                FirstUploadDecision::WindowReserved
                            } else {
                                let (win_out, acute_capped) = first_upload_reserve_outcome(reserve, memory, reserve);
                                match win_out {
                                    FirstUploadWindowOutcome::Admitted => FirstUploadDecision::WindowReserved,
                                    FirstUploadWindowOutcome::OversizedWaiting => {
                                        if acute_capped {
                                            acute_refused = true;
                                            FIRST_UPLOAD_STATS.record(FirstUploadDecision::HostPressureRefused, 0);
                                        }
                                        FirstUploadDecision::OversizedWaiting
                                    }
                                    FirstUploadWindowOutcome::RefusedBytes => {
                                        if acute_capped {
                                            acute_refused = true;
                                            FIRST_UPLOAD_STATS.record(FirstUploadDecision::HostPressureRefused, 0);
                                        }
                                        FirstUploadDecision::WindowRefusedBytes
                                    }
                                    FirstUploadWindowOutcome::RefusedCount => {
                                        if acute_capped {
                                            acute_refused = true;
                                            FIRST_UPLOAD_STATS.record(FirstUploadDecision::HostPressureRefused, 0);
                                        }
                                        FirstUploadDecision::WindowRefusedCount
                                    }
                                }
                            }
                        }
                    };
                    FIRST_UPLOAD_STATS.record(decision, 0);
                    first_upload = decision == FirstUploadDecision::WindowReserved;
                    if !first_upload {
                        if baking {
                            served = false;
                        }
                        refused += 1;
                        outcome(slot_outcome::HELD);
                        let retry_kind = if acute_refused {
                            FirstUploadDecision::HostPressureRefused
                        } else {
                            decision
                        };
                        let retry_in = first_upload_retry_frames(
                            retry_kind,
                            most,
                            took,
                            crate::residency::critical_commit(),
                        );
                        tells.tell(index, write, Told::Held(frame + retry_in));
                        match decision {
                            FirstUploadDecision::WindowRefusedCount => {
                                consec_byte_refusals = 0;
                                first_upload_stopped = true;
                            }
                            FirstUploadDecision::WindowRefusedBytes => {
                                // Only stop further first-upload probes after repeated
                                // consecutive byte refusals (`>= 8`) so one large texture
                                // refusal does not cut off smaller textures that still fit (`P1-14`).
                                consec_byte_refusals += 1;
                                if consec_byte_refusals >= 8 {
                                    first_upload_stopped = true;
                                }
                            }
                            _ => {
                                consec_byte_refusals = 0;
                            }
                        }
                        if refused >= 1024 {
                            first_upload_stopped = true;
                        }
                        if refused >= 4096 {
                            served = false;
                            break;
                        }
                        continue;
                    }
                    consec_byte_refusals = 0;
                } else {
                    let n = HEAP_TEXTURES_REUPLOADED_FULL.fetch_add(1, Ordering::Relaxed) + 1;
                    if n == 1 || n.is_multiple_of(500) {
                        tracing::info!(
                            so_far = n,
                            slot = index,
                            "a texture already on the card is brought up to date although the card has no room for new ones"
                        );
                    }
                }
            }
            // Gate new host texture creation / staging on commit reserve after
            // `mapped == 0` reclamation (`texture_slot_gone`) has run, and
            // before mirroring a slot to an unuploaded texture.
            let admit_ok = rest(6, || crate::residency::admit_texture_pass(required));
            let admitted_n = finalize_first_upload_admission(
                first_upload_attempt,
                first_upload,
                admit_ok,
                &FIRST_UPLOAD_STATS,
                &HEAP_TEXTURES_FIRST_FULL,
                if admit_ok && first_upload { crate::host::now_ms() } else { 0 },
            );
            if !admit_ok {
                drop(reuse_reservation);
                served = false;
                break;
            }
            // If this slot was admitted via the bounded pool-reuse lane, enter
            // the strict no-growth `TextureReuseGuard` for this slot's mirror /
            // bake creation so `pool::texture` consumes our reserved slice and
            // NEVER falls through to `CreateHeap` / `CreateCommittedResource`.
            let _reuse_guard = reuse_reservation.map(crate::pool::TextureReuseGuard::enter);
            if let Some(n) = admitted_n
                && (n == 1 || n.is_multiple_of(250))
            {
                tracing::info!(
                    so_far = n,
                    slot = index,
                    bytes = placed_len,
                    "a first host texture was admitted just over the room line (black face fix)"
                );
            }
            // A slot that shows the texture by an earlier view of it (one
            // from another level) goes on doing so until the upload of what
            // the new one shows has run.
            let sync_bake = sync.is_some();
            let shows_other = !baking
                && !sync_bake
                && crate::resource::held_only()
                && rest(1, || heap.handle(index).is_some_and(|handle| host.texture_slot_shows_other(index, handle)));
            // A slot that shows nothing of it yet, or something else, shows it
            // when the upload has run too.
            let late = !shows_other
                && !baking
                && !sync_bake
                && crate::descriptor::host::show_after()
                && rest(1, || heap.handle(index).is_some_and(|handle| !host.texture_slot_made_from(index, handle)));
            if ahead_only && !late && !shows_other {
                served = false;
                continue;
            }
            // When in the strict no-growth pool-reuse lane (`P0-7`), materialize
            // the host texture BEFORE calling `host.mirror` / `prepare_bake_slot`.
            // If the reserved slice misses (e.g. layout/alignment mismatch), park
            // the slot with `Told::Held` without ever letting `mirror()` cache a
            // neutral placeholder descriptor under the slot's real key.
            if _reuse_guard.is_some() {
                let _ = crate::pool::take_texture_reuse_miss();
                let pre_ok = match &held {
                    Some(view @ View::Placed(..)) => timed(6, || {
                        crate::descriptor::host::placed_texture(view).and_then(|v| match v {
                            View::Shader(res, _) => crate::resource::host_resource(res as This),
                            _ => None,
                        })
                    })
                    .is_some(),
                    Some(View::Shader(res, _)) => {
                        timed(6, || crate::resource::host_resource(*res as This)).is_some()
                    }
                    _ => true,
                };
                if crate::residency::upload_refused() {
                    served = false;
                    break;
                }
                if !pre_ok && crate::pool::take_texture_reuse_miss() {
                    if baking {
                        served = false;
                    }
                    outcome(slot_outcome::HELD);
                    tells.tell(index, write, Told::Held(frame + rate_retry_frames));
                    continue;
                }
            }
            let (view, bake_key) = timed(6, || {
                if sync_bake {
                    match heap.handle(index).and_then(|handle| host.prepare_bake_slot(index, handle)) {
                        Some((view, key)) => (Some(view), Some(key)),
                        None => (None, None),
                    }
                } else if shows_other || late {
                    // The view read at the start of this slot's turn (read
                    // again, the views' table was asked twice a slot).
                    (held.clone(), None)
                } else {
                    (heap.handle(index).and_then(|handle| host.mirror(index, handle, true)), None)
                }
            });
            // (`nothing`: the slot has nothing to bring up to date.)
            let at_once = |nothing: bool| {
                if (late || bake_key.is_some()) && let Some(handle) = heap.handle(index) {
                    HEAP_TEXTURE_NOTHING[3].fetch_add(u64::from(nothing), Ordering::Relaxed);
                    shown(0, || {
                        let _ = host.mirror(index, handle, true);
                    });
                }
            };
            let _ = crate::pool::take_texture_reuse_miss();
            let placed = timed(6, || view.as_ref().and_then(crate::descriptor::host::placed_texture));
            if crate::residency::upload_refused() {
                served = false;
                break;
            }
            if placed.is_none() && crate::pool::take_texture_reuse_miss() {
                if baking {
                    served = false;
                }
                outcome(slot_outcome::HELD);
                tells.tell(index, write, Told::Held(frame + rate_retry_frames));
                continue;
            }
            let resource = match placed.as_ref().or(view.as_ref()) {
                Some(&View::Shader(resource, _)) => resource as This,
                _ => {
                    at_once(true);
                    outcome(slot_outcome::NOTHING);
                    HEAP_TEXTURE_NOTHING[1].fetch_add(1, Ordering::Relaxed);
                    tells.tell(index, write, Told::Done(None));
                    continue;
                }
            };
            // A view over a texture the host copied into takes its levels
            // from it first (`crate::texture::seed_later`).
            if ahead_only && crate::texture::has_seed_pending(resource) {
                served = false;
                continue;
            }
            crate::texture::seed_pending(list, resource);
            let _ = crate::pool::take_texture_reuse_miss();
            let texture = timed(5, || crate::resource::host_resource(resource));
            if crate::residency::upload_refused() {
                served = false;
                break;
            }
            if texture.is_none() && crate::pool::take_texture_reuse_miss() {
                // Transient strict-reuse miss (`P0-7`): park for retry instead
                // of falling into `!title_fills` -> `Told::Done(None)`!
                if baking {
                    served = false;
                }
                outcome(slot_outcome::HELD);
                tells.tell(index, write, Told::Held(frame + rate_retry_frames));
                continue;
            }
            let title_fills = rest(6, || texture.is_some_and(crate::texture::title_written));
            if !title_fills {
                at_once(true);
                // a render target, a depth or unordered access texture: the host's own
                outcome(slot_outcome::NOTHING);
                HEAP_TEXTURE_NOTHING[2].fetch_add(1, Ordering::Relaxed);
                tells.tell(index, write, Told::Done(None));
                continue;
            }
            // A texture that has a staging buffer now is one draws read
            // through a table: they upload it, and check it at every
            // submission that samples it.
            let tabled = rest(6, || crate::texture::is_staged(resource));
            // The host copy holds these very bytes: nothing to upload.
            let first = match (&placed, &view) {
                (Some(_), Some(View::Placed(_, _, desc))) => crate::resource::first_mip(desc),
                _ => 0,
            };
            let same = if tabled {
                None
            } else {
                timed(2, || crate::texture::unchanged_with_fingerprint(resource, first))
            };
            if let Some(same_fp) = same {
                HEAP_TEXTURES_SAME.fetch_add(1, Ordering::Relaxed);
                outcome(slot_outcome::SAME);
                if let (Some(sync), Some(key), Some(handle)) = (sync.as_deref_mut(), bake_key, heap.handle(index)) {
                    if let Some(copy) = crate::resource::host_copy(resource) {
                        sync.keep.push(copy);
                    }
                    sync.publish.push((index, handle, key));
                } else {
                    if shows_other && let Some(handle) = heap.handle(index) {
                        shown(2, || {
                            let _ = host.mirror(index, handle, true);
                        });
                    }
                    // Its bytes are in, or on the way there in a list before.
                    if late && texture.is_some_and(crate::pool::fresh) && !crate::texture::ahead::there(resource) {
                        if ahead_only {
                            served = false;
                            continue;
                        }
                        if let Some(handle) = heap.handle(index) {
                            shown(1, || host.texture_slot_show_after(list, index, handle));
                        }
                    } else {
                        at_once(false);
                    }
                }
                let again = partly.map(|mapped| (frame + 1, mapped));
                let memory = again.is_none().then_some(same_fp);
                tells.tell(index, write, match memory {
                    Some((at, len, print)) => {
                        let (wait, looks) = first_look(at, again_in, looks_next);
                        Told::Recheck(frame + wait, (at, len), print, looks, frame)
                    }
                    None => Told::Done(again),
                });
                progressed_now += 1;
                continue;
            }
            // The first upload of a texture no list has used (including grown
            // mip upgrades whose old lower-mip view stays shown via
            // `kept_meanwhile`): on a queue of its own, and the slot flips as
            // soon as the CopyQueue upload has run.
            let ahead = if (late || shows_other) && !tabled && texture.is_some_and(crate::pool::fresh) {
                rest(3, || {
                    crate::texture::ahead::take(resource, first, there.filter(|_| partly.is_none()).unwrap_or(u64::MAX))
                })
            } else {
                None
            };
            if let Some(ahead) = &ahead {
                use crate::texture::ahead::Taken;
                let (Taken::New(job) | Taken::Known(job)) = ahead;
                rest(3, || {
                    if let Some(handle) = heap.handle(index) {
                        host.texture_slot_show_ahead(job, index, handle);
                    }
                    if let Taken::New(job) = ahead {
                        crate::texture::ahead::send(job);
                    }
                });
            }
            if ahead.is_none() && crate::residency::upload_refused() {
                served = false;
                break;
            }
            if ahead_only && ahead.is_none() {
                served = false;
                continue;
            }
            let shows_other = shows_other && ahead.is_none();
            let late = late && ahead.is_none();
            let _ = crate::residency::take_staging_deferred();
            if let Some(view) = &view
                && ahead.is_none()
            {
                // (What was found mapped of it a moment ago is not asked
                // again, unless the host copy may need more.)
                crate::texture::PICKING.set(Some(there.filter(|_| partly.is_none()).unwrap_or(u64::MAX)));
                timed(3, || readable(list, sampled.kind, view));
                crate::texture::PICKING.set(None);
            }
            // A failed or deferred staging allocation leaves this slot due.
            // Publishing it or marking it served would lose the only retry for
            // some materials.
            if ahead.is_none()
                && (crate::residency::take_staging_deferred() || crate::residency::upload_refused())
            {
                served = false;
                break;
            }
            if let (Some(sync), Some(key), Some(handle)) = (sync.as_deref_mut(), bake_key, heap.handle(index)) {
                if let Some(copy) = crate::resource::host_copy(resource) {
                    sync.keep.push(copy);
                }
                sync.publish.push((index, handle, key));
            }
            if shows_other && let Some(handle) = heap.handle(index) {
                shown(2, || host.texture_slot_flip(list, index, handle));
            }
            if late && let Some(handle) = heap.handle(index) {
                shown(1, || host.texture_slot_show_after(list, index, handle));
            }
            #[cfg(feature = "diagnostics")]
            if crate::book::on()
                && let Some(texture) = texture.filter(|t| crate::pool::fresh(t))
            {
                use windows::core::Interface;
                let raw = texture.as_raw() as usize;
                let asked = crate::host::submissions();
                list.defer_host(move || {
                    let (started, finished) = crate::host::submissions();
                    crate::book::note(raw, || {
                        format!(
                            "; upload for slot {index} recorded at submissions {asked:?}, sent as submission {started} (finished {finished}) at {:.3} s",
                            crate::host::now_ms() as f64 / 1e3
                        )
                    });
                });
            }
            // A texture view the host refuses removes the device: name it.
            static GONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !GONE.load(Ordering::Relaxed)
                && let Some(why) = rest(6, crate::descriptor::host::device_removed)
            {
                GONE.store(true, Ordering::Relaxed);
                let text: String = format!("{view:?}").chars().take(300).collect();
                tracing::error!(why, slot = index, "the host device went while textures picked by index were made ready; last: {text}");
                crate::host::log_removal_context();
                return (false, false);
            }
            let (bytes, whole) = rest(5, || crate::texture::staged(resource, there.is_none())).unwrap_or((0, true));
            // Not all of it there: looked at again next frame, and from
            // then on as a slot with nothing new (a placed texture: until
            // more of it is mapped; a texture object at an address the
            // title mapped: again in 120 frames, as before).
            let again = match partly {
                Some(mapped) => Some((frame + 1, mapped)),
                None => (!whole).then_some((frame + 120, 0)),
            };
            if again.is_some() {
                HEAP_TEXTURES_PARTLY[1].fetch_add(1, Ordering::Relaxed);
            }
            if tabled {
                // Nothing was staged here, so nothing is counted or spent,
                // and the staging buffer stays: taking it away made the
                // next draw that reads the texture through a table stage,
                // detile and upload all of it once more.
                HEAP_TEXTURES_TABLED.fetch_add(1, Ordering::Relaxed);
                outcome(slot_outcome::TABLED);
                tells.tell(index, write, Told::Done(again));
                continue;
            }
            // Uploaded: the list holds the staging buffer until it has run;
            // a table read, or the next look at a texture not all mapped
            // yet, makes it anew. (Kept for those until now: every partly
            // streamed texture of the heap held a staging buffer of its full
            // size for good.)
            outcome(if ahead.is_some() { slot_outcome::AHEAD } else { slot_outcome::LISTED });
            let staged_fingerprint = rest(2, || {
                let memory = if again.is_none() { crate::texture::staged_memory(resource) } else { None };
                memory.map(|(at, len)| (at, len, crate::texture::fingerprint(at, len)))
            });
            rest(6, || crate::texture::unstage(resource));
            SPENT.fetch_add(bytes, Ordering::Relaxed);
            pass_bytes += bytes;
            since_asked += bytes;
            if first_upload || (room && since_asked >= 32 << 20) {
                since_asked = 0;
                // The next first-upload check and its window use this same budget sample.
                (memory, room) = rest(6, || {
                    let current = crate::host::host().and_then(|h| h.video_memory());
                    (current, crate::resource::room(current))
                });
            }
            HEAP_TEXTURE_BYTES.fetch_add(bytes, Ordering::Relaxed);
            HEAP_TEXTURES.fetch_add(1, Ordering::Relaxed);
            uploaded_now += 1;
            progressed_now += 1;
            tells.tell(index, write, match staged_fingerprint {
                // Whole and uploaded: looked at again (see above).
                Some((at, len, print)) => {
                    let (wait, looks) = first_look(at, again_in, looks_next);
                    Told::Recheck(frame + wait, (at, len), print, looks, frame)
                }
                None => Told::Done(again),
            });
        }
        // Told before anything after the loop looks at the queue.
        tells.flush();
        if sync.is_none() && baking && served {
            BAKE_SERVED.store(host.texture_news().0 + 1, Ordering::Relaxed);
        }
        let took = began.elapsed().as_nanos() as u64;
        HEAP_TEXTURE_NANOS[4].fetch_add(took, Ordering::Relaxed);
        HEAP_TEXTURE_PASSES[3 + kind].fetch_add(took, Ordering::Relaxed);
        if frame_pass && !async_bg && texspk_pass_ms().is_some() {
            PASS_FRAME_NANOS.fetch_add(took, Ordering::Relaxed);
        }
        // Chain continuous background chunks during genuine loading/scene loads
        // or sustained high-speed driving fresh-texture bursts (`fresh_due >= 32`)
        // while forward progress is made; calm frames wake once per frame.
        let burst_more = should_chain_burst(
            catchup_active,
            async_bg_burst,
            census[1],
            uploaded_now,
            progressed_now,
            hit_bytes,
            bg_unbounded_frame,
            room,
            critical,
        );
        (served, burst_more)
    }
