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

/// Default maximum run length (in bytes) folded into the per-shadow `SCATTER`
/// compute dispatch instead of emitting an individual `CopyBufferRegion`
/// command (`VICTORY_SEND_SHORT`, default `512`). Raising from `256` to `512`
/// folds `260..512 B` dirty runs into the already-dispatched `SCATTER` CS on
/// `victory-send` (`0` extra dispatches, `-150..250` `CopyBufferRegion`/f).
const DEFAULT_SHORT: usize = 512;

fn send_short_limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("VICTORY_SEND_SHORT")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map_or(DEFAULT_SHORT, |n| (n.min(4096)) & !3)
    })
}

/// Pure helper deciding whether a run of `len` bytes at `at` goes as scatter
/// `(offset, word)` pairs under `limit`.
fn short_for(at: usize, len: usize, limit: usize) -> bool {
    len <= limit && at.is_multiple_of(4) && len.is_multiple_of(4)
}

/// Whether a run of `len` bytes at offset `at` of a copy goes as pairs.
fn short(at: usize, len: usize) -> bool {
    short_for(at, len, send_short_limit())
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

/// Whether multi-shadow batched `Store4`+scalar scatter (`SCATTER_MULTI`, up to
/// 28 shadows per `Dispatch`) is enabled (`VICTORY_SCATTER_MULTI`, on unless `0`).
fn scatter_multi_on() -> bool {
    crate::toggled!("VICTORY_SCATTER_MULTI")
}

/// Maximum distinct shadow UAV buffers dispatched in one [`SCATTER_MULTI`] pass
/// (1 root constant + 1 SRV + 28 UAVs = 59 / 64 root-signature dwords).
const SCATTER_MULTI_SLOTS: usize = 28;

const SCATTER_MULTI: &str = r#"
#define RS "RootConstants(num32BitConstants=1, b0), SRV(t0), UAV(u0), UAV(u1), UAV(u2), UAV(u3), UAV(u4), UAV(u5), UAV(u6), UAV(u7), UAV(u8), UAV(u9), UAV(u10), UAV(u11), UAV(u12), UAV(u13), UAV(u14), UAV(u15), UAV(u16), UAV(u17), UAV(u18), UAV(u19), UAV(u20), UAV(u21), UAV(u22), UAV(u23), UAV(u24), UAV(u25), UAV(u26), UAV(u27)"
cbuffer Multi : register(b0) { uint group_table_off; };
ByteAddressBuffer mem : register(t0);
RWByteAddressBuffer card0 : register(u0);
RWByteAddressBuffer card1 : register(u1);
RWByteAddressBuffer card2 : register(u2);
RWByteAddressBuffer card3 : register(u3);
RWByteAddressBuffer card4 : register(u4);
RWByteAddressBuffer card5 : register(u5);
RWByteAddressBuffer card6 : register(u6);
RWByteAddressBuffer card7 : register(u7);
RWByteAddressBuffer card8 : register(u8);
RWByteAddressBuffer card9 : register(u9);
RWByteAddressBuffer card10 : register(u10);
RWByteAddressBuffer card11 : register(u11);
RWByteAddressBuffer card12 : register(u12);
RWByteAddressBuffer card13 : register(u13);
RWByteAddressBuffer card14 : register(u14);
RWByteAddressBuffer card15 : register(u15);
RWByteAddressBuffer card16 : register(u16);
RWByteAddressBuffer card17 : register(u17);
RWByteAddressBuffer card18 : register(u18);
RWByteAddressBuffer card19 : register(u19);
RWByteAddressBuffer card20 : register(u20);
RWByteAddressBuffer card21 : register(u21);
RWByteAddressBuffer card22 : register(u22);
RWByteAddressBuffer card23 : register(u23);
RWByteAddressBuffer card24 : register(u24);
RWByteAddressBuffer card25 : register(u25);
RWByteAddressBuffer card26 : register(u26);
RWByteAddressBuffer card27 : register(u27);
#define DO_QUAD(C) C.Store4(addr, val)
#define DO_WORD(C) C.Store(p.x, p.y)
[RootSignature(RS)]
[numthreads(256, 1, 1)]
void main(uint3 gid : SV_GroupID, uint tid : SV_GroupIndex) {
    uint2 g = mem.Load2(group_table_off + gid.x * 8u);
    uint slot = g.y & 31u;
    uint is_quad = (g.y >> 5u) & 1u;
    uint count = g.y >> 6u;
    if (tid >= count) return;
    if (is_quad != 0u) {
        uint base = g.x + tid * 20u;
        uint addr = mem.Load(base);
        uint4 val = mem.Load4(base + 4u);
        switch (slot) {
            case 0u: DO_QUAD(card0); break;
            case 1u: DO_QUAD(card1); break;
            case 2u: DO_QUAD(card2); break;
            case 3u: DO_QUAD(card3); break;
            case 4u: DO_QUAD(card4); break;
            case 5u: DO_QUAD(card5); break;
            case 6u: DO_QUAD(card6); break;
            case 7u: DO_QUAD(card7); break;
            case 8u: DO_QUAD(card8); break;
            case 9u: DO_QUAD(card9); break;
            case 10u: DO_QUAD(card10); break;
            case 11u: DO_QUAD(card11); break;
            case 12u: DO_QUAD(card12); break;
            case 13u: DO_QUAD(card13); break;
            case 14u: DO_QUAD(card14); break;
            case 15u: DO_QUAD(card15); break;
            case 16u: DO_QUAD(card16); break;
            case 17u: DO_QUAD(card17); break;
            case 18u: DO_QUAD(card18); break;
            case 19u: DO_QUAD(card19); break;
            case 20u: DO_QUAD(card20); break;
            case 21u: DO_QUAD(card21); break;
            case 22u: DO_QUAD(card22); break;
            case 23u: DO_QUAD(card23); break;
            case 24u: DO_QUAD(card24); break;
            case 25u: DO_QUAD(card25); break;
            case 26u: DO_QUAD(card26); break;
            default: DO_QUAD(card27); break;
        }
    } else {
        uint2 p = mem.Load2(g.x + tid * 8u);
        switch (slot) {
            case 0u: DO_WORD(card0); break;
            case 1u: DO_WORD(card1); break;
            case 2u: DO_WORD(card2); break;
            case 3u: DO_WORD(card3); break;
            case 4u: DO_WORD(card4); break;
            case 5u: DO_WORD(card5); break;
            case 6u: DO_WORD(card6); break;
            case 7u: DO_WORD(card7); break;
            case 8u: DO_WORD(card8); break;
            case 9u: DO_WORD(card9); break;
            case 10u: DO_WORD(card10); break;
            case 11u: DO_WORD(card11); break;
            case 12u: DO_WORD(card12); break;
            case 13u: DO_WORD(card13); break;
            case 14u: DO_WORD(card14); break;
            case 15u: DO_WORD(card15); break;
            case 16u: DO_WORD(card16); break;
            case 17u: DO_WORD(card17); break;
            case 18u: DO_WORD(card18); break;
            case 19u: DO_WORD(card19); break;
            case 20u: DO_WORD(card20); break;
            case 21u: DO_WORD(card21); break;
            case 22u: DO_WORD(card22); break;
            case 23u: DO_WORD(card23); break;
            case 24u: DO_WORD(card24); break;
            case 25u: DO_WORD(card25); break;
            case 26u: DO_WORD(card26); break;
            default: DO_WORD(card27); break;
        }
    }
}
"#;

struct Pass {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    multi: Option<(ID3D12RootSignature, ID3D12PipelineState)>,
}

fn pass(host: &Host) -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| make_pass(&host.device)).as_ref()
}

fn make_multi_pass(device: &ID3D12Device) -> Option<(ID3D12RootSignature, ID3D12PipelineState)> {
    let code = compile(
        SCATTER_MULTI,
        windows::core::s!("main"),
        windows::core::s!("cs_5_1"),
    )
    .ok()?;
    // SAFETY: the code lives through the calls; the root signature is inside it.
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
        name(&pso, || "victory: batched multi-shadow scatter (Store4+Store)".into());
        Some((root, pso))
    }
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
        let multi = make_multi_pass(device);
        Some(Pass { root, pso, multi })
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

/// Pure trim floor calculation for [`trim`]: returns `(sysram_floor, bar_trim_floor)`.
/// - Keeps a small warm SysRAM floor (`16 MiB` on `small_host_ram`, `32 MiB` on
///   `>= 24 GiB` hosts) even under host-RAM `critical_commit()` so `victory-send`
///   never stalls for ~2s inside cold `CreateCommittedResource` during streaming.
/// - NEVER wipes discrete-VRAM `SPARE_BAR` on host-RAM `critical_commit()`
///   (discrete VRAM relieves host RAM pressure); trims `SPARE_BAR` only above a
///   `64 MiB` warm floor when `!room_lately` (VRAM pressure).
pub(super) fn trim_floors(
    critical_commit: bool,
    keeps_under_pressure: bool,
    kept_bytes: u64,
    small_host_ram: bool,
    room_lately: bool,
) -> (u64, Option<u64>) {
    let sysram_floor = if critical_commit {
        if small_host_ram { 16 << 20 } else { 32 << 20 }
    } else if keeps_under_pressure {
        kept_bytes
    } else if small_host_ram {
        16 << 20
    } else {
        64 << 20
    };
    let bar_trim_floor = (!room_lately).then_some(64 << 20);
    (sysram_floor, bar_trim_floor)
}

/// Pure `SPARE_BAR` selection policy for [`memory`]: picks the smallest entry
/// with `size <= entry <= max_reuse`; when none fits and `!can_alloc_bar`
/// (VRAM >= 90% or `BAR_SEND_BYTES` at cap), falls back to the smallest
/// resident `entry >= size` before falling through to SysRAM `SPARE` /
/// cold `CreateCommittedResource`.
pub(super) fn spare_bar_pick_index_by<T>(
    items: &[T],
    size_of: impl Fn(&T) -> u64,
    size: u64,
    max_reuse: u64,
    can_alloc_bar: bool,
) -> Option<usize> {
    items
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            let s = size_of(m);
            s >= size && s <= max_reuse
        })
        .min_by_key(|(_, m)| size_of(m))
        .map(|(i, _)| i)
        .or_else(|| {
            (!can_alloc_bar)
                .then(|| {
                    items
                        .iter()
                        .enumerate()
                        .filter(|(_, m)| size_of(m) >= size)
                        .min_by_key(|(_, m)| size_of(m))
                        .map(|(i, _)| i)
                })
                .flatten()
        })
}

/// Pure eviction predicate for [`trim`]: evicts while `total > floor`, keeping
/// at least one warm buffer alive (`len > 1`) whenever `floor > 0` so a single
/// large buffer never gets wiped down to `0` and triggers a cold allocation.
#[inline]
pub(super) fn should_evict_spare(total: u64, floor: u64, len: usize) -> bool {
    total > floor && (if floor > 0 { len > 1 } else { len > 0 })
}

/// Under host memory pressure the spares go down to a warm floor (preserving
/// steady-state send buffers so `victory-send` does not thrash cold
/// `CreateCommittedResource` during streaming). Discrete-VRAM `SPARE_BAR` is
/// only trimmed above its `64 MiB` warm floor under VRAM pressure.
pub(super) fn trim() {
    let (sysram_floor, bar_trim_floor) = trim_floors(
        crate::residency::critical_commit(),
        super::keeps_under_pressure(),
        kept(),
        crate::residency::small_host_ram(),
        crate::resource::room_lately(),
    );
    let mut evicted = Vec::new();
    {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        spare.sort_by_key(|m| std::cmp::Reverse(m.size));
        let mut total: u64 = spare.iter().map(|m| m.size).sum();
        while should_evict_spare(total, sysram_floor, spare.len()) {
            // Evict smallest-first so the largest reusable buffer stays warm.
            if let Some(m) = spare.pop() {
                total = total.saturating_sub(m.size);
                evicted.push(m);
            }
        }
    }
    if let Some(bar_floor) = bar_trim_floor {
        let mut bar = SPARE_BAR.lock().unwrap_or_else(|e| e.into_inner());
        let mut total: u64 = bar.iter().map(|m| m.size).sum();
        while should_evict_spare(total, bar_floor, bar.len()) {
            let old = bar.remove(0);
            total = total.saturating_sub(old.size);
            evicted.push(old);
        }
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
    // Unset: on in production (falls back cleanly to SysRAM WRITE_BACK when
    // Resizable BAR / `GPU_UPLOAD` is unavailable or VRAM exceeds 82%).
    *ON.get_or_init(|| match std::env::var_os("VICTORY_SEND_BAR") {
        Some(v) => v == "1",
        None => !cfg!(test) || crate::residency::shared_is_small(),
    })
}

/// Whether SysRAM send buffers request CPU-cached `WRITE_BACK` `L0` custom
/// heap memory (`VICTORY_SEND_WB`, default on via `toggled!`) so `send::take`
/// writes at full L1/L2/L3 cache speed instead of stalling on write-combining
/// buffers; falls back cleanly to standard `UPLOAD` + AVX2 non-temporal stores.
fn write_back() -> bool {
    crate::toggled!("VICTORY_SEND_WB")
}

/// Pure BAR VRAM headroom gate for [`bar_room_available`]: on `>= 16 GiB`-class
/// GPUs (DXGI budget `>= 14 GiB`), allows BAR allocations up to `90%` of budget
/// while keeping at least `1.5 GiB` of VRAM reserve so pre-drained textures
/// (`resource::room()` 85% line) never starve `GPU_UPLOAD` BAR send buffers.
/// Smaller GPUs keep the conservative `82%` cap.
pub(super) fn bar_room_for(video_memory: Option<[u64; 4]>, current_bar_bytes: u64, alloc: u64) -> bool {
    const HIGH_VRAM_BUDGET: u64 = 14 << 30;
    const HIGH_VRAM_RESERVE: u64 = 1536 << 20; // 1.5 GiB
    if current_bar_bytes.saturating_add(alloc) > BAR_POOL_MOST {
        return false;
    }
    let Some([budget, used, ..]) = video_memory else {
        return true;
    };
    if budget == 0 {
        return true;
    }
    let after = used.saturating_add(alloc);
    if budget >= HIGH_VRAM_BUDGET {
        u128::from(after) * 100 < u128::from(budget) * 90 && after.saturating_add(HIGH_VRAM_RESERVE) <= budget
    } else {
        u128::from(after) * 100 < u128::from(budget) * 82
    }
}

fn bar_room_available(host: &Host, alloc: u64) -> bool {
    // BAR `GPU_UPLOAD` lives in discrete VRAM (not host RAM), so using it when
    // VRAM has headroom actually relieves host RAM pressure.
    bar_room_for(host.video_memory(), BAR_SEND_BYTES.load(Ordering::Relaxed), alloc)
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
        let can_alloc_bar = bar_room_available(host, alloc);
        {
            let mut spare = SPARE_BAR.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(i) = spare_bar_pick_index_by(&spare, |m| m.size, size, max_reuse, can_alloc_bar) {
                return Some(spare.swap_remove(i));
            }
        }
        if can_alloc_bar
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
/// bytes), scalar `[offset, word]` pairs, and 16-byte `[offset, w0..w3]` quads.
struct Copy {
    runs: Vec<(usize, u64, usize)>,
    pairs: (u64, u32),
    quads: (u64, u32),
}

impl Copy {
    #[inline]
    fn has_scatter(&self) -> bool {
        self.pairs.1 > 0 || self.quads.1 > 0
    }
}

/// Where a submission's bytes are taken to.
pub(super) struct Own {
    memory: Memory,
    copies: Vec<Copy>,
    /// Reserved byte offset & capacity (in 8-byte `uint2` group descriptors)
    /// for [`SCATTER_MULTI`] at the tail of `memory` (`0` when scalar-only).
    multi_table_off: u64,
    multi_table_cap: usize,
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
    let scatter_pass = pass(host)?;
    let use_multi = scatter_multi_on() && scatter_pass.multi.is_some();
    // Runs of whole words of the copy: only those are pairs/quads. (A byte beside
    // them in a word may be the card's.)
    let short = |&(a, b): &(usize, usize)| short(a, b - a);
    let mut at = 0u64;
    let mut copies = Vec::with_capacity(dirty.len());
    let mut chunk_plans: Vec<(usize, usize, usize, u64, u64)> = Vec::new();
    let mut total_run_bytes = 0u64;
    let mut total_moves = 0usize;
    let mut total_pair_words = 0u64;
    let mut total_multi_groups = 0usize;
    for (dirty_idx, (_, ranges)) in dirty.iter().enumerate() {
        let mut runs = Vec::new();
        let mut quads = 0usize;
        let mut words = 0usize;
        let mut chunk_start = 0usize;
        let mut chunk_quads = 0usize;
        let mut chunk_words = 0usize;
        let mut chunk_rel_quads = 0usize;
        let mut chunk_rel_words = 0usize;
        for (idx, &(a, b)) in ranges.iter().enumerate() {
            let len = b - a;
            if short(&(a, b)) {
                if use_multi {
                    let q = len / 16;
                    let w = (len & 15) / 4;
                    quads += q;
                    words += w;
                    chunk_quads += q;
                    chunk_words += w;
                } else {
                    let w = len / 4;
                    words += w;
                    chunk_words += w;
                }
            } else {
                runs.push((a, at, len));
                at += (len as u64).next_multiple_of(16);
                total_run_bytes += len as u64;
            }
            if idx + 1 - chunk_start == RUNS_AT_A_TIME || idx + 1 == ranges.len() {
                if chunk_quads > 0 || chunk_words > 0 {
                    chunk_plans.push((
                        dirty_idx,
                        chunk_start,
                        idx + 1,
                        (chunk_rel_quads * 20) as u64,
                        (chunk_rel_words * 8) as u64,
                    ));
                    chunk_rel_quads += chunk_quads;
                    chunk_rel_words += chunk_words;
                    chunk_quads = 0;
                    chunk_words = 0;
                }
                chunk_start = idx + 1;
            }
        }
        total_moves += runs.len();
        total_pair_words += (quads * 4 + words) as u64;
        let quads_at = at;
        if quads > 0 {
            at += (quads as u64 * 20).next_multiple_of(16);
        }
        let pairs_at = at;
        if words > 0 {
            at += (words as u64 * 8).next_multiple_of(16);
        }
        if use_multi && (quads > 0 || words > 0) {
            total_multi_groups += quads.div_ceil(256) + words.div_ceil(256);
        }
        copies.push(Copy {
            runs,
            pairs: (pairs_at, words as u32),
            quads: (quads_at, quads as u32),
        });
    }
    if at == 0 {
        return None;
    }
    let multi_table_off = at;
    let multi_table_cap = if use_multi { total_multi_groups } else { 0 };
    if multi_table_cap > 0 {
        at += (multi_table_cap as u64 * 8).next_multiple_of(16);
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
        .map(|(dirty_idx, start, end, rel_quad_bytes, rel_word_bytes)| {
            let (shadow, ranges) = &dirty[dirty_idx];
            let to_quads = memory.data + copies[dirty_idx].quads.0 as usize + rel_quad_bytes as usize;
            let to_pairs = memory.data + copies[dirty_idx].pairs.0 as usize + rel_word_bytes as usize;
            (shadow, &ranges[start..end], to_quads, to_pairs)
        })
        .collect();
    let use_stream_wc = memory.on_card || !memory.is_wb;
    let run_scatter = |i: usize| {
        #[repr(align(64))]
        struct PairStage([std::mem::MaybeUninit<[u32; 2]>; 512]);
        #[repr(align(64))]
        struct QuadStage([std::mem::MaybeUninit<[u32; 5]>; 256]);
        let mut stage = PairStage([const { std::mem::MaybeUninit::uninit() }; 512]);
        let mut qstage = QuadStage([const { std::mem::MaybeUninit::uninit() }; 256]);
        let mut staged = 0usize;
        let mut qstaged = 0usize;
        let (shadow, ranges, to_quads, to_pairs) = work[i];
        let mut mapping: Option<crate::shadow::CpuMapping<'_>> = None;
        let mut to_q = to_quads as *mut [u32; 5];
        let mut to = to_pairs as *mut [u32; 2];
        for &(a, b) in ranges.iter().filter(|r| short(r)) {
            let run_len = b - a;
            if !mapping.as_ref().is_some_and(|m| m.covers(a, run_len)) {
                mapping = Some(shadow.card_data_range(a, run_len));
            }
            let base = mapping.as_ref().unwrap();
            let mut offset = a;
            if use_multi {
                let mut rem_quads = run_len / 16;
                while rem_quads > 0 {
                    let take_q = rem_quads.min(256 - qstaged);
                    // SAFETY: `offset..offset + take_q * 16` lies inside `base`;
                    // `qstaged..qstaged + take_q` lies within `qstage.0` (`256`).
                    unsafe {
                        let mut src = base.ptr_at(offset).cast::<[u32; 4]>();
                        let dst = qstage.0.as_mut_ptr().add(qstaged).cast::<[u32; 5]>();
                        for k in 0..take_q {
                            let [w0, w1, w2, w3] = src.read_unaligned();
                            dst.add(k).write([(offset + k * 16) as u32, w0, w1, w2, w3]);
                            src = src.add(1);
                        }
                    }
                    qstaged += take_q;
                    offset += take_q * 16;
                    rem_quads -= take_q;
                    if qstaged == 256 {
                        // SAFETY: `qstage.0[..256]` is initialized and `to_q` has exact reserved room.
                        unsafe {
                            copy_to_send(qstage.0.as_ptr().cast::<u8>(), to_q.cast::<u8>(), 256 * 20, use_stream_wc);
                            to_q = to_q.add(256);
                        }
                        qstaged = 0;
                    }
                }
            }
            let mut rem_words = (b - offset) / 4;
            while rem_words > 0 {
                let take_w = rem_words.min(512 - staged);
                // SAFETY: `offset..offset + take_w * 4` lies inside `base`;
                // `staged..staged + take_w` lies within `stage.0` (`512`).
                unsafe {
                    let mut src = base.ptr_at(offset).cast::<u32>();
                    let dst = stage.0.as_mut_ptr().add(staged).cast::<[u32; 2]>();
                    for k in 0..take_w {
                        let word = src.read_unaligned();
                        dst.add(k).write([(offset + k * 4) as u32, word]);
                        src = src.add(1);
                    }
                }
                staged += take_w;
                offset += take_w * 4;
                rem_words -= take_w;
                if staged == 512 {
                    // SAFETY: `stage.0[..512]` is fully initialized and `to` has exact reserved room.
                    unsafe {
                        copy_to_send(stage.0.as_ptr().cast::<u8>(), to.cast::<u8>(), 512 * 8, use_stream_wc);
                        to = to.add(512);
                    }
                    staged = 0;
                }
            }
        }
        if qstaged > 0 {
            // SAFETY: `qstage.0[..qstaged]` is initialized and `to_q` has exact reserved room.
            unsafe {
                copy_to_send(qstage.0.as_ptr().cast::<u8>(), to_q.cast::<u8>(), qstaged * 20, use_stream_wc);
            }
        }
        if staged > 0 {
            // SAFETY: `stage.0[..staged]` is fully initialized and `to` has exact reserved room.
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
        multi_table_off,
        multi_table_cap,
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

    /// Dispatches all scatter work (either via 28-slot `SCATTER_MULTI` with
    /// `Store4` + scalar `Store`, or legacy per-shadow `SCATTER`).
    ///
    /// # Safety
    /// Open command list with all target shadows in UAV/COMMON-compatible state.
    unsafe fn record_scatters(
        &self,
        host: &Host,
        list: &ID3D12GraphicsCommandList,
        dirty: &[(std::sync::Arc<Shadow>, crate::shadow::DirtyRanges)],
    ) {
        let Some(pass) = pass(host) else {
            return;
        };
        let source = &self.memory.buffer;
        // SAFETY: live mapped upload/BAR buffer owned by `self`.
        let source_gpu = unsafe { source.GetGPUVirtualAddress() };
        if self.multi_table_cap > 0
            && let Some((m_root, m_pso)) = pass.multi.as_ref()
        {
            let active: Vec<(u64, (u64, u32), (u64, u32))> = dirty
                .iter()
                .zip(&self.copies)
                .filter(|(_, c)| c.has_scatter())
                .map(|((s, _), c)| (s.buffer_gpu(), c.quads, c.pairs))
                .collect();
            if active.is_empty() {
                return;
            }
            let use_stream_wc = self.memory.on_card || !self.memory.is_wb;
            let mut table_cursor = self.multi_table_off;
            let mut groups: Vec<[u32; 2]> = Vec::with_capacity(self.multi_table_cap.min(256));
            // SAFETY: live root signature, PSO, and GPU VAs.
            unsafe {
                list.SetComputeRootSignature(m_root);
                list.SetPipelineState(m_pso);
                list.SetComputeRootShaderResourceView(1, source_gpu);
                for chunk in active.chunks(SCATTER_MULTI_SLOTS) {
                    let pad_gpu = chunk[0].0;
                    for s in 0..SCATTER_MULTI_SLOTS {
                        let gpu = chunk.get(s).map_or(pad_gpu, |e| e.0);
                        list.SetComputeRootUnorderedAccessView(2 + s as u32, gpu);
                    }
                    groups.clear();
                    for (s, &(_, (q_at, q_n), (p_at, p_n))) in chunk.iter().enumerate() {
                        let mut done = 0u32;
                        while done < q_n {
                            let n = (q_n - done).min(256);
                            groups.push([(q_at as u32) + done * 20, (n << 6) | (1 << 5) | (s as u32)]);
                            done += n;
                        }
                        let mut done = 0u32;
                        while done < p_n {
                            let n = (p_n - done).min(256);
                            groups.push([(p_at as u32) + done * 8, (n << 6) | (s as u32)]);
                            done += n;
                        }
                    }
                    if groups.is_empty() {
                        continue;
                    }
                    let bytes = groups.len() * 8;
                    let dst = (self.memory.data + table_cursor as usize) as *mut u8;
                    copy_to_send(groups.as_ptr().cast::<u8>(), dst, bytes, use_stream_wc);
                    if use_stream_wc {
                        flush_wc_stores();
                    }
                    let mut done_g = 0u32;
                    let total_g = groups.len() as u32;
                    while done_g < total_g {
                        let n = (total_g - done_g).min(D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION);
                        let off = (table_cursor as u32) + done_g * 8;
                        list.SetComputeRoot32BitConstants(0, 1, (&off as *const u32).cast(), 0);
                        list.Dispatch(n, 1, 1);
                        done_g += n;
                    }
                    table_cursor += bytes as u64;
                }
            }
            return;
        }
        // Fallback: legacy per-shadow scalar `SCATTER`.
        // SAFETY: live root signature, PSO, and GPU VAs.
        unsafe {
            list.SetComputeRootSignature(&pass.root);
            list.SetPipelineState(&pass.pso);
            list.SetComputeRootShaderResourceView(1, source_gpu);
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
                (Vec::with_capacity(dirty.len() + 1), Vec::with_capacity(dirty.len()));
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
                if copy.has_scatter() {
                    has_pairs = true;
                    wrote_scatter = true;
                    if wrote_copy {
                        first_eb.push(D3D12_BUFFER_BARRIER {
                            SyncBefore: D3D12_BARRIER_SYNC_COPY,
                            SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                            AccessBefore: D3D12_BARRIER_ACCESS_COPY_DEST,
                            AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                            // SAFETY: non-owning borrow; `dirty` keeps `shadow.buffer` live through `Barrier`.
                            pResource: unsafe { std::mem::transmute_copy(&shadow.buffer) },
                            Offset: 0,
                            Size: u64::MAX,
                        });
                    }
                }
                if !copy.runs.is_empty() || wrote_scatter {
                    let (sync_b, access_b) = if wrote_scatter {
                        (D3D12_BARRIER_SYNC_COMPUTE_SHADING, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS)
                    } else {
                        (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COPY_DEST)
                    };
                    // Flush copy/scatter writes for both `card_pass` (when
                    // hashed) and any buffer stage/access in subsequent title
                    // lists (Enhanced Barriers do not implicitly flush across
                    // `ExecuteCommandLists`; avoiding `SYNC_ALL` keeps ROP/RTV/DSV
                    // pipelines running).
                    let sync_after = if super::place::narrow_access() {
                        super::place::BUF_SYNC_ALL
                    } else {
                        D3D12_BARRIER_SYNC_ALL
                    };
                    last_eb.push(D3D12_BUFFER_BARRIER {
                        SyncBefore: sync_b,
                        SyncAfter: sync_after,
                        AccessBefore: access_b,
                        AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
                        // SAFETY: non-owning borrow; `dirty` keeps `shadow.buffer` live through `Barrier`.
                        pResource: unsafe { std::mem::transmute_copy(&shadow.buffer) },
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
                    // SAFETY: non-owning borrow; `self.memory.buffer` stays live through `Barrier`.
                    pResource: unsafe { std::mem::transmute_copy(source) },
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
                bars.clear();
            };
            emit_eb(&mut first_eb);
            if has_pairs {
                // SAFETY: the caller's; live objects.
                unsafe { self.record_scatters(host, list, dirty) };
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
            if copy.has_scatter() {
                has_pairs = true;
                if let Some(was) = state {
                    first.push(transition(&shadow.buffer, was, write));
                }
                state = Some(write);
            }
            let hashed = shadow.card_has_before();
            if let Some(was) = state {
                if hashed && (!copy.runs.is_empty() || copy.has_scatter()) {
                    last.push(transition(&shadow.buffer, was, read));
                } else if !hashed && was == write {
                    // Explicit `UNORDERED_ACCESS` does not decay to `COMMON`
                    // at `ExecuteCommandLists` end.
                    last.push(transition(&shadow.buffer, was, D3D12_RESOURCE_STATE_COMMON));
                }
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
            if has_pairs {
                self.record_scatters(host, list, dirty);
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
    if stream_wc && len >= 64 && std::arch::is_x86_feature_detected!("avx2") {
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
#[path = "../../tests/unit/host/send.rs"]
mod tests;
