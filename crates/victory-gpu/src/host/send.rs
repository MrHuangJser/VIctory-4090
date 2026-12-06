//! What goes up to copies in the card's memory goes up as it was when its
//! submission was prepared (`VICTORY_SEND_OWN`, on by default; `0`: as
//! before).
//!
//! The sends were copies out of the copies' CPU sides, which the card makes
//! when it comes to the submission. By then later submissions are prepared
//! (two frames of them with `VICTORY_RELAY`), and their refreshes have
//! written the same CPU sides: the earlier submission's shaders then read a
//! later one's bytes. For what the title's CPU writes that is as on the
//! console (it does not write what the card still reads). But the title's
//! own buffer copies are commands in its lists, and those are done by us
//! when a submission is prepared: "a value to a buffer, a draw that reads
//! it" in one submission and the same with another value in the next is
//! ordinary, and both draws read the second value.
//!
//! So each submission's bytes are taken out of the CPU sides into memory of
//! the submission's own when they are taken from the dirty lists, and the
//! card copies them from there. Runs of a few words, which a refresh that
//! sends only what changed makes many of, go as pairs of offset and value,
//! stored by one dispatch per copy; the others as a copy each.

use super::*;
use crate::shadow::Shadow;

/// Runs up to this many bytes go as pairs.
const SHORT: usize = 256;

/// Whether a run of `len` bytes at offset `at` of a copy goes as pairs.
fn short(at: usize, len: usize) -> bool {
    len <= SHORT && at.is_multiple_of(4) && len.is_multiple_of(4)
}

/// Whether a run of `len` bytes at offset `at` of a copy in the card's memory
/// is no copy command of its own, but pairs of one dispatch.
pub(crate) fn goes_as_words(at: usize, len: usize) -> bool {
    short(at, len)
}

const SCATTER: &str = r#"
#define RS "RootConstants(num32BitConstants=2, b0), SRV(t0), UAV(u0)"
cbuffer Part : register(b0) { uint at; uint count; };
ByteAddressBuffer pairs : register(t0);
RWByteAddressBuffer card : register(u0);
[RootSignature(RS)]
[numthreads(256, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= count) return;
    uint2 p = pairs.Load2(at + id.x * 8u);
    card.Store(p.x, p.y);
}
"#;

struct Pass {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

fn pass(host: &Host) -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| make_pass(&host.device)).as_ref()
}

fn make_pass(device: &ID3D12Device) -> Option<Pass> {
    let code = compile(
        SCATTER,
        windows::core::s!("main"),
        windows::core::s!("cs_5_1"),
    )
    .ok()?;
    // SAFETY: the code lives through the calls; the root signature is
    // inside it.
    unsafe {
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &code).ok()?;
        let pso: ID3D12PipelineState = device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: code.as_ptr().cast(),
                    BytecodeLength: code.len(),
                },
                ..Default::default()
            })
            .ok()?;
        name(&pso, || "victory: changed words sent to the card".into());
        Some(Pass { root, pso })
    }
}

/// Memory a submission's sends come from, mapped (either SysRAM `UPLOAD` /
/// write-back `L0` when `is_wb` is true, or device-local ReBAR `GPU_UPLOAD`
/// when `on_card` is true).
pub(super) struct Memory {
    buffer: ID3D12Resource,
    data: usize,
    size: u64,
    on_card: bool,
    is_wb: bool,
}

// SAFETY: a D3D12 object (free-threaded) and its mapping, with one owner.
unsafe impl Send for Memory {}

impl Drop for Memory {
    fn drop(&mut self) {
        if self.on_card {
            BAR_SEND_BYTES.fetch_sub(self.size, Ordering::Relaxed);
        }
    }
}

/// What submissions that have run gave back (SysRAM `UPLOAD` heap).
static SPARE: Mutex<Vec<Memory>> = Mutex::new(Vec::new());
/// What submissions that have run gave back (`GPU_UPLOAD` ReBAR VRAM heap).
static SPARE_BAR: Mutex<Vec<Memory>> = Mutex::new(Vec::new());
/// Live VRAM bytes across all active and pooled `GPU_UPLOAD` BAR send buffers.
static BAR_SEND_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const BAR_POOL_MOST: u64 = 384 << 20;

/// At most this much SysRAM upload memory is kept; a fraction of it on a small
/// host: these sit in L0, and with under 24 GiB of RAM the L0 caches of ours
/// add up past the 8 GiB Windows gives the card (issue #1520).
fn kept() -> u64 {
    if crate::residency::small_host_ram() {
        128 << 20
    } else {
        192 << 20
    }
}

/// Under host memory pressure the spares go down to a hot floor, all gone
/// when commit is critical (as the copy sources' spares are, `spare_trim_to`
/// in `host.rs`). The sweep calls this with the others.
pub(super) fn trim() {
    let floor = if crate::residency::critical_commit() { 0 } else { 16 << 20 };
    let mut evicted = Vec::new();
    {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        while spare.iter().map(|m| m.size).sum::<u64>() > floor && !spare.is_empty() {
            evicted.push(spare.remove(0));
        }
    }
    if crate::residency::critical_commit() {
        let mut bar = SPARE_BAR.lock().unwrap_or_else(|e| e.into_inner());
        evicted.append(&mut *bar);
    }
    drop(evicted);
    super::cross::trim();
}

/// Whether the memory lies in the card's memory, written by the CPU through
/// the bus (`VICTORY_SEND_BAR=1`): the copies on the card's drawing queue, which
/// nothing overlaps, then cross no bus. In a captured frame they took 5.4 ms of
/// the card's 30 (342 copies), and take 0.4 this way; but filling it takes the
/// submitting thread 8-9 ms a frame instead of 3 (73-93 MB, run card-3 against
/// card-1), so it is a loss while the card waits for that thread: off by
/// default.
fn on_card() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    // Unset: on when the shared budget is small.
    *ON.get_or_init(|| match std::env::var_os("VICTORY_SEND_BAR") {
        Some(v) => v == "1",
        None => crate::residency::shared_is_small(),
    })
}

/// Whether SysRAM send buffers request CPU-cached `WRITE_BACK` `L0` custom
/// heap memory (`VICTORY_SEND_WB`, default on via `toggled!`) so `send::take`
/// writes at full L1/L2/L3 cache speed instead of stalling on write-combining
/// buffers; falls back cleanly to standard `UPLOAD` + AVX2 non-temporal stores.
fn write_back() -> bool {
    crate::toggled!("VICTORY_SEND_WB")
}

fn bar_room_available(host: &Host, alloc: u64) -> bool {
    // BAR `GPU_UPLOAD` lives in discrete VRAM (not host RAM), so using it when
    // VRAM has headroom actually relieves host RAM pressure. Only gate on our
    // VRAM pool cap and live DXGI VRAM budget (< 82%).
    if BAR_SEND_BYTES.load(Ordering::Relaxed).saturating_add(alloc) > BAR_POOL_MOST {
        return false;
    }
    host.video_memory()
        .is_none_or(|[budget, used, ..]| budget == 0 || u128::from(used + alloc) * 100 < u128::from(budget) * 82)
}

fn memory(host: &Host, size: u64) -> Option<Memory> {
    const SEND_ALLOC_CAP: u64 = 512 << 20;
    if size > SEND_ALLOC_CAP {
        return None;
    }
    if on_card() {
        // Power-of-two BAR buckets starting at 1 MiB let 20+ in-flight
        // submissions reuse pooled VRAM with zero churn.
        let alloc = size.max(1 << 20).next_power_of_two();
        let max_reuse = alloc.saturating_mul(4);
        {
            let mut spare = SPARE_BAR.lock().unwrap_or_else(|e| e.into_inner());
            let fit = spare
                .iter()
                .enumerate()
                .filter(|(_, m)| m.size >= size && m.size <= max_reuse)
                .min_by_key(|(_, m)| m.size)
                .map(|(i, _)| i)
                .or_else(|| {
                    (BAR_SEND_BYTES.load(Ordering::Relaxed).saturating_add(alloc) > BAR_POOL_MOST)
                        .then(|| {
                            spare
                                .iter()
                                .enumerate()
                                .filter(|(_, m)| m.size >= size)
                                .min_by_key(|(_, m)| m.size)
                                .map(|(i, _)| i)
                        })
                        .flatten()
                });
            if let Some(i) = fit {
                return Some(spare.swap_remove(i));
            }
        }
        if bar_room_available(host, alloc)
            && let Some((buffer, data)) = host.mapped_card_buffer_local(alloc, false)
        {
            BAR_SEND_BYTES.fetch_add(alloc, Ordering::Relaxed);
            name(&buffer, || format!("bytes a submission sends up (BAR {alloc:#x})"));
            return Some(Memory {
                buffer,
                data: data as usize,
                size: alloc,
                on_card: true,
                is_wb: false,
            });
        }
    }
    {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        let fit = spare.iter().enumerate().filter(|(_, m)| m.size >= size).min_by_key(|(_, m)| m.size).map(|(i, _)| i);
        if let Some(i) = fit {
            return Some(spare.swap_remove(i));
        }
    }
    // By doubles up to 64 MiB so steady-state submissions reuse spares; above
    // 64 MiB round to 8 MiB multiples to avoid doubling temporary commit.
    let size = if size <= (64 << 20) {
        size.max(8 << 20).next_power_of_two()
    } else {
        size.next_multiple_of(8 << 20)
    };
    let (buffer, data, is_wb) = host.upload_buffer_maybe_wb(size, write_back())?;
    name(&buffer, || "bytes a submission sends up".into());
    Some(Memory {
        buffer,
        data: data as usize,
        size,
        on_card: false,
        is_wb,
    })
}

/// The submission has run.
pub(super) fn give_back(memory: Memory) {
    let mut evicted = Vec::new();
    if memory.on_card {
        let mut spare = SPARE_BAR.lock().unwrap_or_else(|e| e.into_inner());
        spare.push(memory);
        let mut total: u64 = spare.iter().map(|m| m.size).sum();
        while total > BAR_POOL_MOST && !spare.is_empty() {
            let old = spare.remove(0);
            total = total.saturating_sub(old.size);
            evicted.push(old);
        }
    } else {
        let limit = kept();
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        spare.push(memory);
        spare.sort_by_key(|m| std::cmp::Reverse(m.size));
        while spare.iter().map(|m| m.size).sum::<u64>() > limit {
            evicted.push(spare.remove(0));
        }
    }
    drop(evicted);
    super::cross::trim();
}

/// Since the last frame-rate line: bytes copied, runs copied, words stored,
/// microseconds of taking them out of the CPU sides.
pub(super) static STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// One copy's sends: ranges copied (offset in the copy, in the memory,
/// bytes), and its pairs (where in the memory, how many).
struct Copy {
    runs: Vec<(usize, u64, usize)>,
    pairs: (u64, u32),
}

/// Where a submission's bytes are taken to.
pub(super) struct Own {
    memory: Memory,
    copies: Vec<Copy>,
    #[cfg(feature = "diagnostics")]
    used: u64,
}

/// Runs whose pairs are one piece of work (1024 balances parallel fan-out
/// across `victory-wide` workers without over-fragmenting PCIe BAR writes).
const RUNS_AT_A_TIME: usize = 1024;

/// Target byte size per parallel copy task into upload memory.
const COPY_TASK_BYTES: usize = 128 << 10;
/// Minimum total long-run copy bytes to parallelize when there is no scatter work.
const PARALLEL_COPY_MIN_BYTES: u64 = 256 << 10;
/// Minimum number of long runs to parallelize even when each is small.
const PARALLEL_COPY_MIN_RUNS: usize = 32;
/// Minimum bytes for the many-small-runs path to create at least two tasks.
const PARALLEL_COPY_SMALL_BYTES: u64 = COPY_TASK_BYTES as u64 + 1;

fn parallel_copy_work(moves: usize, total_run_bytes: u64, scatter: bool) -> bool {
    moves > 0
        && (scatter
            || total_run_bytes >= PARALLEL_COPY_MIN_BYTES
            || (moves >= PARALLEL_COPY_MIN_RUNS && total_run_bytes >= PARALLEL_COPY_SMALL_BYTES))
}

/// Slices large copy runs into [`COPY_TASK_BYTES`] pieces and packs smaller runs
/// into contiguous task ranges `(piece_start, piece_end)` of ~[`COPY_TASK_BYTES`]
/// so parallel workers fill upload memory concurrently without fine-grained
/// claiming overhead.
fn pack_copy_tasks(moves: &[(usize, usize, usize)]) -> (Vec<(usize, usize, usize)>, Vec<(usize, usize)>) {
    let mut pieces = Vec::with_capacity(moves.len());
    let mut tasks = Vec::new();
    let mut task_start = 0usize;
    let mut task_bytes = 0usize;
    for &(mut from, mut to, mut len) in moves {
        while len > COPY_TASK_BYTES {
            if task_bytes > 0 {
                tasks.push((task_start, pieces.len()));
                task_start = pieces.len();
                task_bytes = 0;
            }
            pieces.push((from, to, COPY_TASK_BYTES));
            tasks.push((task_start, pieces.len()));
            task_start = pieces.len();
            from += COPY_TASK_BYTES;
            to += COPY_TASK_BYTES;
            len -= COPY_TASK_BYTES;
        }
        if len > 0 {
            if task_bytes > 0 && task_bytes + len > COPY_TASK_BYTES {
                tasks.push((task_start, pieces.len()));
                task_start = pieces.len();
                task_bytes = 0;
            }
            pieces.push((from, to, len));
            task_bytes += len;
        }
    }
    if task_start < pieces.len() {
        tasks.push((task_start, pieces.len()));
    }
    (pieces, tasks)
}

/// Takes what `dirty` sends up out of the CPU sides.
pub(super) fn take(host: &Host, dirty: &[(std::sync::Arc<Shadow>, crate::shadow::DirtyRanges)]) -> Option<Own> {
    let began = std::time::Instant::now();
    pass(host)?;
    // Runs of whole words of the copy: only those are pairs. (A byte beside
    // them in a word may be the card's.)
    let short = |&(a, b): &(usize, usize)| short(a, b - a);
    let mut at = 0u64;
    let mut copies = Vec::with_capacity(dirty.len());
    let mut chunk_plans: Vec<(usize, usize, usize, u64)> = Vec::new();
    let mut total_run_bytes = 0u64;
    let mut total_moves = 0usize;
    let mut total_pair_words = 0u64;
    for (dirty_idx, (_, ranges)) in dirty.iter().enumerate() {
        let mut runs = Vec::new();
        let mut words = 0usize;
        let mut chunk_start = 0usize;
        let mut chunk_words = 0usize;
        let mut chunk_rel_words = 0usize;
        for (idx, &(a, b)) in ranges.iter().enumerate() {
            let len = b - a;
            if short(&(a, b)) {
                let w = len / 4;
                words += w;
                chunk_words += w;
            } else {
                runs.push((a, at, len));
                at += (len as u64).next_multiple_of(16);
                total_run_bytes += len as u64;
            }
            if idx + 1 - chunk_start == RUNS_AT_A_TIME || idx + 1 == ranges.len() {
                if chunk_words > 0 {
                    chunk_plans.push((dirty_idx, chunk_start, idx + 1, (chunk_rel_words * 8) as u64));
                    chunk_rel_words += chunk_words;
                    chunk_words = 0;
                }
                chunk_start = idx + 1;
            }
        }
        total_moves += runs.len();
        total_pair_words += words as u64;
        copies.push(Copy { runs, pairs: (at, words as u32) });
        at += (words as u64 * 8).next_multiple_of(16);
    }
    if at == 0 {
        return None;
    }
    let memory = memory(host, at)?;
    let mut pins: Vec<crate::shadow::CpuMapping<'_>> = Vec::new();
    let mut moves: Vec<(usize, usize, usize)> = Vec::with_capacity(total_moves);
    for ((shadow, _), copy) in dirty.iter().zip(&copies) {
        if !copy.runs.is_empty() {
            let mut current: Option<crate::shadow::CpuMapping<'_>> = None;
            for &(a, to, n) in &copy.runs {
                if !current.as_ref().is_some_and(|m| m.covers(a, n))
                    && let Some(prev) = current.replace(shadow.card_data_range(a, n))
                    && prev.holds_lease()
                {
                    pins.push(prev);
                }
                let src = current.as_ref().unwrap().ptr_at(a) as usize;
                moves.push((src, memory.data + to as usize, n));
            }
            if let Some(last) = current
                && last.holds_lease()
            {
                pins.push(last);
            }
        }
    }
    let work: Vec<_> = chunk_plans
        .into_iter()
        .map(|(dirty_idx, start, end, rel_bytes)| {
            let (shadow, ranges) = &dirty[dirty_idx];
            let to = memory.data + copies[dirty_idx].pairs.0 as usize + rel_bytes as usize;
            (shadow, &ranges[start..end], to)
        })
        .collect();
    let use_stream_wc = memory.on_card || !memory.is_wb;
    let run_scatter = |i: usize| {
        #[repr(align(64))]
        struct PairStage([[u32; 2]; 512]);
        let mut stage = PairStage([[0u32; 2]; 512]);
        let mut staged = 0usize;
        let (shadow, ranges, to) = work[i];
        let mut mapping: Option<crate::shadow::CpuMapping<'_>> = None;
        let mut to = to as *mut [u32; 2];
        for &(a, b) in ranges.iter().filter(|r| short(r)) {
            if !mapping.as_ref().is_some_and(|m| m.covers(a, b - a)) {
                mapping = Some(shadow.card_data_range(a, b - a));
            }
            let base = mapping.as_ref().unwrap();
            for offset in (a..b).step_by(4) {
                // SAFETY: inside the copy's CPU-side mapping; staging into a
                // 64-byte-aligned 4 KiB L1 stack buffer bursts full cache lines
                // into Write-Combined `UPLOAD`/`GPU_UPLOAD` memory.
                let word = unsafe { base.ptr_at(offset).cast::<u32>().read_unaligned() };
                stage.0[staged] = [offset as u32, word];
                staged += 1;
                if staged == stage.0.len() {
                    // SAFETY: `to` has exact reserved room for all pairs in `ranges`.
                    unsafe {
                        copy_to_send(stage.0.as_ptr().cast::<u8>(), to.cast::<u8>(), staged * 8, use_stream_wc);
                        to = to.add(staged);
                    }
                    staged = 0;
                }
            }
        }
        if staged > 0 {
            // SAFETY: `to` has exact reserved room for the remaining `staged` pairs.
            unsafe {
                copy_to_send(stage.0.as_ptr().cast::<u8>(), to.cast::<u8>(), staged * 8, use_stream_wc);
            }
        }
        if use_stream_wc {
            flush_wc_stores();
        }
    };
    STATS[0].fetch_add(total_run_bytes, Ordering::Relaxed);
    STATS[1].fetch_add(moves.len() as u64, Ordering::Relaxed);
    let parallelize_copies = parallel_copy_work(moves.len(), total_run_bytes, !work.is_empty());
    if parallelize_copies {
        let (copy_pieces, copy_tasks) = pack_copy_tasks(&moves);
        let n_scatter = work.len();
        let total_tasks = n_scatter + copy_tasks.len();
        let one = |i: usize| {
            if i < n_scatter {
                run_scatter(i);
            } else {
                let (lo, hi) = copy_tasks[i - n_scatter];
                for &(from, to, len) in &copy_pieces[lo..hi] {
                    // SAFETY: disjoint non-overlapping destination slices in
                    // `memory.data` and read-only CPU-side source mappings.
                    unsafe { copy_to_send(from as *const u8, to as *mut u8, len, use_stream_wc) };
                }
                if use_stream_wc {
                    flush_wc_stores();
                }
            }
        };
        if total_tasks > 1 {
            crate::shadow::wide_each_scoped(total_tasks, 1, &|lo, hi| {
                for i in lo..hi {
                    one(i);
                }
            });
        } else if total_tasks == 1 {
            one(0);
        }
    } else {
        if !work.is_empty() {
            if work.len() > 1 {
                crate::shadow::wide_each_scoped(work.len(), 1, &|lo, hi| {
                    for i in lo..hi {
                        run_scatter(i);
                    }
                });
            } else {
                run_scatter(0);
            }
        }
        for &(from, to, len) in &moves {
            // SAFETY: inside the CPU-side mapping and `memory.data`.
            unsafe { copy_to_send(from as *const u8, to as *mut u8, len, use_stream_wc) };
        }
        if use_stream_wc {
            flush_wc_stores();
        }
    }
    drop(pins);
    STATS[2].fetch_add(total_pair_words, Ordering::Relaxed);
    STATS[3].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
    Some(Own {
        memory,
        copies,
        #[cfg(feature = "diagnostics")]
        used: at,
    })
}

impl Own {
    /// Used byte count for diagnostics.
    #[cfg(feature = "diagnostics")]
    pub(super) fn used_bytes(&self) -> u64 {
        self.used
    }

    /// Records the sends into `list`; the copies that `looked` says are in
    /// `COPY_DEST`, the others in the common state. Those with a "before" are
    /// left readable by compute shaders.
    ///
    /// # Safety
    /// An open list of ours, whose compute state is set anew behind this.
    pub(super) unsafe fn record(
        &self,
        host: &Host,
        list: &ID3D12GraphicsCommandList,
        dirty: &[(std::sync::Arc<Shadow>, crate::shadow::DirtyRanges)],
        looked: impl Fn(&Shadow) -> bool,
    ) {
        let source = &self.memory.buffer;
        let enhanced_list7 = host
            .enhanced_barriers()
            .then(|| list.cast::<ID3D12GraphicsCommandList7>().ok())
            .flatten();
        if let Some(list7) = &enhanced_list7 {
            let (mut first_eb, mut last_eb): (Vec<D3D12_BUFFER_BARRIER>, Vec<D3D12_BUFFER_BARRIER>) =
                (Vec::new(), Vec::new());
            let mut has_runs = false;
            let mut has_pairs = false;
            for ((shadow, _), copy) in dirty.iter().zip(&self.copies) {
                if !copy.runs.is_empty() {
                    has_runs = true;
                }
                for &(a, from, n) in &copy.runs {
                    // SAFETY: the caller's; live buffers, ranges inside them.
                    unsafe { list.CopyBufferRegion(&shadow.buffer, a as u64, source, from, n as u64) };
                }
                let wrote_copy = looked(shadow) || !copy.runs.is_empty();
                let mut wrote_scatter = false;
                if copy.pairs.1 > 0 {
                    has_pairs = true;
                    wrote_scatter = true;
                    if wrote_copy {
                        first_eb.push(D3D12_BUFFER_BARRIER {
                            SyncBefore: D3D12_BARRIER_SYNC_COPY,
                            SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                            AccessBefore: D3D12_BARRIER_ACCESS_COPY_DEST,
                            AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                            pResource: std::mem::ManuallyDrop::new(Some(shadow.buffer.clone())),
                            Offset: 0,
                            Size: u64::MAX,
                        });
                    }
                }
                if shadow.card_has_before() && (!copy.runs.is_empty() || wrote_scatter) {
                    let (sync_b, access_b) = if wrote_scatter {
                        (D3D12_BARRIER_SYNC_COMPUTE_SHADING, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS)
                    } else {
                        (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COPY_DEST)
                    };
                    last_eb.push(D3D12_BUFFER_BARRIER {
                        SyncBefore: sync_b,
                        SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                        AccessBefore: access_b,
                        AccessAfter: D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
                        pResource: std::mem::ManuallyDrop::new(Some(shadow.buffer.clone())),
                        Offset: 0,
                        Size: u64::MAX,
                    });
                }
            }
            if (self.memory.on_card || self.memory.is_wb) && has_runs && has_pairs {
                first_eb.push(D3D12_BUFFER_BARRIER {
                    SyncBefore: D3D12_BARRIER_SYNC_COPY,
                    SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                    AccessBefore: D3D12_BARRIER_ACCESS_COPY_SOURCE,
                    AccessAfter: D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
                    pResource: std::mem::ManuallyDrop::new(Some(source.clone())),
                    Offset: 0,
                    Size: u64::MAX,
                });
            }
            let emit_eb = |bars: &mut Vec<D3D12_BUFFER_BARRIER>| {
                if bars.is_empty() {
                    return;
                }
                let group = D3D12_BARRIER_GROUP {
                    Type: D3D12_BARRIER_TYPE_BUFFER,
                    NumBarriers: bars.len() as u32,
                    Anonymous: D3D12_BARRIER_GROUP_0 { pBufferBarriers: bars.as_ptr() },
                };
                // SAFETY: an open `ID3D12GraphicsCommandList7` with valid live buffer refs.
                unsafe { list7.Barrier(&[group]) };
                crate::barstat::enhanced(0, bars.len(), 0);
                for b in bars.drain(..) {
                    let _ = std::mem::ManuallyDrop::into_inner(b.pResource);
                }
            };
            emit_eb(&mut first_eb);
            // SAFETY: the caller's; live objects.
            unsafe {
                if let Some(pass) = pass(host)
                    && has_pairs
                {
                    list.SetComputeRootSignature(&pass.root);
                    list.SetPipelineState(&pass.pso);
                    list.SetComputeRootShaderResourceView(1, source.GetGPUVirtualAddress());
                    for ((shadow, _), copy) in dirty.iter().zip(&self.copies).filter(|(_, c)| c.pairs.1 > 0) {
                        list.SetComputeRootUnorderedAccessView(2, shadow.buffer_gpu());
                        const MOST: u32 = 256 * D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
                        let (at, words) = copy.pairs;
                        let mut done = 0;
                        while done < words {
                            let n = (words - done).min(MOST);
                            let constants = [at as u32 + done * 8, n];
                            list.SetComputeRoot32BitConstants(0, 2, constants.as_ptr().cast(), 0);
                            list.Dispatch(n.div_ceil(256), 1, 1);
                            done += n;
                        }
                    }
                }
            }
            emit_eb(&mut last_eb);
            return;
        }
        let read = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
        let write = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        let dest = D3D12_RESOURCE_STATE_COPY_DEST;
        let (mut first, mut last) = (Vec::new(), Vec::new());
        let mut has_runs = false;
        let mut has_pairs = false;
        for ((shadow, _), copy) in dirty.iter().zip(&self.copies) {
            if !copy.runs.is_empty() {
                has_runs = true;
            }
            for &(a, from, n) in &copy.runs {
                // SAFETY: the caller's; live buffers, ranges inside them.
                unsafe { list.CopyBufferRegion(&shadow.buffer, a as u64, source, from, n as u64) };
            }
            let mut state = (looked(shadow) || !copy.runs.is_empty()).then_some(dest);
            if copy.pairs.1 > 0 {
                has_pairs = true;
                if let Some(was) = state {
                    first.push(transition(&shadow.buffer, was, write));
                }
                state = Some(write);
            }
            let hashed = shadow.card_has_before();
            if let Some(was) = state
                && hashed
                && (!copy.runs.is_empty() || copy.pairs.1 > 0)
            {
                last.push(transition(&shadow.buffer, was, read));
            }
        }
        // `GPU_UPLOAD` BAR and `WRITE_BACK` `L0` custom-heap buffers start in
        // `COMMON` (not `GENERIC_READ` like `UPLOAD` buffers): after implicit
        // promotion to `COPY_SOURCE` by `CopyBufferRegion`, transition
        // explicitly to `NON_PIXEL_SHADER_RESOURCE` before `SCATTER` reads
        // pairs from the same buffer.
        if (self.memory.on_card || self.memory.is_wb) && has_runs && has_pairs {
            first.push(transition(source, D3D12_RESOURCE_STATE_COPY_SOURCE, read));
        }
        // SAFETY: the caller's; live objects.
        unsafe {
            if !first.is_empty() {
                crate::barstat::rb(list, &first);
            }
            if let Some(pass) = pass(host)
                && self.copies.iter().any(|c| c.pairs.1 > 0)
            {
                list.SetComputeRootSignature(&pass.root);
                list.SetPipelineState(&pass.pso);
                list.SetComputeRootShaderResourceView(1, source.GetGPUVirtualAddress());
                for ((shadow, _), copy) in dirty.iter().zip(&self.copies).filter(|(_, c)| c.pairs.1 > 0) {
                    list.SetComputeRootUnorderedAccessView(2, shadow.buffer_gpu());
                    const MOST: u32 = 256 * D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
                    let (at, words) = copy.pairs;
                    let mut done = 0;
                    while done < words {
                        let n = (words - done).min(MOST);
                        let constants = [at as u32 + done * 8, n];
                        list.SetComputeRoot32BitConstants(0, 2, constants.as_ptr().cast(), 0);
                        list.Dispatch(n.div_ceil(256), 1, 1);
                        done += n;
                    }
                }
            }
            if !last.is_empty() {
                crate::barstat::rb(list, &last);
            }
        }
    }

    /// The memory, to be kept until the submission has run.
    pub(super) fn memory(self) -> Memory {
        self.memory
    }
}

/// Streams bytes from CPU memory into Write-Combined PCIe BAR (`GPU_UPLOAD`)
/// memory using 32-byte-aligned AVX2 non-temporal stores (`_mm256_stream_si256`)
/// in 128-byte bursts so Zen 4 fills WC combining buffers cleanly without
/// polluting L1/L2/3D V-Cache. Caller invokes [`flush_wc_stores`] after a
/// thread finishes its batch of WC copies.
///
/// # Safety
/// Same requirements as `std::ptr::copy_nonoverlapping(src, dst, len)`.
#[inline]
unsafe fn copy_to_send(src: *const u8, dst: *mut u8, len: usize, stream_wc: bool) {
    #[cfg(target_arch = "x86_64")]
    if stream_wc && len >= 256 && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 detected dynamically above; caller upholds pointer validity
        // and non-overlap for `len` bytes.
        unsafe { copy_wc_avx2(src, dst, len) };
        return;
    }
    let _ = stream_wc;
    // SAFETY: caller guarantees valid non-overlapping `src` and `dst` of `len` bytes.
    unsafe { std::ptr::copy_nonoverlapping(src, dst, len) };
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn copy_wc_avx2(mut src: *const u8, mut dst: *mut u8, mut len: usize) {
    use std::arch::x86_64::{__m256i, _mm256_loadu_si256, _mm256_stream_si256};
    let misalign = (dst as usize) & 31;
    if misalign != 0 {
        let head = (32 - misalign).min(len);
        // SAFETY: `head <= len`, valid non-overlapping prefix.
        unsafe { std::ptr::copy_nonoverlapping(src, dst, head) };
        // SAFETY: advancing by `head <= len`.
        src = unsafe { src.add(head) };
        // SAFETY: advancing by `head <= len`; `dst` is now 32-byte aligned.
        dst = unsafe { dst.add(head) };
        len -= head;
    }
    while len >= 128 {
        // SAFETY: `dst` is 32-byte aligned and `len >= 128`; `src` is valid for 128 bytes.
        unsafe {
            let v0 = _mm256_loadu_si256(src.cast::<__m256i>());
            let v1 = _mm256_loadu_si256(src.add(32).cast::<__m256i>());
            let v2 = _mm256_loadu_si256(src.add(64).cast::<__m256i>());
            let v3 = _mm256_loadu_si256(src.add(96).cast::<__m256i>());
            _mm256_stream_si256(dst.cast::<__m256i>(), v0);
            _mm256_stream_si256(dst.add(32).cast::<__m256i>(), v1);
            _mm256_stream_si256(dst.add(64).cast::<__m256i>(), v2);
            _mm256_stream_si256(dst.add(96).cast::<__m256i>(), v3);
            src = src.add(128);
            dst = dst.add(128);
        }
        len -= 128;
    }
    while len >= 32 {
        // SAFETY: `dst` is 32-byte aligned and `len >= 32`.
        unsafe {
            let v = _mm256_loadu_si256(src.cast::<__m256i>());
            _mm256_stream_si256(dst.cast::<__m256i>(), v);
            src = src.add(32);
            dst = dst.add(32);
        }
        len -= 32;
    }
    if len > 0 {
        // SAFETY: remaining tail `len < 32` inside original slice.
        unsafe { std::ptr::copy_nonoverlapping(src, dst, len) };
    }
}

#[inline]
fn flush_wc_stores() {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: SSE2 `_mm_sfence` is guaranteed on all x86-64 targets.
    unsafe {
        std::arch::x86_64::_mm_sfence();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        COPY_TASK_BYTES, PARALLEL_COPY_MIN_BYTES, PARALLEL_COPY_MIN_RUNS, PARALLEL_COPY_SMALL_BYTES,
        pack_copy_tasks, parallel_copy_work,
    };

    #[test]
    fn parallel_copy_threshold_requires_multiple_tasks() {
        assert!(!parallel_copy_work(
            PARALLEL_COPY_MIN_RUNS,
            COPY_TASK_BYTES as u64,
            false
        ));
        assert!(parallel_copy_work(
            PARALLEL_COPY_MIN_RUNS,
            PARALLEL_COPY_SMALL_BYTES,
            false
        ));
        assert!(!parallel_copy_work(
            PARALLEL_COPY_MIN_RUNS - 1,
            PARALLEL_COPY_SMALL_BYTES,
            false
        ));
        assert!(parallel_copy_work(1, PARALLEL_COPY_MIN_BYTES, false));
        assert!(parallel_copy_work(1, 0, true));
    }

    #[test]
    fn pack_copy_tasks_splits_large_and_groups_small() {
        let moves = vec![
            (0x1000, 0x2000, 4096),
            (0x3000, 0x4000, 8192),
            (0x10_0000, 0x20_0000, COPY_TASK_BYTES * 2 + 5000),
            (0x90_0000, 0xa0_0000, 1024),
        ];
        let (pieces, tasks) = pack_copy_tasks(&moves);
        assert!(tasks.len() >= 3);
        let mut covered = 0usize;
        let mut reconstructed = Vec::new();
        for &(lo, hi) in &tasks {
            assert!(lo < hi);
            assert_eq!(lo, covered);
            covered = hi;
            for &p in &pieces[lo..hi] {
                reconstructed.push(p);
            }
        }
        assert_eq!(covered, pieces.len());
        let expected_bytes: usize = moves.iter().map(|m| m.2).sum();
        let actual_bytes: usize = reconstructed.iter().map(|m| m.2).sum();
        assert_eq!(actual_bytes, expected_bytes);
        // Verify contiguous reconstruction of the large split move
        assert_eq!(reconstructed[2], (0x10_0000, 0x20_0000, COPY_TASK_BYTES));
        assert_eq!(reconstructed[3], (0x10_0000 + COPY_TASK_BYTES, 0x20_0000 + COPY_TASK_BYTES, COPY_TASK_BYTES));
        assert_eq!(reconstructed[4], (0x10_0000 + COPY_TASK_BYTES * 2, 0x20_0000 + COPY_TASK_BYTES * 2, 5000));
    }

    #[test]
    fn pack_copy_tasks_handles_empty_exact_and_zero_length() {
        let (pieces, tasks) = pack_copy_tasks(&[]);
        assert!(pieces.is_empty());
        assert!(tasks.is_empty());

        let (pieces, tasks) = pack_copy_tasks(&[(0x1000, 0x2000, 0), (0x3000, 0x4000, 0)]);
        assert!(pieces.is_empty());
        assert!(tasks.is_empty());

        let (pieces, tasks) = pack_copy_tasks(&[
            (0x1000, 0x2000, 0),
            (0x10_0000, 0x20_0000, COPY_TASK_BYTES),
            (0x30_0000, 0x40_0000, 0),
        ]);
        assert_eq!(pieces, vec![(0x10_0000, 0x20_0000, COPY_TASK_BYTES)]);
        assert_eq!(tasks, vec![(0, 1)]);
    }

    #[test]
    fn streaming_wc_copy_matches_bytewise_across_alignments() {
        let src: Vec<u8> = (0..4096usize).map(|i| ((i * 37 + 13) & 0xff) as u8).collect();
        for dst_off in [0usize, 1, 7, 15, 16, 31, 32] {
            for src_off in [0usize, 3, 17] {
                for len in [0usize, 1, 31, 128, 255, 256, 257, 513, 1024, 1537] {
                    let mut dst = vec![0xAAu8; dst_off + len + 64];
                    // SAFETY: slices are disjoint and within allocated bounds.
                    unsafe {
                        copy_to_send(
                            src.as_ptr().add(src_off),
                            dst.as_mut_ptr().add(dst_off),
                            len,
                            true,
                        );
                    }
                    flush_wc_stores();
                    assert!(dst[..dst_off].iter().all(|&b| b == 0xAA));
                    assert_eq!(&dst[dst_off..dst_off + len], &src[src_off..src_off + len]);
                    assert!(dst[dst_off + len..].iter().all(|&b| b == 0xAA));
                }
            }
        }
    }

    use super::*;

    /// A compiler that drops the embedded root signature must not silently
    /// turn submission-owned short uploads into missing writes.
    #[test]
    #[ignore = "requires a D3D12 adapter and a working helper-shader compiler"]
    fn scatter_updates_selected_words_and_keeps_the_rest() {
        let host = host().expect("a real D3D12 host is required");
        let pass = pass(host).expect("the submission-owned scatter shader must be available");
        let initial: [u32; 64] = std::array::from_fn(|i| 0x1234_0000 | i as u32);
        let updates = [(3usize, 0xdead_beefu32), (29, 0x0123_4567), (61, 0x89ab_cdef)];
        let mut expected = initial;
        for &(index, value) in &updates {
            expected[index] = value;
        }
        let (upload, data) = host.upload_buffer(296).expect("upload buffer");
        let output = host.uav_buffer(256).expect("scatter destination");
        let readback = host.read_back_buffer(256).expect("readback buffer");
        let commands = host.new_list().expect("command list");
        // SAFETY: all mappings and copies stay inside their owned buffers.
        // Every resource remains alive until the synchronous submission ends.
        let actual = unsafe {
            data.cast::<u32>().copy_from_nonoverlapping(initial.as_ptr(), initial.len());
            data.add(256).write_bytes(0, 40);
            for (i, &(index, value)) in updates.iter().enumerate() {
                let pair = data.add(272 + i * 8).cast::<u32>();
                pair.write((index * 4) as u32);
                pair.add(1).write(value);
            }
            commands.list.ResourceBarrier(&[transition(
                &output, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
            )]);
            commands.list.CopyBufferRegion(&output, 0, &upload, 0, 256);
            commands.list.ResourceBarrier(&[transition(
                &output, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )]);
            commands.list.SetComputeRootSignature(&pass.root);
            commands.list.SetPipelineState(&pass.pso);
            let constants = [16u32, updates.len() as u32];
            commands.list.SetComputeRoot32BitConstants(0, 2, constants.as_ptr().cast(), 0);
            commands.list.SetComputeRootShaderResourceView(1, upload.GetGPUVirtualAddress() + 256);
            commands.list.SetComputeRootUnorderedAccessView(2, output.GetGPUVirtualAddress());
            commands.list.Dispatch(1, 1, 1);
            commands.list.ResourceBarrier(&[transition(
                &output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            commands.list.CopyBufferRegion(&readback, 0, &output, 0, 256);
            commands.list.Close().expect("close scatter list");
            host.execute_sync_internal(&commands);
            let mut mapped = std::ptr::null_mut();
            readback.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 256 }), Some(&mut mapped))
                .expect("map completed readback");
            let words = *mapped.cast::<[u32; 64]>();
            readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
            host.device.GetDeviceRemovedReason().expect("device remains healthy");
            words
        };
        assert_eq!(actual, expected, "changed words and untouched neighbors");
    }
}
