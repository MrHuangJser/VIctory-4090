//! Draws on the host GPU (decision 0007, step 3). A list keeps the state
//! the title sets for its draws (pipeline, descriptor heaps, root
//! arguments, vertex and index buffers, targets); each draw then brings the
//! host list up to date: the host pipeline and our root signature, the
//! user data the translated shaders read, the host copies of the buffers
//! and descriptors they read, and the states of the textures involved.
//! State the host keeps across draws (viewports, scissors, blend factor,
//! stencil reference, topology, targets) is set on the host list as the
//! title sets it.

use std::sync::atomic::{AtomicU64, Ordering};

/// 人脸重定位计算 CS_DefragHeap_ComputeRelocations 的调度统计。
/// Direct dispatches of CS_DefragHeap_ComputeRelocations, the groups they named,
/// and indirect dispatches whose group count is not known here.
static DEFRAG_DISPATCHES: AtomicU64 = AtomicU64::new(0);
static DEFRAG_GROUPS: AtomicU64 = AtomicU64::new(0);
static DEFRAG_INDIRECT: AtomicU64 = AtomicU64::new(0);

const DEFRAG_HASH: &str = "02384a60fda6f2d0";

pub(crate) fn defrag_counts() -> (u64, u64, u64) {
    (
        DEFRAG_DISPATCHES.load(Ordering::Relaxed),
        DEFRAG_GROUPS.load(Ordering::Relaxed),
        DEFRAG_INDIRECT.load(Ordering::Relaxed),
    )
}

fn note_defrag(p: &HostPipeline, groups: Option<u64>) {
    let Some(stage) = p.stages.first() else {
        return;
    };
    if stage.shader.hash != DEFRAG_HASH {
        return;
    }
    if let Some(groups) = groups {
        DEFRAG_DISPATCHES.fetch_add(1, Ordering::Relaxed);
        DEFRAG_GROUPS.fetch_add(groups, Ordering::Relaxed);
    } else {
        DEFRAG_INDIRECT.fetch_add(1, Ordering::Relaxed);
    }
}

use victory_shader::resource::RootIndexedView;
use victory_shader::{ResourceType, RootType, UsedResource};

use crate::descriptor::View;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::core::Interface;

use crate::host::HostList;
use crate::object::This;
use crate::pipeline::host::{HostPipeline, RootViewBinding};

/// Shader interface metadata shared by every pipeline variant and draw.
pub(crate) struct TablePlan {
    groups: Vec<TableGroup>,
    // Direct entries can interleave slots. Preserve their declaration order
    // when recording resource reads, writes, and transitions.
    direct: Vec<(usize, usize)>,
}

struct TableGroup {
    slot: u8,
    has_cbv: bool,
    has_uav: bool,
    max_dword: u32,
    entries: Vec<UsedResource>,
    /// Index of each entry in `Translated::used`, matching `victory_shader::WrittenUavs`.
    used_indices: Vec<usize>,
    indexed: Vec<RootIndexedView>,
    // Sorted `(descriptor_number, entry_index)` pairs (retaining duplicates if
    // multiple declarations share one descriptor so per-UAV write checks union all).
    by_descriptor: Vec<(u32, usize)>,
}

impl TablePlan {
    pub(crate) fn new(used: &[UsedResource], indexed: &[RootIndexedView]) -> Self {
        let mut slots: Vec<_> = used
            .iter()
            .filter(|u| u.root == RootType::Table)
            .map(|u| u.slot)
            .collect();
        slots.sort_unstable();
        slots.dedup();
        let mut groups: Vec<_> = slots
            .iter()
            .map(|&slot| TableGroup {
                slot,
                has_cbv: false,
                has_uav: false,
                max_dword: 0,
                entries: Vec::new(),
                used_indices: Vec::new(),
                by_descriptor: Vec::new(),
                indexed: indexed.iter().filter(|v| v.table_slot == slot).copied().collect(),
            })
            .collect();
        let mut direct = Vec::new();
        for (used_idx, &u) in used.iter().enumerate().filter(|(_, u)| u.root == RootType::Table) {
            let i = slots
                .binary_search(&u.slot)
                .expect("table slot collected from these declarations");
            let group = &mut groups[i];
            group.has_cbv |= u.kind == ResourceType::Cbv;
            group.has_uav |= u.kind == ResourceType::Uav;
            group.max_dword = group.max_dword.max(u.table_offset_dwords);
            direct.push((i, group.entries.len()));
            group
                .by_descriptor
                .push((u.table_offset_dwords / 8, group.entries.len()));
            group.entries.push(u);
            group.used_indices.push(used_idx);
        }
        for group in &mut groups {
            group.by_descriptor.sort_by_key(|item| item.0);
        }
        Self { groups, direct }
    }
}

impl TableGroup {
    fn entry(&self, descriptor: u32) -> Option<&UsedResource> {
        let i = self.by_descriptor.partition_point(|item| item.0 < descriptor);
        let &(desc, entry_idx) = self.by_descriptor.get(i)?;
        (desc == descriptor).then(|| &self.entries[entry_idx])
    }

    /// Whether any declaration at `descriptor` in this table may be written as
    /// `(buffer_uav, image_uav)` according to `written`.
    #[allow(dead_code)]
    fn descriptor_uav_writes(&self, descriptor: u32, written: &victory_shader::WrittenUavs) -> (bool, bool) {
        let i = self.by_descriptor.partition_point(|item| item.0 < descriptor);
        let mut buf = false;
        let mut img = false;
        for &(desc, entry_idx) in &self.by_descriptor[i..] {
            if desc != descriptor {
                break;
            }
            let used_idx = self.used_indices[entry_idx];
            buf |= written.writes_used_buffer(used_idx);
            img |= written.writes_used_image(used_idx);
        }
        (buf, img)
    }

    #[inline]
    fn span_uav_writes(
        &self,
        span: &[(u32, usize)],
        written: &victory_shader::WrittenUavs,
    ) -> (bool, bool) {
        let mut buf = false;
        let mut img = false;
        for &(_, entry_idx) in span {
            let used_idx = self.used_indices[entry_idx];
            buf |= written.writes_used_buffer(used_idx);
            img |= written.writes_used_image(used_idx);
        }
        (buf, img)
    }

    /// Conservative `(buffer_uav, image_uav)` write flags for a dynamically
    /// indexed descriptor (`RootIndexedView`) with no static `entry(k)`.
    fn dynamic_uav_writes(&self, written: &victory_shader::WrittenUavs) -> (bool, bool) {
        let mut buf = written.all_buffer_uavs;
        let mut img = written.all_image_uavs;
        if !buf || !img {
            for (u, &used_idx) in self.entries.iter().zip(&self.used_indices) {
                if u.kind == ResourceType::Uav {
                    buf |= written.writes_used_buffer(used_idx);
                    img |= written.writes_used_image(used_idx);
                    if buf && img {
                        break;
                    }
                }
            }
        }
        (buf, img)
    }

    fn needs_snapshot(&self, heap: &crate::descriptor::Heap, host_count: u32, table: u64) -> bool {
        let index_at = |dword: u32| {
            table
                .checked_add(u64::from(dword) * 4)
                .and_then(|end| heap.index(end))
        };
        match index_at(self.max_dword) {
            Some(i) => i >= host_count,
            None => self
                .entries
                .iter()
                .any(|u| index_at(u.table_offset_dwords).is_some_and(|i| i >= host_count)),
        }
    }
}

/// A root argument as the title set it.
#[derive(Debug, Clone, Default, PartialEq)]
enum Root {
    #[default]
    None,
    /// A descriptor table's first descriptor (an address in a heap).
    Table(u64),
    Constants(Vec<u32>),
    /// A root view's GPU address.
    View(u64),
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct VertexView {
    address: u64,
    size: u32,
    stride: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct IndexView {
    address: u64,
    size: u32,
    format: u32,
}

/// Host states of a depth target, and of a texture shaders read.
const DEPTH_WRITE: u32 = 0x10;
const DEPTH_READ: u32 = 0x20;
const SHADER_RESOURCE: u32 = 0x40 | 0x80;

thread_local! {
    /// While a draw is prepared (`State::bind`, then its targets' states):
    /// the depth target the draw only tests (0: none, or one it writes),
    /// and whether a view its shaders read is of that same texture.
    static TESTED_DEPTH: std::cell::Cell<(usize, bool)> =
        const { std::cell::Cell::new((0, false)) };
    /// While a stage's tables are walked (`State::tables`): whether that
    /// stage's shader can store to buffers (`Translated::stores`) or images (`Translated::image_stores`).
    static STORES: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    static IMAGE_STORES: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    /// While `State::early_textures` runs the texture pass: the
    /// milliseconds and the bytes that run may take, in place of the
    /// pass's own per frame.
    static PASS_BUDGET: std::cell::Cell<Option<(u64, u64, bool)>> = const { std::cell::Cell::new(None) };
    /// Entries of tables not made afresh that the list of this epoch
    /// ([`HostList::epoch`]) brought up to date, and whether that read the
    /// tested depth target ([`table_same`]).
    static SAME_ENTRIES: std::cell::RefCell<(
        u64,
        std::collections::HashMap<SameEntry, bool, std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    )> = const { std::cell::RefCell::new((0, std::collections::HashMap::with_hasher(std::hash::BuildHasherDefault::new()))) };
    /// Pure buffer SRV entries of direct tables brought up to date at the
    /// list's write epoch (`HostList::write_epoch` + `watch::changes`), so
    /// unrelated texture transitions never wipe cached direct buffer SRVs.
    static SAME_BUF_ENTRIES: std::cell::RefCell<(
        u64,
        std::collections::HashSet<(u64, u64), std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    )> = const { std::cell::RefCell::new((0, std::collections::HashSet::with_hasher(std::hash::BuildHasherDefault::new()))) };
}

/// A `VIEW_TAG` table entry as [`SAME_ENTRIES`] knows it: its handle,
/// `(generation << 32) | index`, resource kind, tested depth target, and write flags.
type SameEntry = (u64, u64, ResourceType, usize, u8);

/// Resolves the synchronous full-heap texture pass budget before decoration
/// bakes: when `sources_on` is true and `VICTORY_BAKE_TEXTURES_MS` is not
/// explicitly set, return `0` so decoration bakes upload only their own
/// referenced sources instead of stalling for up to 1,500 ms uploading
/// thousands of unrelated world textures synchronously.
fn resolve_bake_ms(explicit: Option<u64>, sources_on: bool) -> u64 {
    match explicit {
        Some(ms) => ms,
        None if sources_on => 0,
        None => 1500,
    }
}

/// The milliseconds of every frame the pass that uploads textures picked
/// by index takes before a shader that picks by index has asked for it
/// (`VICTORY_EARLY_TEXTURES_MS`, 12; 0: never, as before), and the
/// milliseconds the full-heap pass may take just before a draw of the title's
/// decoration bake (`VICTORY_BAKE_TEXTURES_MS`, default 0).
///
/// The pass ran only from the first world frame on, where it met some
/// 24,000 slots at once and needed 60-80 frames for them. The title bakes
/// its characters' skin and decorations into textures of its own while it
/// loads, 159-1,165 frames before that (runs 156-174), with a pixel shader
/// that picks its sources by index: whatever was not on the card then was
/// baked as nothing, once, for the run. On the console a texture is there
/// when its bytes are.
fn early_budgets() -> (u64, u64) {
    static MS: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    *MS.get_or_init(|| {
        let parse = |name: &str| std::env::var(name).ok().and_then(|v| v.trim().parse::<u64>().ok());
        (
            parse("VICTORY_EARLY_TEXTURES_MS").unwrap_or(12),
            resolve_bake_ms(parse("VICTORY_BAKE_TEXTURES_MS"), true),
        )
    })
}

/// Frames ahead the pass before a bake takes slots from that are due only
/// then: those of notices (1 and 2), and the first looks again
/// ([`RECHECK_FRAMES`]), these at the frame's first bake alone (a look reads
/// 48 KiB, and a frame bakes up to sixteen times).
const BAKE_AHEAD: [u64; 2] = [12, 2];

/// What [`crate::descriptor::host::HostHeap::texture_news`] said when the
/// pass before a bake last served all there was, plus one (0: it did not):
/// until something is new, the next bakes of the frame need no pass.
static BAKE_SERVED: AtomicU64 = AtomicU64::new(0);

/// The counts [`State::bring_bake_sources`] keeps, since the start: bake
/// draws; sources found; of them, already what title memory holds; slots
/// that showed another view; textures without a host copy yet; host
/// written textures published; sources whose memory is not mapped; host
/// copies that held other bytes; uploads that could not be made.
const BAKE_SOURCE_COUNTS: usize = 9;
static BAKE_SOURCES: [AtomicU64; BAKE_SOURCE_COUNTS] = [const { AtomicU64::new(0) }; BAKE_SOURCE_COUNTS];

/// The records of its decorations a bake reads ([`State::bake_sources`]),
/// from the words of a constant buffer of its: the first and the end record
/// at byte 0x78, if they make a range of at most 256 records.
fn bake_record_range(constants: &[u32]) -> Option<(u32, u32)> {
    const RANGE_AT: usize = 0x78 / 4;
    const MOST_RECORDS: u32 = 256;
    match constants.get(RANGE_AT..RANGE_AT + 2) {
        Some(&[first, end]) if end > first && end - first <= MOST_RECORDS => Some((first, end)),
        _ => None,
    }
}

/// The slot numbers among `words` (each once, in the order they come: the
/// constants' first, at most 1,024): those not 0 that `names_texture` says
/// hold a texture view.
fn bake_candidates(words: Vec<u32>, names_texture: impl Fn(u32) -> bool) -> Vec<u32> {
    const MOST_SOURCES: usize = 1024;
    let mut seen = std::collections::HashSet::new();
    words
        .into_iter()
        .filter(|&w| w != 0 && seen.insert(w) && names_texture(w))
        .take(MOST_SOURCES)
        .collect()
}

/// Says why a bake's source could not be brought up to date (the first
/// 64 times): the bake reads it as it stands.
fn bake_source_failed(index: u32, view: &View, why: &str) {
    static SAID: AtomicU64 = AtomicU64::new(0);
    if SAID.fetch_add(1, Ordering::Relaxed) < 64 {
        let text: String = format!("{view:?}").chars().take(200).collect();
        tracing::warn!(slot = index, frame = crate::frame::current(), "a decoration bake's source was not brought up to date: {why}; {text}");
    }
}

/// Adds one bake's counts to [`BAKE_SOURCES`] and says them: every bake
/// that found a source not up to date (the first 256), and the totals at
/// bakes 1, 2, 4, 8 ...
fn note_bake_sources(frame: u64, n: [u64; BAKE_SOURCE_COUNTS]) {
    static SAID: AtomicU64 = AtomicU64::new(0);
    let all: Vec<u64> = BAKE_SOURCES
        .iter()
        .zip(n)
        .map(|(total, one)| total.fetch_add(one, Ordering::Relaxed) + one)
        .collect();
    let stale = n[3] + n[4] + n[7] + n[5];
    if stale > 0 && SAID.fetch_add(1, Ordering::Relaxed) < 256 {
        tracing::info!(
            frame,
            sources = n[1],
            current = n[2],
            showed_another_view = n[3],
            no_host_copy = n[4],
            other_bytes = n[7],
            host_written_published = n[5],
            not_mapped = n[6],
            failed = n[8],
            "a decoration bake's sources were not what title memory holds: brought up to date before the bake"
        );
    }
    if all[0].is_power_of_two() {
        tracing::info!(
            bakes = all[0],
            sources = all[1],
            current = all[2],
            showed_another_view = all[3],
            no_host_copy = all[4],
            other_bytes = all[7],
            host_written_published = all[5],
            not_mapped = all[6],
            failed = all[8],
            "decoration bakes' sources, since the start"
        );
    }
}

/// Free-threaded wrapper around a reusable upload-only [`HostList`] protected
/// by [`BAKE_UPLOAD`]. D3D12 command allocators, lists, and retained COM
/// resources are free-threaded when externally synchronized.
struct BakeList(HostList);
// SAFETY: accessed exclusively under `BAKE_UPLOAD`'s mutex.
unsafe impl Send for BakeList {}

/// Serializes synchronous one-shot ped/decoration bake uploads across
/// concurrent `VICTORY_THIN=1` recording threads and owns the reusable
/// upload-only host command list.
static BAKE_UPLOAD: std::sync::Mutex<Option<BakeList>> = std::sync::Mutex::new(None);
/// Active synchronous bake count so the background `victory-heap-textures`
/// worker yields immediately during one-shot decoration bakes.
static BAKE_IN_FLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct BakeActiveGuard;
impl BakeActiveGuard {
    fn enter() -> Self {
        BAKE_IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
        Self
    }
}
impl Drop for BakeActiveGuard {
    fn drop(&mut self) {
        BAKE_IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Closed upload-only texture lists recorded by the background
/// `victory-heap-textures` worker, prepended into the next host GPU submission
/// in `Host::execute_parts` with zero extra fence or queue stall.
struct PendingTexLists(Vec<crate::list::Detached>);
// SAFETY: each `Detached` list is closed and unshared until `victory-submit`
// drains it into `execute_parts`.
unsafe impl Send for PendingTexLists {}

static PENDING_TEX_LISTS: std::sync::Mutex<PendingTexLists> =
    std::sync::Mutex::new(PendingTexLists(Vec::new()));
static PENDING_TEX_LIST_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// State shared with the dedicated background `victory-heap-textures` worker.
struct AsyncTexWake {
    heap: usize,
    gpu: u64,
    seq: u64,
}

static ASYNC_TEX_STATE: (std::sync::Mutex<AsyncTexWake>, std::sync::Condvar) = (
    std::sync::Mutex::new(AsyncTexWake { heap: 0, gpu: 0, seq: 0 }),
    std::sync::Condvar::new(),
);

/// Whether non-bake `heap_textures` passes run on the dedicated background
/// `victory-heap-textures` worker instead of blocking a `victory-list` thread
/// (`VICTORY_ASYNC_HEAP_TEXTURES`, on unless `0`; disabled in unit tests).
fn async_heap_textures() -> bool {
    #[cfg(test)]
    {
        false
    }
    #[cfg(not(test))]
    {
        crate::toggled!("VICTORY_ASYNC_HEAP_TEXTURES") && crate::host::host().is_some()
    }
}

/// Drains closed background texture upload lists queued for the next host
/// submission (`Host::execute_parts`). Lock-free when empty.
pub(crate) fn take_pending_texture_lists() -> Vec<crate::list::Detached> {
    if PENDING_TEX_LIST_COUNT.load(Ordering::Acquire) == 0 {
        return Vec::new();
    }
    let taken = {
        let mut q = PENDING_TEX_LISTS.lock().unwrap_or_else(|e| e.into_inner());
        let lists = std::mem::take(&mut q.0);
        PENDING_TEX_LIST_COUNT.store(0, Ordering::Release);
        lists
    };
    if !taken.is_empty() {
        ASYNC_TEX_STATE.1.notify_one();
    }
    taken
}

/// Wakes (and lazily spawns) the background `victory-heap-textures` worker for
/// view heap `heap` identified by its strides GPU address `gpu`.
fn wake_async_heap_textures(heap: usize, gpu: u64) {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let spawned = std::thread::Builder::new().name("victory-heap-textures".to_owned()).spawn(|| {
            crate::cores::keep_off_the_frames_cores("victory-heap-textures");
            // Keep background bindless texture uploads below `victory-list-*`
            // so frame command-list translation bursts never wait behind them
            // while still saturating spare CCD1 capacity during marina load.
            // SAFETY: our own thread.
            unsafe {
                windows_sys::Win32::System::Threading::SetThreadPriority(
                    windows_sys::Win32::System::Threading::GetCurrentThread(),
                    windows_sys::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL,
                );
            }
            async_heap_textures_loop();
        });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "could not start victory-heap-textures worker");
        } else {
            tracing::info!("background bindless texture worker started (VICTORY_ASYNC_HEAP_TEXTURES=1)");
        }
    });
    let mut state = ASYNC_TEX_STATE.0.lock().unwrap_or_else(|e| e.into_inner());
    state.heap = heap;
    state.gpu = gpu;
    state.seq = state.seq.wrapping_add(1);
    drop(state);
    ASYNC_TEX_STATE.1.notify_one();
}

fn async_heap_textures_loop() {
    let mut last_seq = 0u64;
    let mut tex_list: Option<HostList> = None;
    let mut burst_more = false;
    let mut priority_boosted = false;
    loop {
        if burst_more != priority_boosted {
            priority_boosted = burst_more;
            let prio = if priority_boosted {
                windows_sys::Win32::System::Threading::THREAD_PRIORITY_NORMAL
            } else {
                windows_sys::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL
            };
            // SAFETY: setting our own background worker thread priority.
            unsafe {
                windows_sys::Win32::System::Threading::SetThreadPriority(
                    windows_sys::Win32::System::Threading::GetCurrentThread(),
                    prio,
                );
            }
        }
        let (heap_at, gpu) = {
            let mut state = ASYNC_TEX_STATE.0.lock().unwrap_or_else(|e| e.into_inner());
            if !burst_more {
                while state.seq == last_seq {
                    state = ASYNC_TEX_STATE.1.wait(state).unwrap_or_else(|e| e.into_inner());
                }
            }
            last_seq = state.seq;
            (state.heap, state.gpu)
        };
        if heap_at == 0 {
            burst_more = false;
            continue;
        }
        if BAKE_IN_FLIGHT.load(Ordering::Acquire) > 0 {
            burst_more = false;
            std::thread::sleep(std::time::Duration::from_millis(1));
            continue;
        }
        let pending = PENDING_TEX_LIST_COUNT.load(Ordering::Acquire);
        let ahead_only = pending >= 16;
        if ahead_only && !crate::texture::ahead::on() {
            // Wait for `victory-submit` to drain queued fallback texture lists
            // before recording more so staging memory stays bounded.
            let state = ASYNC_TEX_STATE.0.lock().unwrap_or_else(|e| e.into_inner());
            let _ = ASYNC_TEX_STATE.1.wait_timeout(state, std::time::Duration::from_millis(4));
            continue;
        }
        if tex_list.is_none() {
            tex_list = crate::list::fresh_list();
        }
        let Some(list) = tex_list.as_ref() else {
            burst_more = false;
            continue;
        };
        let (served, catchup_more) = crate::descriptor::with_heap(heap_at, |heap| {
            let Some(host) = heap.host().filter(|h| h.strides_gpu() == Some(gpu)) else {
                return (true, false);
            };
            run_heap_textures(list, heap, host, None, true, ahead_only)
        })
        .unwrap_or((true, false));
        if list.has_recorded_work() {
            let ready = tex_list.take().expect("checked above");
            ready.close();
            let mut q = PENDING_TEX_LISTS.lock().unwrap_or_else(|e| e.into_inner());
            q.0.push(crate::list::Detached::from_host(ready));
            PENDING_TEX_LIST_COUNT.store(q.0.len(), Ordering::Release);
        }
        if ahead_only && !catchup_more {
            burst_more = false;
            let state = ASYNC_TEX_STATE.0.lock().unwrap_or_else(|e| e.into_inner());
            let _ = ASYNC_TEX_STATE.1.wait_timeout(state, std::time::Duration::from_millis(4));
            continue;
        }
        burst_more = !served && catchup_more;
    }
}

/// Pending descriptor publications for a synchronous bake upload pass: slots
/// stay on `neutral()` (or their previous compatible view) until the dedicated
/// upload list has finished executing on the host GPU.
struct BakeSync {
    publish: Vec<(u32, u64, u64)>,
    keep: Vec<std::sync::Arc<crate::resource::HostTexture>>,
}

/// The pixel shaders of the title's decoration bake (the title:
/// `PS_BakeDecorations_*`), by the first 16 hex digits of their hash as the
/// frame listings print it. They draw into a 256x256 corner of 2048x2048
/// targets and name no texture in a table.
pub(crate) const BAKE_PIXEL_SHADERS: [&str; 7] = [
    "c0a7fe77b1862e10",
    "0d1575a396dfe513",
    "b7cfd8dda91ebb6b",
    "280967ad158cee0b",
    "fa455c8a3c32577b",
    "d126bcae5d5d8d26",
    "fcee612943c008e0",
];

/// Geometry stages shared by every ped texture compositor / decoration bake
/// permutation (`vertex 089d6271be6650ef` fullscreen-triangle ped baker and
/// `mesh d4111a6e6ea49d91` decoration projection mesh), catching pixel-shader
/// permutations beyond `BAKE_PIXEL_SHADERS`.
const BAKE_GEOMETRY_SHADERS: [&str; 2] = ["089d6271be6650ef", "d4111a6e6ea49d91"];

/// Whether `shader` is a program of the title's decoration bake.
pub(crate) fn bake_shader(shader: &crate::pipeline::Shader) -> bool {
    let h = shader.hash.as_str();
    BAKE_PIXEL_SHADERS.contains(&h) || BAKE_GEOMETRY_SHADERS.contains(&h)
}

/// Whether a draw with the title pipeline `pipeline` bound gets the pass of
/// its own ahead of a bake ([`State::early_textures`]) by its programs:
/// written-down lists (`crate::list::thin`) translate such draws at the
/// title's call. The bakes [`State::is_bake_draw`] finds by their targets
/// alone are not known at the bind.
pub(crate) fn bake_pipeline(pipeline: This) -> bool {
    early_budgets().1 > 0 && crate::pipeline::shaders_any(pipeline, bake_shader)
}

/// Since the start: early runs of the texture pass, and those of them
/// made for a bake draw.
pub(crate) static EARLY_TEXTURE_PASSES: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// A run of indirect records clamped in one pass ([`windows`]): the host
/// copy they came from (its number), their kind and stride, the offset of
/// the first in that copy, how many, and the list's scratch buffer that
/// holds them clamped, record `i` at `i * step`.
#[derive(Clone)]
struct Window {
    copy: u64,
    kind: u32,
    stride: u32,
    /// How far apart the records are in the copy, and in the scratch
    /// buffer: what the title walks them by ([`windows`]).
    step: u32,
    base: u64,
    records: u32,
    scratch: ID3D12Resource,
}

/// The most records clamped in one pass ([`windows`]).
const WINDOW_MOST: u64 = 64;

/// Whether indirect draws that read record after record of one argument
/// buffer are clamped a window at a time (`VICTORY_INDIRECT_WINDOW=1`; off
/// by default).
///
/// The title issues its mesh draws one record per call, each from the next
/// slot of the same argument buffer: 3,460 a frame in gameplay, and before
/// each our clamp ran as a compute dispatch of its own between two waits,
/// so the card went from drawing to compute and back for every record. In
/// the timing run of the lit scene (run 79) a shadow draw of next to
/// nothing cost 14-16 microseconds, 4,126 records a frame.
///
/// With the switch, when a draw asks for a record a short step after the
/// one drawn before, the clamp takes that record and the ones that step
/// apart after it (16, then twice as many each time, [`WINDOW_MOST`] at
/// most, never past the buffer) into
/// the list's scratch buffer in one pass, and the draws that follow read
/// their record there with no pass of ours and no barrier (the scratch
/// buffer stays readable as arguments until the next clamp), until one of
/// these: a compute
/// dispatch, a direct draw, an indirect call with a count buffer or more
/// than one record, a draw whose shaders can store to buffers, a record
/// outside the window, another host list.
///
/// The step is the one the title is seen to take, not the stride its
/// command signature names: it draws one record a call, for which the
/// stride means nothing, and the title names 12 bytes (the three
/// words of a mesh dispatch) for records it keeps 32 bytes apart (2,173 of
/// a frame's 3,349 mesh records in run 87's listed frame; 283 are 16
/// apart, which ends a window). Walked by the named stride the window
/// never opened: run 87, with the switch, still clamped 5,068 records a
/// frame one at a time.
///
/// What it costs the guard against garbage records: nothing against a
/// hang (every record is bounded as before and charged to the list's
/// budget as before), but the budget is charged when a window is clamped,
/// so also for records of the window's tail that are never drawn. Those
/// hold garbage in this title (slots of all ones: run 93 spent lists'
/// budgets on them and emptied the draws after), so in a window a record
/// that asks for more than can run is left empty and charges nothing
/// (`crate::indirect::bound_ahead`); a tail record that looks real is
/// charged what it asks, a few thousand of 2^27. And arguments the title's CPU side changes are seen as
/// before, at the next submission.
fn windows() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_INDIRECT_WINDOW").is_some_and(|v| v == "1"))
}

/// Whether indirect executions of one record are clamped in batches
/// (`crate::indirect::batch`; `VICTORY_INDIRECT_BATCH=0`: each on its own,
/// or in windows ([`windows`])).
///
/// A frame of gameplay has 4,809 indirect executions (a capture: 3,523 mesh
/// draws, 948 dispatches, 338 draws), and with the windows still 2,355
/// clamps: each a dispatch between two full waits, with the scratch buffer
/// moved twice. The replayed frame's 84.6 ms are 75.3 ms with the clamps in
/// 133 passes, and 77.7 ms in the 980 of this.
///
/// A batch is opened by the first execution after a point where arguments
/// may have changed, and all executions up to the next such point read
/// theirs from it, each exactly the record it asks for (windows guess which
/// are next, and clamp what they do not know). Arguments in buffers change
/// by dispatches and by draws whose shaders store to buffers; those end the
/// batch, so the record an execution reads is clamped after all that was
/// recorded before it, and the pass waits for all of it, exactly as the
/// clamp of its own did. Between two executions of a batch is no wait of
/// ours: there is nothing between them to wait for but draws that store to
/// no buffer.
///
/// `VICTORY_INDIRECT_BATCH=2`: a dispatch does not end the batch before the
/// title waits for it (a barrier, or a pipeline sync) or draws: what a
/// dispatch writes is not there for a later command without a wait, and
/// dispatches the title runs side by side (its tile classes, up to 92 at a
/// time) are not held up by waits of ours. Off: whether the title has ways
/// to wait that do not pass through its lists' methods is not known.
///
/// `VICTORY_INDIRECT_BATCH=3`: as 2, but neither the title's waits nor its
/// draws end the batch: an execution whose record lies in a range shaders
/// were declared to write since the pass ([`HostList::batch_written`])
/// opens a new one. After a shader that stores by address (it may write
/// anywhere) the batch ends as with 2.
pub(crate) fn batches() -> u8 {
    static ON: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_INDIRECT_BATCH").as_deref() {
        Ok("0") => 0,
        Ok("2") => 2,
        Ok("3") => 3,
        _ => 1,
    })
}

/// Whether a full wait (a title barrier on buffers, a pipeline sync or
/// barrier group, the wait before a clamp or a batch of clamps) is left out
/// when nothing that writes was recorded in the list since the last one
/// (`VICTORY_QUIET_WAITS=1`; off by default).
///
/// Every barrier group and clamp pass is a wait for every earlier shader
/// write, where the card drains its work. The title waits after each of its compute
/// passes, often two or three times in a row with nothing between, and a
/// batch opened after a title wait waits again. What writes: dispatches,
/// draws whose shaders store to buffers or textures, copies, clears and
/// resolves. Draws that only write render targets and depth are not
/// waited for by these (their textures move state at use). The clamps
/// write only their scratch buffers, which move state before the draws
/// read them, and the budget, by atomics; the ambient light brings its own
/// waits. The first wait in each host list is always kept.
pub(crate) fn quiet_waits() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_QUIET_WAITS").is_some_and(|v| v == "1"))
}

/// The records clamped by the pass opened last ([`batches`]).
struct Batch {
    table: crate::indirect::batch::Table,
    scratch: ID3D12Resource,
    /// Dispatches since, which may have written arguments
    /// (`VICTORY_INDIRECT_BATCH=2`).
    wrote: bool,
    /// A shader since that stores by address (`VICTORY_INDIRECT_BATCH=3`).
    anywhere: bool,
}

/// Per-stage thread-ns counters inside `draw::bind` / `execute_indirect` when
/// `VICTORY_PROF_REFRESH=1`:
/// 0=ei_lookup, 1=ei_batch_clamp, 2=bind_early_pso, 3=bind_tables, 4=bind_mem_roots, 5=ei_exec.
static DRAW_PROF: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// Sub-breakdown inside `bind_roots` when `VICTORY_PROF_TABLES=1`:
/// 0=mem_ready, 1=user_data, 2=heap_bufs, 3=root_srvs, 4=root_uavs,
/// 5=rsrv_find, 6=rsrv_raw, 7=rsrv_cbv.
static ROOTS_PROF: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

/// Sub-breakdown inside `tables_with_written` when `VICTORY_PROF_REFRESH=1`:
/// 0=check, 1=direct, 2=key_hit, 3=listed, 4=cbv_other, 5=flush_retire,
/// 6=stage_hit, 7=stage_cold, 8=rd_run, 9=tabled, 10=miss_prep.
static TABLES_PROF: [AtomicU64; 11] = [const { AtomicU64::new(0) }; 11];
/// Counts/f inside `tables_with_written`:
/// 0=direct, 1=fresh_hit, 2=fresh_miss, 3=fresh_slots, 4=list_hit, 5=list_cold, 6=rd_skip, 7=rd_run.
static TABLES_PROF_N: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

pub(crate) fn prof_line(frames: f64) {
    if crate::asked_for!("VICTORY_PROF_TABLES") {
        let p: Vec<f64> = DRAW_PROF
            .iter()
            .map(|a| a.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames)
            .collect();
        let r: Vec<f64> = ROOTS_PROF
            .iter()
            .map(|a| a.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames)
            .collect();
        tracing::info!(
            "draw_prof/f (thread-ms): ei_lookup={:.1} ei_batch={:.1} bind_early={:.1} bind_tables={:.1} bind_roots={:.1}[mem={:.1} ud={:.1} hb={:.1} rsrv={:.1}(find={:.1}/raw={:.1}/cbv={:.1}) ruav={:.1}] ei_exec={:.1}",
            p[0], p[1], p[2], p[3], p[4], r[0], r[1], r[2], r[3], r[5], r[6], r[7], r[4], p[5]
        );
        let t: Vec<f64> = TABLES_PROF
            .iter()
            .map(|a| a.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames)
            .collect();
        let n: Vec<f64> = TABLES_PROF_N
            .iter()
            .map(|a| a.swap(0, Ordering::Relaxed) as f64 / frames)
            .collect();
        let ck: Vec<f64> = crate::descriptor::host::LIST_COLD_KIND
            .iter()
            .map(|a| a.swap(0, Ordering::Relaxed) as f64 / frames)
            .collect();
        tracing::info!(
            "tables_prof/f (thread-ms): check={:.1} direct={:.1}({:.0}) key_hit={:.1}(hit={:.0}) prep={:.1} listed={:.1}[hit={:.1} cold={:.1} rd={:.1} tbl={:.1}](lhit={:.0}/lcold={:.0} ot={:.0}/ob={:.0}/pt={:.0}/pb={:.0} exact={:.0} ep_clr={:.2} ov_clr={:.2} rd_skip={:.0}/run={:.0}) cbv_other={:.1} flush={:.1} (miss={:.0} slots={:.0})",
            t[0], t[1], n[0], t[2], n[1], t[10], t[3], t[6], t[7], t[8], t[9], n[4], n[5], ck[0], ck[1], ck[2], ck[3], ck[6], ck[4], ck[5], n[6], n[7], t[4], t[5], n[2], n[3]
        );
    }
}

/// The host copies arguments were read from last: what a batch opens with,
/// as the executions after the first may read theirs from another one.
static ARGUMENT_COPIES: std::sync::Mutex<Vec<std::sync::Weak<crate::shadow::Shadow>>> = std::sync::Mutex::new(Vec::new());

/// [`ARGUMENT_COPIES`] that live, and `first` put in front of them.
fn argument_copies(first: &std::sync::Arc<crate::shadow::Shadow>) -> Vec<(u64, ID3D12Resource)> {
    let mut copies = ARGUMENT_COPIES.lock().unwrap_or_else(|e| e.into_inner());
    let live: Vec<_> = copies.iter().filter_map(std::sync::Weak::upgrade).filter(|s| s.id() != first.id()).collect();
    *copies = std::iter::once(first)
        .chain(&live)
        .take(crate::indirect::batch::SOURCES)
        .map(std::sync::Arc::downgrade)
        .collect();
    live.iter().map(|s| (s.id(), s.buffer.clone())).collect()
}

/// Per-parameter root binding cache (up to 64 D3D12 root parameters per
/// graphics/compute root signature), invalidated in O(1) via bitmasks when the
/// root signature or descriptor heaps change.
struct RootCache([[u64; 64]; 2]);

impl Default for RootCache {
    fn default() -> Self {
        Self([[0; 64]; 2])
    }
}

/// What one title list has set, and what its host list was last given.
#[derive(Default)]
pub(crate) struct State {
    pipeline: usize,
    /// `OMSetSampleMaskX`'s mask when it leaves samples out (`None`: all).
    sample_mask: Option<u64>,
    /// View heap, sampler heap.
    heaps: [usize; 2],
    graphics: Vec<Root>,
    compute: Vec<Root>,
    vertex: [VertexView; 32],
    index: IndexView,
    /// Bound render target and depth resources, for their host states.
    targets: Vec<usize>,
    depth: usize,
    /// The host state the bound depth view needs ([`depth_state`]).
    depth_state: u32,
    /// Whether `targets` have already been transitioned to `RENDER_TARGET`
    /// since the last `set_targets`, `synced`, or `reset`.
    targets_synced: bool,
    /// Last host state transitioned for `depth` (0 when invalidated).
    last_depth_state: u32,
    /// Precomputed structural bake-target check (`depth == 0`, 4+ targets,
    /// square `>= 512x512` first target), updated in `set_targets`.
    targets_square_mrt4: bool,
    /// The title's primitive topology (the host's may differ).
    topology: u32,
    /// Whether the title has supplied a topology to restore after internal work.
    topology_set: bool,
    host_targets: Option<BoundTargets>,
    /// Smallest effective `(width, height)` across the bound render target and
    /// depth views (`None` when none is bound), for clamping host scissors.
    target_bounds: Option<(i32, i32)>,
    viewports: Vec<D3D12_VIEWPORT>,
    scissors: Vec<RECT>,
    /// Scissor rectangles last sent to the host list.
    host_scissors: Vec<RECT>,
    blend: Option<[f32; 4]>,
    stencil: Option<u32>,
    depth_bounds: Option<[f32; 2]>,
    /// The indirect records clamped last, if later draws may still read
    /// them ([`windows`]).
    window: Option<Window>,
    /// `HostList::reset_gen` that [`Self::window`] belongs to, replacing
    /// per-indirect `list.first_use(WINDOW_USE)` mutex+hash lookups.
    window_list_gen: u64,
    /// The records clamped in a batch, if later executions may still read
    /// them ([`batches`]).
    batch: Option<Batch>,
    /// `HostList::reset_gen` that [`Self::batch`] belongs to.
    batch_list_gen: u64,
    /// `HostList::reset_gen` that [`Self::quiet`] belongs to.
    quiet_list_gen: u64,
    /// Per-recording cache `(reset_gen, heaps, gpu)` for [`Self::heap_buffers`]
    /// and [`Self::heap_strides`], skipping `list.first_use()` mutex+hash on
    /// every subsequent draw/dispatch/indirect in the same recording.
    heap_buffers_ready: (u64, [usize; 2], u64),
    heap_strides_ready: (u64, [usize; 2], u64),
    /// Nothing that writes through shaders, copies or clears was recorded
    /// in this host list since its last full wait ([`quiet_waits`]).
    quiet: bool,
    /// Whether graphics-stage shader writes or copies have happened since the
    /// last full wait (narrows Enhanced Barrier `SyncBefore` to
    /// `COMPUTE_SHADING | COPY` after compute-only UAV writes).
    gfx_dirty: bool,
    /// Buffer raw pointers already synchronized by per-buffer Enhanced Barriers
    /// since the last shader write or copy on this list.
    uav_synced: Vec<usize>,
    /// The user data bound last, of the last stage that has some (for the
    /// report of a removed device, `crate::host::indirects`).
    #[cfg(feature = "diagnostics")]
    user: Vec<u32>,
    /// The tables the last bind made afresh for a program the stand-in for
    /// the indirect light follows (`crate::ambient`): root parameter, bytes
    /// into the view heap.
    ambient_tables: Vec<(u8, u32)>,
    /// What the host list has: pipeline, root signature, heaps, IA/RS/OM state.
    host_pipeline: usize,
    /// Graphics, compute.
    host_roots: [usize; 2],
    /// Cached per-parameter root descriptor GPU VAs and descriptor table GPU
    /// handles bound under the current `host_roots`, gated by bitmasks so
    /// invalidation on root-signature or heap changes costs one integer write.
    host_root_va: RootCache,
    host_root_va_mask: [u64; 2],
    host_root_table: RootCache,
    host_root_table_mask: [u64; 2],
    host_heaps: [usize; 2],
    host_heaps_set: bool,
    host_topology: Option<u32>,
    host_vertex: [(u64, u32, u32); 32],
    host_vertex_mask: u32,
    host_index: Option<(u64, u32, i32)>,
    host_viewports_set: bool,
    host_scissors_set: bool,
    host_blend_set: bool,
    host_stencil_set: bool,
    host_depth_bounds_set: bool,
    /// The host list's [`HostList::rests`] when this state last bound: a
    /// rest pipeline since replaced the pipeline and graphics root
    /// signature it bound (`crate::mesh_rest`).
    host_rests: u64,
    /// Tables made afresh in this list: (table, slot count, contents) → first
    /// dynamic slot.
    fresh_tables: std::collections::HashMap<(u64, u32, u64), FreshTable, std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    /// The dynamic slots the list holds: title heap, host heap id, first,
    /// count; given back when the list has run, is reset or released.
    dynamic: Vec<(usize, u64, u32, u32)>,
    /// Active per-list 256-slot bump slab of dynamic descriptor slots:
    /// `(title_heap, host_heap_id, next_slot, remaining_slots)`. Eliminates
    /// per-draw locking on `HostHeap::next` across concurrent `victory-thin`
    /// worker threads and coalesces contiguous ranges for release.
    dynamic_slab: Option<(usize, u64, u32, u32)>,
    /// Root SRVs bound as one-view tables in this list: (title heap, title
    /// address; 0 for none) → dynamic slot, and the host copy the slot
    /// shows: later draws of the list bring that one up to date, whatever
    /// copy the address would find by then (`shadow.rs` `tails`).
    root_srv_slots: std::collections::HashMap<
        (usize, u64),
        RootSlot,
        std::hash::BuildHasherDefault<crate::host::AddressHash>,
    >,
    /// Per-list readiness cache for cross-list persistent shared root SRV slots
    /// (`HostHeap::with_shared_root_srv`): `(title_heap, addr | biased<<63) -> (slot, write_epoch)`.
    shared_root_ready: std::collections::HashMap<
        (usize, u64),
        (u32, u64),
        std::hash::BuildHasherDefault<crate::host::AddressHash>,
    >,
    /// Host PSO raw pointers already bound and kept on this list since the last
    /// `reset()` / `list::cut`, keyed by `bound_psos_gen == list.reset_gen()`,
    /// eliding repeat `HostList::bind_pipeline` mutex acquisitions.
    bound_psos: std::collections::HashSet<
        usize,
        std::hash::BuildHasherDefault<crate::host::AddressHash>,
    >,
    bound_psos_gen: u64,
    /// Root UAVs bound as one-view tables in this list, likewise.
    root_uav_slots: std::collections::HashMap<
        (usize, u64),
        RootSlot,
        std::hash::BuildHasherDefault<crate::host::AddressHash>,
    >,
    /// Aligned direct root CBV/SRV bindings already refreshed on this list:
    /// `(address, srv) -> (gpu, write_epoch)`.
    root_view_cache: std::collections::HashMap<
        (u64, bool),
        (u64, u64),
        std::hash::BuildHasherDefault<crate::host::AddressHash>,
    >,
    /// Cached `(self.heaps[0], Heap, HostHeap)` for the currently bound view
    /// heap, avoiding repeated `descriptor::heap()` + `OnceLock::get()` lookups
    /// on every root SRV/UAV binding across ~25K calls/frame.
    bound_view_heap: Option<(
        usize,
        &'static crate::descriptor::Heap,
        &'static crate::descriptor::host::HostHeap,
    )>,
    /// The list ran and its dynamic slots were given back.
    tables_gone: bool,
    /// This recording, for [`crate::descriptor::host::HostHeap::make_listed`]
    /// (0: it has none yet).
    recording: u64,
    /// Calls to `SetGraphicsRootSignature` / `SetComputeRootSignature` on the host list (tests).
    #[cfg(test)]
    pub(crate) root_binds: [u64; 2],
    /// `VICTORY_BARRIER_STATS`: the title's waits and dispatches in this list.
    pub(crate) bar: crate::barstat::Track,
}

impl Drop for State {
    fn drop(&mut self) {
        self.trim_dynamic_slab();
        crate::descriptor::release_dynamic_batch(&self.dynamic, true);
    }
}

/// Thread-local unused dynamic descriptor bump slab carried across consecutive
/// lists on the same `victory-list` thin worker so small lists allocate slots
/// lock-free and keep `PENDING_TABLE_COPIES` contiguous without locking
/// `HostHeap::next` on every list start and close.
#[cfg(not(test))]
struct TlsDynamicSlab(Option<(usize, u64, u32, u32)>);

#[cfg(not(test))]
impl TlsDynamicSlab {
    fn release(&mut self) {
        if let Some((heap, id, next, rem)) = self.0.take()
            && rem > 0
        {
            crate::descriptor::release_dynamic(heap, id, next, rem, false);
        }
    }
}

#[cfg(not(test))]
impl Drop for TlsDynamicSlab {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(not(test))]
thread_local! {
    static TLS_DYNAMIC_SLAB: std::cell::RefCell<TlsDynamicSlab> =
        const { std::cell::RefCell::new(TlsDynamicSlab(None)) };
}

impl State {
    #[inline]
    fn current_view_heap(
        &mut self,
    ) -> Option<(&'static crate::descriptor::Heap, &'static crate::descriptor::host::HostHeap)> {
        let h = self.heaps[0];
        if h == 0 {
            return None;
        }
        if let Some((addr, heap, host)) = self.bound_view_heap
            && addr == h
        {
            return Some((heap, host));
        }
        let heap = crate::descriptor::heap(h as This);
        let host = heap.host()?;
        self.bound_view_heap = Some((h, heap, host));
        Some((heap, host))
    }

    /// Appends `(heap, id, first, n)` to `self.dynamic`, coalescing contiguous
    /// ranges from the same host heap so `release_dynamic_batch` touches far
    /// fewer entries.
    #[inline]
    fn push_dynamic(&mut self, heap: usize, id: u64, first: u32, n: u32) {
        if let Some(last) = self.dynamic.last_mut()
            && last.0 == heap
            && last.1 == id
            && last.2 + last.3 == first
        {
            last.3 += n;
        } else {
            self.dynamic.push((heap, id, first, n));
        }
    }

    /// Carves `n` contiguous dynamic slots from the worker's thread-local
    /// 1024-slot bump slab (on thin workers) or the per-list 512-slot bump
    /// slab, falling back to exact `n` if the heap is tight. Caller owns
    /// returning `(first, n)` via [`State::push_dynamic`].
    fn alloc_dynamic_raw(
        &mut self,
        heap_key: usize,
        host: &crate::descriptor::host::HostHeap,
        n: u32,
    ) -> Option<u32> {
        let id = host.id();
        #[cfg(not(test))]
        if crate::descriptor::host::defer_table_batch_active() {
            const TLS_SLAB: u32 = 1024;
            let got = TLS_DYNAMIC_SLAB.with(|cell| {
                let mut slab = cell.borrow_mut();
                if let Some((h, hid, next, rem)) = &mut slab.0
                    && *h == heap_key
                    && *hid == id
                    && *rem >= n
                {
                    let first = *next;
                    *next += n;
                    *rem -= n;
                    return Some(first);
                }
                if n < TLS_SLAB {
                    slab.release();
                    if let Some(base) = host.dynamic(TLS_SLAB) {
                        slab.0 = Some((heap_key, id, base + n, TLS_SLAB - n));
                        return Some(base);
                    }
                }
                None
            });
            if got.is_some() {
                return got;
            }
            return host.dynamic(n).or_else(|| {
                TLS_DYNAMIC_SLAB.with(|cell| cell.borrow_mut().release());
                host.prune_shared_root_srvs(crate::frame::current(), true);
                host.dynamic(n).or_else(|| {
                    crate::host::settle_for_fence();
                    host.prune_shared_root_srvs(crate::frame::current(), true);
                    host.dynamic(n)
                })
            });
        }
        const SLAB: u32 = 512;
        if let Some((h, hid, next, rem)) = &mut self.dynamic_slab
            && *h == heap_key
            && *hid == id
            && *rem >= n
        {
            let first = *next;
            *next += n;
            *rem -= n;
            return Some(first);
        }
        if !self.dynamic.is_empty() && n < SLAB {
            self.trim_dynamic_slab();
            if let Some(base) = host.dynamic(SLAB) {
                self.dynamic_slab = Some((heap_key, id, base + n, SLAB - n));
                return Some(base);
            }
        }
        host.dynamic(n).or_else(|| {
            host.prune_shared_root_srvs(crate::frame::current(), true);
            host.dynamic(n).or_else(|| {
                crate::host::settle_for_fence();
                host.prune_shared_root_srvs(crate::frame::current(), true);
                host.dynamic(n)
            })
        })
    }

    /// Allocates `n` contiguous dynamic slots and tracks them in `self.dynamic`.
    fn alloc_dynamic(
        &mut self,
        heap_key: usize,
        host: &crate::descriptor::host::HostHeap,
        n: u32,
    ) -> Option<u32> {
        let first = self.alloc_dynamic_raw(heap_key, host, n)?;
        self.push_dynamic(heap_key, host.id(), first, n);
        Some(first)
    }

    /// Returns any unused tail of the active dynamic descriptor slab back to
    /// its host heap immediately (no resources were ever written to the tail).
    pub(crate) fn trim_dynamic_slab(&mut self) {
        if let Some((heap, id, next, rem)) = self.dynamic_slab.take()
            && rem > 0
        {
            crate::descriptor::release_dynamic(heap, id, next, rem, false);
        }
    }

    /// Gives back only dynamic slots once this detached list's host fence
    /// has completed. Leave backing state to the original cleanup point.
    pub(crate) fn release_landed_slots(&mut self) {
        self.trim_dynamic_slab();
        if !self.tables_gone {
            self.release_dynamic_slots();
        }
    }

    fn release_dynamic_slots(&mut self) {
        crate::descriptor::release_dynamic_batch(&self.dynamic, true);
        self.dynamic.clear();
    }

    /// The list's submission has run (submissions are waited for): the
    /// dynamic slots its tables were made in are given back, not kept
    /// until the title resets the list. A frame of the opening cutscene
    /// asks for 12,500 tables; held until the resets they ran the 131,072
    /// slots out, and up to 4,900 draws a frame went without their tables.
    /// shortcut: a list the title runs a second time without a reset then
    /// reads slots others may have taken (logged once).
    pub(crate) fn tables_done(&mut self, retire_resources: bool) {
        let mut ranges = Vec::new();
        self.take_tables(&mut ranges, retire_resources);
        if !ranges.is_empty() {
            crate::descriptor::release_dynamic_batch(&ranges, retire_resources);
        }
    }

    /// Drains this list's dynamic descriptor ranges into `out` and releases any
    /// shared table references so a relay wave can coalesce adjacent ranges
    /// across all completed lists before calling `release_dynamic_batch` once.
    pub(crate) fn take_tables(
        &mut self,
        out: &mut Vec<(usize, u64, u32, u32)>,
        _retire_resources: bool,
    ) {
        self.trim_dynamic_slab();
        if self.tables_gone && self.dynamic.is_empty() {
            return;
        }
        if self.tables_gone {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!("a list ran again after its descriptor tables were given back"));
        }
        out.append(&mut self.dynamic);
        self.fresh_tables.clear();
        self.recording = 0;
        self.root_srv_slots.clear();
        self.shared_root_ready.clear();
        self.root_uav_slots.clear();
        self.root_view_cache.clear();
        self.tables_gone = true;
    }
}

/// Draws recorded on the host GPU since the last frame line.
static DRAWN: AtomicU64 = AtomicU64::new(0);

/// Draws run on the host so far.
pub(crate) fn drawn() -> u64 {
    DRAWN.load(Ordering::Relaxed)
}

/// The draws traced since the last present (diagnostics builds, with
/// debug logging for this module): logged when the frame comes out black.
#[cfg(feature = "diagnostics")]
static FRAME: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The draws traced since the last call.
#[cfg(feature = "diagnostics")]
pub(crate) fn take_frame() -> Vec<String> {
    std::mem::take(&mut *FRAME.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Draws, mesh dispatches and dispatches recorded but not run on the host
/// (no host pipeline) since the last call.
pub(crate) fn take_dropped() -> u64 {
    let all = DROPPED.load(Ordering::Relaxed);
    all.saturating_sub(DROPPED_TAKEN.swap(all, Ordering::Relaxed))
}
/// A root SRV/UAV's dynamic slot in a list, the host copy it shows, and the
/// list write epochs at which it was already refreshed / declared for writes.
struct RootSlot {
    index: u32,
    shadow: Option<std::sync::Arc<crate::shadow::Shadow>>,
    ready_epoch: u64,
    uav_written_epoch: u64,
}

/// Buffer views of the heap whose slot showed another host buffer than
/// the copy the pass brought up to date for them, since the start
/// (diagnostics; for the memory line).
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_VIEWS_ELSEWHERE: AtomicU64 = AtomicU64::new(0);
/// Passes over the view heap's buffer views for shaders that pick them by
/// index ([`State::heap_buffers`]), and the microseconds they took.
pub(crate) static HEAP_BUFFER_PASSES: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_BUFFER_MICROS: AtomicU64 = AtomicU64::new(0);
/// Of the passes, nanoseconds since the last frame line: looking at slots,
/// the spans and refreshes of their copies, the texture side.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_SPLIT: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Passes after which every buffer slot of the heap was looked at again
/// (`VICTORY_HEAP_ROUND`, default 128; written/removed slots are always caught
/// immediately on the next pass via `HostHeap::buffer_changes`).
const HEAP_ROUND: u64 = 128;

fn heap_round() -> u64 {
    static ROUND: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *ROUND.get_or_init(|| {
        std::env::var("VICTORY_HEAP_ROUND")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(HEAP_ROUND)
            .clamp(8, 1024)
    })
}

/// Aggregated span for one host `Shadow` across all active bindless heap slots
/// in [`BufferSweep`], maintained incrementally so `heap_buffer_pass` skips
/// re-hashing all ~94K slots every frame.
struct ShadowSpan {
    shadow: std::sync::Arc<crate::shadow::Shadow>,
    from: u64,
    to: u64,
    count: u32,
}

/// The host copy and range the buffer view of each of a heap's slots reads
/// ([`State::heap_buffers`]), by slot.
struct HeapRanges<T> {
    /// Index into `dense` per slot (`u32::MAX` = empty).
    index: Vec<u32>,
    /// Tightly packed `(slot, (T, from, to))` for active slots only.
    dense: Vec<(u32, (T, u64, u64))>,
}

impl<T> Default for HeapRanges<T> {
    fn default() -> Self {
        Self { index: Vec::new(), dense: Vec::new() }
    }
}

/// Descriptor-derived references belong to the heap that produced them.
#[derive(Default)]
pub(crate) struct BufferSweep {
    passes: u64,
    ranges: HeapRanges<std::sync::Arc<crate::shadow::Shadow>>,
    /// Incremental per-shadow `(from, to, refcount)` table keyed by `Arc::as_ptr`.
    by_shadow: crate::host::ByCopy<ShadowSpan>,
    /// Shadows whose min/max endpoint slot changed/dropped while `count > 0`,
    /// tightened periodically (every 32 passes) so steady-state frames avoid
    /// scanning all ~94K `ranges.dense` entries every frame.
    dirty_bounds: crate::host::ByCopy<()>,
    /// Cached immutable `ComingBundle` reused across frames when `by_shadow`
    /// did not add, remove, widen, or tighten any shadow span.
    cached_bundle: Option<std::sync::Arc<crate::host::aside::ComingBundle>>,
    bundle_dirty: bool,
    // Last refresh frame and covered interval for throttled, unwatched copies.
    unwatched: std::collections::HashMap<u64, (u64, u64, u64)>,
    last_spans: usize,
}

impl<T> HeapRanges<T> {
    fn clear(&mut self) {
        self.index.fill(u32::MAX);
        self.dense.clear();
    }

    fn remove(&mut self, slot: usize) -> Option<(T, u64, u64)> {
        if slot >= self.index.len() {
            return None;
        }
        let idx = self.index[slot];
        if idx == u32::MAX {
            return None;
        }
        self.index[slot] = u32::MAX;
        let idx = idx as usize;
        let (_, old) = self.dense.swap_remove(idx);
        if let Some((moved_slot, _)) = self.dense.get(idx) {
            self.index[*moved_slot as usize] = idx as u32;
        }
        Some(old)
    }

    fn get(&self, slot: u32) -> Option<&(T, u64, u64)> {
        let idx = *self.index.get(slot as usize)?;
        if idx == u32::MAX {
            None
        } else {
            Some(&self.dense[idx as usize].1)
        }
    }

    fn set(&mut self, slot: u32, range: Option<(T, u64, u64)>) -> Option<(T, u64, u64)> {
        let slot_idx = slot as usize;
        let Some(range) = range else {
            return self.remove(slot_idx);
        };
        if slot_idx >= self.index.len() {
            self.index.resize(slot_idx + 1, u32::MAX);
        }
        let idx = self.index[slot_idx];
        if idx == u32::MAX {
            self.index[slot_idx] = self.dense.len() as u32;
            self.dense.push((slot, range));
            None
        } else {
            Some(std::mem::replace(&mut self.dense[idx as usize].1, range))
        }
    }

    /// Forgets the slots of one of `parts` parts
    /// (`HostHeap::buffer_slots_of`).
    #[cfg(test)]
    fn forget_part(&mut self, part: u32, parts: u32) {
        let mut slot = part as usize;
        let step = parts as usize;
        while slot < self.index.len() {
            self.remove(slot);
            slot += step;
        }
    }

    fn ranges(&self) -> impl Iterator<Item = &(T, u64, u64)> {
        self.dense.iter().map(|(_, r)| r)
    }

    #[cfg(test)]
    fn is_none(&self, slot: u32) -> bool {
        self.index.get(slot as usize).is_none_or(|&idx| idx == u32::MAX)
    }
}

#[cfg(test)]
mod heap_range_tests {
    use super::{HEAP_ROUND, HeapRanges};

    /// Round by round every slot is looked at again once, whatever was
    /// written between, and what a slot holds is what was found last.
    #[test]
    fn every_slot_is_looked_at_again_in_a_round() {
        const SLOTS: u32 = 1000;
        let mut ranges = HeapRanges::default();
        ranges.set(7, None);
        assert_eq!(ranges.ranges().count(), 0);
        for slot in (0..SLOTS).step_by(3) {
            ranges.set(slot, Some(((), 0, 1)));
        }
        let parts = HEAP_ROUND as u32;
        for pass in 1..=HEAP_ROUND {
            let part = (pass % HEAP_ROUND) as u32;
            ranges.forget_part(part, parts);
            for slot in (0..SLOTS).step_by(3).filter(|slot| slot % parts == part) {
                assert!(ranges.is_none(slot), "slot {slot} not forgotten");
                ranges.set(slot, Some(((), pass, pass)));
            }
            assert_eq!(ranges.ranges().count(), SLOTS.div_ceil(3) as usize);
        }
        assert!(ranges.ranges().all(|r| r.1 != 0), "a slot not looked at in a round");
        ranges.set(3, None);
        assert_eq!(ranges.ranges().count(), SLOTS.div_ceil(3) as usize - 1);
    }

    /// The spans of 4,400 copies from the ranges of 72,000 slots, as a pass
    /// makes them, by slot and from the table they were in. Run with
    /// `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn spans_of_a_pass() {
        use std::collections::HashMap;
        use std::sync::Arc;
        let copies: Vec<Arc<u64>> = (0..4400).map(Arc::new).collect();
        let (mut table, mut slots) = (HashMap::new(), HeapRanges::default());
        for slot in 0..72_000u32 {
            let copy = &copies[slot as usize * 7919 % 4400];
            table.insert(slot, (copy.clone(), u64::from(slot), u64::from(slot) + 64));
            slots.set(slot, Some((copy.clone(), u64::from(slot), u64::from(slot) + 64)));
        }
        fn join<S: std::hash::BuildHasher + Default>(ranges: &mut dyn Iterator<Item = &(Arc<u64>, u64, u64)>) -> usize {
            let mut spans: HashMap<usize, (Arc<u64>, u64, u64), S> = HashMap::default();
            for (copy, from, to) in ranges {
                let span = spans.entry(Arc::as_ptr(copy) as usize).or_insert_with(|| (copy.clone(), *from, *to));
                span.1 = span.1.min(*from);
                span.2 = span.2.max(*to);
            }
            spans.len()
        }
        let best = |f: &mut dyn FnMut() -> usize| {
            (0..30)
                .map(|_| {
                    let t = std::time::Instant::now();
                    assert_eq!(f(), 4400);
                    t.elapsed().as_secs_f64() * 1e3
                })
                .fold(f64::MAX, f64::min)
        };
        println!(
            "{:.2} ms from the table, {:.2} ms by slot",
            best(&mut || join::<std::hash::RandomState>(&mut table.values())),
            best(&mut || join::<std::hash::BuildHasherDefault<crate::host::AddressHash>>(&mut slots.ranges())),
        );
    }
}

/// Textures brought up to date for shaders that pick them by index
/// ([`State::heap_textures`]), the bytes of their memory, and the slots
/// still waiting.
pub(crate) static HEAP_TEXTURES: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_TEXTURE_BYTES: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_TEXTURES_WAITING: AtomicU64 = AtomicU64::new(0);
/// Passes that made no texture because the card had no room
/// (`crate::resource::room`), for the memory line.
pub(crate) static HEAP_TEXTURES_FULL: AtomicU64 = AtomicU64::new(0);

/// Frames after a whole upload of a texture picked by index at which its
/// memory is looked at again, each counted from the look before.
const RECHECK_FRAMES: [u64; 5] = [4, 12, 40, 120, 400];

/// Slots with no host texture at all admitted just over the 72% room line.
pub(crate) static HEAP_TEXTURES_FIRST_FULL: AtomicU64 = AtomicU64::new(0);

/// First uploads are bounded in one window so a whole frame of faces cannot
/// commit together. The room check charges the texture's actual bytes: a
/// 12 KiB face must not reserve 64 MiB and shut out the other faces before
/// either the window or the 80% ceiling is near.
fn first_upload_window_ms() -> u64 {
    static MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(5000)
            .max(1)
    })
}

fn first_upload_window_bytes() -> u64 {
    static MB: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MB.get_or_init(|| {
        std::env::var("VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(128)
            .saturating_mul(1 << 20)
    })
}

static FIRST_UPLOAD_WINDOW: std::sync::Mutex<(u64, u64)> = std::sync::Mutex::new((0, 0));

fn first_upload_reserve(bytes: u64, memory: Option<[u64; 4]>, reserve: u64) -> bool {
    let now = crate::host::now_ms() / first_upload_window_ms();
    let cap = first_upload_window_cap(memory, reserve);
    let mut window = FIRST_UPLOAD_WINDOW.lock().unwrap_or_else(|e| e.into_inner());
    first_upload_spend(&mut window, now, bytes, cap)
}

/// Without an explicit `VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MB`, the window
/// spends the real headroom under the hard guards, not a flat 128 MiB. Each
/// upload is still checked against `room_for_first_upload`, so the 72% line
/// and 80% ceiling remain the binding limits as the window drains.
fn first_upload_window_cap(memory: Option<[u64; 4]>, reserve: u64) -> u64 {
    static EXPLICIT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *EXPLICIT.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MB").is_some()) {
        first_upload_window_bytes()
    } else {
        crate::resource::first_upload_headroom(memory, reserve)
    }
}

/// The accounting in [`first_upload_reserve`], kept separate so a test can
/// prove that small faces do not use a 64 MiB room-check floor as their cost.
fn first_upload_spend(window: &mut (u64, u64), now: u64, bytes: u64, cap: u64) -> bool {
    if window.0 != now || now.wrapping_sub(window.0) > 1 {
        // A request past the cap is refused and spends nothing: the window
        // starts empty, so the smaller faces of the same window still go.
        // It was set to the cap whole here, and the rest of the window was
        // starved (a defect named on issue #1496).
        *window = (now, if bytes <= cap { bytes } else { 0 });
        return bytes <= cap;
    }
    let spent = window.1.saturating_add(bytes);
    if spent <= cap {
        window.1 = spent;
        true
    } else {
        false
    }
}

#[cfg(test)]
mod first_upload_window_tests {
    use super::first_upload_spend;

    #[test]
    fn small_first_uploads_share_the_window_by_their_own_bytes() {
        let cap = 128 << 20;
        let mut window = (7, 0);
        assert!(first_upload_spend(&mut window, 7, 12 << 10, cap));
        assert!(first_upload_spend(&mut window, 7, 217 << 10, cap));
        let spent = (12 + 217) << 10;
        assert_eq!(window, (7, spent));
        assert!(first_upload_spend(&mut window, 7, 64 << 20, cap));
        let spent = spent + (64 << 20);
        assert_eq!(window.1, spent);
        assert!(!first_upload_spend(&mut window, 7, 64 << 20, cap));
        assert_eq!(window.1, spent, "a refused upload must not spend again");
        assert!(first_upload_spend(&mut window, 8, 64 << 20, cap));
    }

    #[test]
    fn a_ceiling_sized_window_admits_a_backlog() {
        let cap = 956 << 20;
        let mut window = (7, 0);
        let each = 217 << 10;
        for _ in 0..4000 {
            assert!(first_upload_spend(&mut window, 7, each, cap));
        }
        let spent = window.1;
        assert_eq!(spent, 4000 * each);
        assert!(!first_upload_spend(&mut window, 7, cap - spent + 1, cap));
    }

    #[test]
    fn a_refused_window_opener_starves_no_smaller_face() {
        let cap = 128 << 20;
        let mut window = (7, 0);
        // The window's first request is past the cap: refused, nothing spent.
        assert!(!first_upload_spend(&mut window, 7, 256 << 20, cap));
        assert_eq!(window, (7, 0));
        // The smaller faces of the same window still go.
        assert!(first_upload_spend(&mut window, 7, 12 << 10, cap));
        assert_eq!(window.1, 12 << 10);
    }

    #[test]
    fn placed_buffer_is_excluded_from_texture_check() {
        let mut buf = [0u32; 14];
        buf[0] = 1; // D3D12_RESOURCE_DIMENSION_BUFFER
        let mut tex2d = [0u32; 14];
        tex2d[0] = 3; // D3D12_RESOURCE_DIMENSION_TEXTURE2D
        assert_eq!(crate::resource::placed_bytes(&buf), None);
        assert_ne!(buf[0], tex2d[0]);
    }
}

/// The look count of a slot a look found changed with nothing told of it
/// ([`painted_every`]): looked at again every so many frames for good,
/// not by [`RECHECK_FRAMES`].
const PAINTED: u8 = u8::MAX;

/// How many frames apart a texture picked by index is looked at once a look
/// found it changed with nothing to tell of it (`VICTORY_PAINTED_EVERY=<frames>`;
/// 0 or unset: as before, by [`RECHECK_FRAMES`], and no more after the last).
///
/// Such a texture is one the title paints through another view of its pages
/// (all of 191 in a run on an RTX 3080 Ti had blocks shown elsewhere): six
/// slots, changed again and again 13 to 53 frames after their upload, the
/// next looks of the schedule after one at the next frame. Between looks it
/// was shown as it was up to 40 frames before (three seconds at 12 frames a
/// second), and after the fifth look found it as it was, until its slot was
/// written again. A look reads 48 KiB.
fn painted_every() -> u64 {
    static EVERY: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *EVERY.get_or_init(|| std::env::var("VICTORY_PAINTED_EVERY").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0).min(120))
}

/// The memory (start addresses) of textures a look found painted, with
/// [`painted_every`]: one uploaded there again starts at that pace, under
/// whatever slot, and not by [`RECHECK_FRAMES`]. The mark is a slot's, and a
/// slot written again lost it: in a run on an RTX 3080 Ti such textures were
/// found changed for the first time 56 and 176 frames after their upload,
/// at the schedule's second and third looks, shown as they were before for
/// up to that long. At most [`PAINTED_AT_MOST`] addresses; memory used again
/// for another texture costs that one a look a frame.
static PAINTED_AT: std::sync::Mutex<Option<std::collections::HashSet<u64>>> = std::sync::Mutex::new(None);

const PAINTED_AT_MOST: usize = 4096;

/// `at` holds a texture a look found painted ([`PAINTED_AT`]).
fn painted_at(at: u64) {
    let mut set = PAINTED_AT.lock().unwrap_or_else(|e| e.into_inner());
    let set = set.get_or_insert_with(Default::default);
    if set.len() >= PAINTED_AT_MOST {
        set.clear();
    }
    set.insert(at);
}

/// The wait and look count of an upload's first look: at [`painted_every`]'s
/// pace for memory found painted before ([`PAINTED_AT`]), else as given.
fn first_look(at: u64, wait: u64, looks: u8) -> (u64, u8) {
    if painted_every() > 0
        && PAINTED_AT.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|set| set.contains(&at))
    {
        (painted_every(), PAINTED)
    } else {
        (wait, looks)
    }
}

/// Looks at uploaded textures picked by index that found the memory as it
/// was, and that found it changed (uploaded again), since the start.
pub(crate) static HEAP_TEXTURES_RECHECKED: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Uploads of textures already on the card made while it had no room for
/// new ones, since the start.
pub(crate) static HEAP_TEXTURES_REUPLOADED_FULL: AtomicU64 = AtomicU64::new(0);

/// Times a placed texture's slot was passed over because its memory is not
/// mapped.
pub(crate) static HEAP_TEXTURES_SAME: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_TEXTURES_AWAY: AtomicU64 = AtomicU64::new(0);
/// Slots the pass found up to date already: their texture is uploaded by
/// the draws that read it through a table (it has a staging buffer).
pub(crate) static HEAP_TEXTURES_TABLED: AtomicU64 = AtomicU64::new(0);
/// The queue of textures picked by index at the last pass
/// (`TextureQueue::census`): slots in it, due, waiting for their memory,
/// uploaded in part, the frames the oldest due one has waited, and those
/// uploaded whole that wait for a look again.
pub(crate) static HEAP_TEXTURES_QUEUE: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
/// Since the start: looks at a slot uploaded in part that found no more of
/// its memory mapped; uploads of textures not all mapped; and of those,
/// the ones whose first page was not there (asked by the first page alone,
/// as before, they counted as not there at all).
pub(crate) static HEAP_TEXTURES_PARTLY: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Microseconds the pass over textures picked by index spent, since the
/// last 5-second line, on: looks again at slots uploaded whole (a
/// fingerprint of 48 KiB), asking how much of a texture's memory is mapped,
/// asking whether a host copy holds what memory holds (a digest of all of
/// it), staging uploads (`readable`); the passes in all; making host copies
/// (`resource::host_resource`: creation, residency); and making the slots'
/// views (`mirror`, the placed texture's resource). In the first runs with
/// the line (2026-11-26 16:52) the first four were a third of the passes'
/// time. The pass stops at `VICTORY_TEXTURE_STAGE_MS` (16 in
/// the launcher), and in play it ran 18-20 ms a frame for about 20
/// textures: these say what took the time.
/// In nanoseconds: in microseconds each call lost what it took below the
/// next whole one, and a slot asks five or six such short questions.
pub(crate) static HEAP_TEXTURE_NANOS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// `f`'s result, its time added to [`HEAP_TEXTURE_NANOS`]' place `slot`.
fn timed<T>(slot: usize, f: impl FnOnce() -> T) -> T {
    let started = std::time::Instant::now();
    let out = f();
    HEAP_TEXTURE_NANOS[slot].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    out
}

/// Nanoseconds of the pass over textures picked by index outside the parts
/// of [`HEAP_TEXTURE_NANOS`], since the last 5-second line (2026-11-26 in a
/// cutscene: 846 of 1,408 ms were none of those): telling the queue what
/// came of each slot (`TextureQueue`, its lock included); reading the slots'
/// records (the view a slot holds, what its host slot was made from);
/// fingerprints made after an upload or a look that found the host copy
/// the same (for the looks again, `RECHECK_FRAMES`); handing first uploads
/// to the copy queue ahead (`texture::ahead`: the staging buffer is made
/// here); slots shown after their upload, flipped, or made at once; asking
/// whether a staged texture's memory is all there (`texture::staged`); the
/// other checks of an upload (the device, the staging map, the commit
/// reserve); and the pass's work before its loop over the slots (not in
/// [`HEAP_TEXTURE_NANOS`]' place 4: what was due made due, the slots due
/// found and ordered, the flips and remade views of earlier uploads).
pub(crate) static HEAP_TEXTURE_REST: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

/// `f`'s result, its time added to [`HEAP_TEXTURE_REST`]' place `slot`.
fn rest<T>(slot: usize, f: impl FnOnce() -> T) -> T {
    let started = std::time::Instant::now();
    let out = f();
    HEAP_TEXTURE_REST[slot].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    out
}

/// Slots the pass took up since the last 5-second line, and what came of
/// them: looked at again after an upload and found unchanged; memory not
/// mapped; no more of it mapped than at its upload in part; nothing to
/// bring up to date (a texture the host writes, no texture); held back for
/// want of room on the card; the host copy held those bytes; uploaded by
/// the copy queue ahead; uploaded in the pass's list; read through tables
/// (the draws upload it). Places: [`slot_outcome`].
pub(crate) static HEAP_TEXTURE_SLOTS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
/// Places of [`HEAP_TEXTURE_SLOTS`].
mod slot_outcome {
    pub(super) const TAKEN: usize = 0;
    pub(super) const UNCHANGED: usize = 1;
    pub(super) const AWAY: usize = 2;
    pub(super) const NO_MORE: usize = 3;
    pub(super) const NOTHING: usize = 4;
    pub(super) const HELD: usize = 5;
    pub(super) const SAME: usize = 6;
    pub(super) const AHEAD: usize = 7;
    pub(super) const LISTED: usize = 8;
    pub(super) const TABLED: usize = 9;
}

fn outcome(which: usize) {
    HEAP_TEXTURE_SLOTS[which].fetch_add(1, Ordering::Relaxed);
}

/// What the pass over textures picked by index found of its slots, told to
/// the queue [`Tells::BATCH`] slots at a time and when the pass ends
/// (`HostHeap::texture_slots_told`).
struct Tells<'a> {
    host: &'a crate::descriptor::host::HostHeap,
    told: Vec<(u32, u64, u64, crate::descriptor::host::Told)>,
    rechecks: Vec<crate::descriptor::host::TextureRecheck<'a>>,
}

impl Tells<'_> {
    /// Few slots' work (some microseconds each), so that a pass that takes
    /// the slots due meanwhile on another thread finds few of these told
    /// late.
    const BATCH: usize = 64;

    fn tell(&mut self, index: u32, write: u64, what: crate::descriptor::host::Told) {
        self.told.push((index, write, crate::frame::current(), what));
        if self.told.len() >= Self::BATCH {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if !self.told.is_empty() {
            let host = self.host;
            rest(0, || host.texture_slots_told(&mut self.told));
        }
        self.rechecks.clear();
    }
}

impl Drop for Tells<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Of [`HEAP_TEXTURE_REST`]' place 4 (slots shown after their upload,
/// flipped or made at once), since the last 5-second line: nanoseconds and
/// calls of slots made at once (`HostHeap::mirror` by the pass), of slots
/// shown after their upload (`texture_slot_show_after`), and of slots
/// flipped (`texture_slot_flip`, or made at once as they show an earlier
/// view of the same texture): [ns made, ns after, ns flipped, made, after,
/// flipped].
pub(crate) static HEAP_TEXTURE_SHOWN: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// `f`'s result, its time added to [`HEAP_TEXTURE_REST`]' place 4 and to
/// [`HEAP_TEXTURE_SHOWN`]' place `which`.
fn shown<T>(which: usize, f: impl FnOnce() -> T) -> T {
    let started = std::time::Instant::now();
    let out = f();
    let ns = started.elapsed().as_nanos() as u64;
    HEAP_TEXTURE_REST[4].fetch_add(ns, Ordering::Relaxed);
    HEAP_TEXTURE_SHOWN[which].fetch_add(ns, Ordering::Relaxed);
    HEAP_TEXTURE_SHOWN[3 + which].fetch_add(1, Ordering::Relaxed);
    out
}

/// Of the slots the pass found nothing to bring up to date for
/// ([`slot_outcome::NOTHING`]), since the last 5-second line: views of a
/// texture object the host renders to or writes (the queue held them for
/// nothing: a host texture is never uploaded); slots with no texture view
/// or no texture the host can make; slots whose host texture is the host's
/// own (a target, depth or unordered access texture placed in title
/// memory); and of all these, the ones the pass made at once.
pub(crate) static HEAP_TEXTURE_NOTHING: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Of [`HEAP_TEXTURE_REST`]' place 7 (the passes' work before their loops),
/// since the last 5-second line, in nanoseconds: slots made due (room on the
/// card again, memory mapped, unmapped or written, levels waiting); views
/// made again and slots flipped after earlier uploads; the slots due taken
/// from the queue and ordered. (The rest of it: budgets, counts, the card
/// accounting line.)
pub(crate) static HEAP_TEXTURE_BEFORE: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// `f`'s result, its time added to [`HEAP_TEXTURE_BEFORE`]' place `slot`.
fn before<T>(slot: usize, f: impl FnOnce() -> T) -> T {
    let started = std::time::Instant::now();
    let out = f();
    HEAP_TEXTURE_BEFORE[slot].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    out
}

/// Passes since the last 5-second line by kind (the frame's, from
/// [`State::heap_buffers`]; the early one at a frame's first draw; before a
/// bake draw), their loops' nanoseconds by kind, and the passes that stopped
/// at their time and at their bytes.
pub(crate) static HEAP_TEXTURE_PASSES: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
static DROPPED: AtomicU64 = AtomicU64::new(0);
/// What [`DROPPED`] was at the last [`take_dropped`].
static DROPPED_TAKEN: AtomicU64 = AtomicU64::new(0);

static TABLE_SLOT_DROPS: AtomicU64 = AtomicU64::new(0);

/// Direct and indirect bind calls dropped because a fresh descriptor table
/// could not obtain its contiguous dynamic slots, since the last report.
pub(crate) fn take_table_slot_drops() -> u64 {
    TABLE_SLOT_DROPS.swap(0, Ordering::Relaxed)
}

/// Marks the last traced draw as not run on the host.
#[cfg(feature = "diagnostics")]
fn dropped(pipeline: usize) {
    crate::pipeline::note_drop(pipeline as This);
    if let Some(last) = FRAME.lock().unwrap_or_else(|e| e.into_inner()).last_mut() {
        last.push_str(" DROPPED");
    }
}

/// Dispatches run on the host so far.
static DISPATCHED: AtomicU64 = AtomicU64::new(0);

pub(crate) fn dispatched() -> u64 {
    DISPATCHED.load(Ordering::Relaxed)
}

/// What a render target or depth view of the host is made from: the host
/// texture, and [`crate::descriptor::RtvRecord::key`].
type TargetKey = (usize, (usize, [u32; 7]));

struct BoundTargets {
    keys: (Vec<TargetKey>, Option<TargetKey>),
    colour: Vec<(Option<ID3D12Resource>, Option<D3D12_RENDER_TARGET_VIEW_DESC>)>,
    depth: Option<(ID3D12Resource, Option<D3D12_DEPTH_STENCIL_VIEW_DESC>)>,
}

impl BoundTargets {
    fn restore(&self, list: &HostList, host: &crate::host::Host) {
        let handles = self.colour.iter().map(|(texture, desc)| host.rtv(texture.as_ref(), desc.as_ref()));
        let mut inline = [D3D12_CPU_DESCRIPTOR_HANDLE::default(); 8];
        let overflow;
        let rtvs = if handles.len() <= inline.len() {
            let len = handles.len();
            for (to, from) in inline.iter_mut().zip(handles) {
                *to = from;
            }
            &inline[..len]
        } else {
            overflow = handles.collect::<Vec<_>>();
            &overflow
        };
        let dsv = self.depth.as_ref().map(|(texture, desc)| host.dsv(texture, desc.as_ref()));
        // SAFETY: an open list and descriptors that still name the original attachments.
        unsafe {
            list.list.OMSetRenderTargets(
                rtvs.len() as u32,
                (!rtvs.is_empty()).then_some(rtvs.as_ptr()),
                false,
                dsv.as_ref().map(std::ptr::from_ref),
            )
        };
    }
}

/// The host address of a root view and the bytes asked to be brought up to
/// date (none for a constant buffer copied to scratch): its buffer's host
/// copy, or for a constant buffer not 256-byte aligned there (the console
/// needs 16) a copy in upload memory.
/// shortcut: a root view has no size; constant buffers are taken as 64 KiB
/// (cut at their buffer's end), other views as all that is left of their
/// buffer. (They were taken as 1 MiB: 1,452 of the 2,021 mesh vertex
/// streams of a cutscene frame reach further, and what lay past the first
/// megabyte was never brought up to date - meshes without bodies, exploded
/// triangles. `VICTORY_ROOT_VIEW_MB` sets a limit again.)
fn root_view_len(list: &HostList, address: u64, srv: bool) -> Option<(u64, Option<u64>)> {
    static LIMIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let limit = *LIMIT.get_or_init(|| {
        std::env::var("VICTORY_ROOT_VIEW_MB")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map_or(u64::MAX, |mb| mb << 20)
    });
    let shadow = crate::shadow::find(address, 1)?;
    let len = shadow
        .left(address)
        .min(if srv { limit } else { 1 << 16 });
    let gpu = shadow.gpu(address);
    if srv || gpu % 256 == 0 {
        shadow.refresh(list, address, len);
        #[cfg(feature = "diagnostics")]
        crate::book::root(gpu, len);
        return Some((gpu, Some(len)));
    }
    if let Some((_, gpu)) = list.place_constant(address as usize, len as usize) {
        return Some((gpu, None));
    }
    list.fill_scratch(address as *const u8, len).map(|gpu| (gpu, None))
}

macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

/// Sets root argument `slot`: whether that changed it.
fn set(roots: &mut Vec<Root>, slot: u32, root: Root) -> bool {
    let slot = slot as usize;
    if roots.len() <= slot {
        roots.resize(slot + 1, Root::None);
    }
    let changed = roots[slot] != root;
    roots[slot] = root;
    changed
}

/// The pass over the buffer views of `heap` that shaders pick by index
/// ([`State::heap_buffers`]): their host slots are made, and the host copies
/// they show are to be refreshed.
fn heap_buffer_pass(
    heap: &crate::descriptor::Heap,
    host: &crate::descriptor::host::HostHeap,
    frame: u64,
) -> std::sync::Arc<crate::host::aside::ComingBundle> {
    let started = std::time::Instant::now();
    // Per host heap: the host copy and range each slot's buffer view
    // reads, kept from pass to pass. Only the slots written since the
    // last pass are looked at again (83,000 slots a pass otherwise, 0.1 s
    // at best); all of them every HEAP_ROUND passes, because a view of a
    // released resource goes stale without a write, and a slot written
    // before its memory had a host copy is only made then.
    let mut kept = host.buffer_sweep.lock().unwrap_or_else(|e| e.into_inner());
    let BufferSweep {
        passes,
        ranges,
        by_shadow,
        dirty_bounds,
        cached_bundle,
        bundle_dirty,
        unwatched,
        last_spans,
    } = &mut *kept;
    let changed = host.buffer_changes();
    let all = *passes == 0;
    let slots = if all {
        ranges.clear();
        by_shadow.clear();
        dirty_bounds.clear();
        *cached_bundle = None;
        *bundle_dirty = true;
        host.buffer_slots()
    } else {
        // The written ones, and this pass's part of the others (without clearing
        // unchanged slots from `ranges`/`by_shadow` first; remove only `part`
        // slots that dropped out of `host.buffers`).
        let round = heap_round();
        let (part, parts) = ((*passes % round) as u32, round as u32);
        let mut part_slots = host.buffer_slots_of(part, parts);
        part_slots.sort_unstable();
        let mut slot = part as usize;
        let step = parts as usize;
        while slot < ranges.index.len() {
            if ranges.index[slot] != u32::MAX
                && part_slots.binary_search(&(slot as u32)).is_err()
                && let Some((old_s, old_a, old_b)) = ranges.remove(slot)
            {
                let old_key = std::sync::Arc::as_ptr(&old_s) as usize;
                if let Some(bucket) = by_shadow.get_mut(&old_key) {
                    bucket.count = bucket.count.saturating_sub(1);
                    if bucket.count == 0 {
                        by_shadow.remove(&old_key);
                        dirty_bounds.remove(&old_key);
                        *bundle_dirty = true;
                    } else if old_a == bucket.from || old_b == bucket.to {
                        dirty_bounds.insert(old_key, ());
                    }
                }
            }
            slot += step;
        }
        part_slots.extend(changed);
        part_slots
    };
    *passes += 1;
    // Whether the device was there before the pass: a view that removes
    // it is named below.
    static GONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let alive = !GONE.load(Ordering::Relaxed) && crate::descriptor::host::device_removed().is_none();
    let mut unordered = Vec::new();
    /// The title's heap, for the threads that look.
    struct Shared<'a>(&'a crate::descriptor::Heap);
    // SAFETY: a heap is free-threaded (its methods are called by any thread of
    // the title's), and it lives until all of them have looked.
    unsafe impl Sync for Shared<'_> {}
    impl Shared<'_> {
        fn handle(&self, index: u32) -> Option<u64> {
            self.0.handle(index)
        }
    }
    let heap = Shared(heap);
    // What a slot of the title's shows: its copy and range, and whether it is
    // an unordered view.
    let look = |batch: &mut crate::descriptor::host::QueueFlusher<'_>, index: u32| {
        // A draw's table's: the draw brings what it reads up to date.
        if host.copied_tabled(index, frame) {
            return None;
        }
        let view = batch.mirror_for_pass(index, heap.handle(index)?)?;
        // The copy the slot shows (`buffer_copy`), not the one the
        // view's range alone would find.
        let (shadow, address, len) = crate::descriptor::host::buffer_copy(&view)?;
        #[cfg(feature = "diagnostics")]
        if host.shows(index, &shadow.buffer) == Some(false) {
            HEAP_VIEWS_ELSEWHERE.fetch_add(1, Ordering::Relaxed);
        }
        let written = crate::picked::on() && view_kind(&view) == Some(ResourceType::Uav);
        Some(((shadow, address, address + len), written))
    };
    // Some slots at a time, on several threads.
    const AT_A_TIME: usize = 256;
    let parts: Vec<&[u32]> = slots.chunks(AT_A_TIME).collect();
    let found: Vec<std::sync::OnceLock<Vec<_>>> = parts.iter().map(|_| Default::default()).collect();
    crate::land::each_view(false, parts.len(), &|n| {
        let mut batch = crate::descriptor::host::QueueFlusher::new(host);
        let looked: Vec<_> = parts[n].iter().map(|&index| (index, look(&mut batch, index))).collect();
        let _ = found[n].set(looked);
    });
    if alive
        && let Some(why) = crate::descriptor::host::device_removed()
        && !GONE.swap(true, Ordering::Relaxed)
    {
        tracing::error!(why, "the host device went while buffer views of the heap were made");
        crate::host::log_removal_context();
    }
    for (index, shows) in found.into_iter().filter_map(std::sync::OnceLock::into_inner).flatten() {
        let range = shows.map(|(range, written)| {
            if written {
                unordered.push(range.clone());
            }
            range
        });
        // Skip identical unchanged slots (~99% of periodic sweep slots).
        if let (Some((cur_s, cur_a, cur_b)), Some((new_s, new_a, new_b))) = (ranges.get(index), range.as_ref())
            && std::sync::Arc::ptr_eq(cur_s, new_s)
            && *cur_a == *new_a
            && *cur_b == *new_b
        {
            continue;
        }
        let new_meta = range.as_ref().map(|(s, a, b)| (s.clone(), std::sync::Arc::as_ptr(s) as usize, *a, *b));
        if let Some((old_s, old_a, old_b)) = ranges.set(index, range) {
            let old_key = std::sync::Arc::as_ptr(&old_s) as usize;
            if let Some(bucket) = by_shadow.get_mut(&old_key) {
                bucket.count = bucket.count.saturating_sub(1);
                if bucket.count == 0 {
                    by_shadow.remove(&old_key);
                    dirty_bounds.remove(&old_key);
                    *bundle_dirty = true;
                } else if old_a == bucket.from || old_b == bucket.to {
                    dirty_bounds.insert(old_key, ());
                }
            }
        }
        if let Some((new_s, new_key, new_a, new_b)) = new_meta {
            match by_shadow.entry(new_key) {
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    let b = e.get_mut();
                    b.count += 1;
                    let prev_from = b.from;
                    let prev_to = b.to;
                    b.from = b.from.min(new_a);
                    b.to = b.to.max(new_b);
                    if b.from != prev_from || b.to != prev_to {
                        *bundle_dirty = true;
                    }
                }
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert(ShadowSpan { shadow: new_s, from: new_a, to: new_b, count: 1 });
                    *bundle_dirty = true;
                }
            }
        }
    }
    if crate::picked::on() {
        crate::picked::shown(unordered, all);
    }
    #[cfg(feature = "diagnostics")]
    let looked = std::time::Instant::now();
    // Tighten conservative endpoints periodically (every 32 passes or when >= 512
    // shadows queued) so 97% of frames skip scanning all ~94K `ranges.dense` entries.
    if !dirty_bounds.is_empty() && ((*passes).is_multiple_of(32) || dirty_bounds.len() >= 512) {
        for &key in dirty_bounds.keys() {
            if let Some(b) = by_shadow.get_mut(&key) {
                b.from = u64::MAX;
                b.to = 0;
            }
        }
        for (shadow, from, to) in ranges.ranges() {
            let key = std::sync::Arc::as_ptr(shadow) as usize;
            if dirty_bounds.contains_key(&key)
                && let Some(b) = by_shadow.get_mut(&key)
            {
                b.from = b.from.min(*from);
                b.to = b.to.max(*to);
            }
        }
        dirty_bounds.clear();
        *bundle_dirty = true;
    }
    let views = ranges.dense.len() as u32;
    let copies = by_shadow.len();
    *last_spans = copies;
    let bytes: u64 = by_shadow.values().map(|s| s.to.saturating_sub(s.from)).sum();
    static EVERY: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let every = *EVERY.get_or_init(|| {
        std::env::var("VICTORY_UNWATCHED_FRAMES").ok().and_then(|v| v.parse().ok()).unwrap_or(1)
    });
    let bundle = if every == 1 && !*bundle_dirty && let Some(cached) = cached_bundle.as_ref() {
        cached.clone()
    } else {
        let mut found = Vec::with_capacity(copies);
        if every > 1 {
            let mut next_unwatched = std::collections::HashMap::with_capacity(unwatched.len());
            for s in by_shadow.values() {
                if s.from >= s.to {
                    continue;
                }
                if s.shadow.unwatched() {
                    let id = s.shadow.id();
                    if let Some(&(last, low, high)) = unwatched.get(&id)
                        && frame >= last && frame - last < every && low <= s.from && s.to <= high
                    {
                        next_unwatched.insert(id, (last, low, high));
                        continue;
                    }
                    next_unwatched.insert(id, (frame, s.from, s.to));
                }
                let end = s.to.min(s.from + s.shadow.left(s.from));
                found.push((s.shadow.clone(), s.from, end));
            }
            *unwatched = next_unwatched;
            crate::host::aside::ComingBundle::from_refreshes(found)
        } else {
            if !unwatched.is_empty() {
                unwatched.clear();
            }
            for s in by_shadow.values() {
                if s.from >= s.to {
                    continue;
                }
                let end = s.to.min(s.from + s.shadow.left(s.from));
                found.push((s.shadow.clone(), s.from, end));
            }
            let built = crate::host::aside::ComingBundle::from_refreshes(found);
            *cached_bundle = Some(built.clone());
            *bundle_dirty = false;
            built
        }
    };
    drop(kept);
    #[cfg(feature = "diagnostics")]
    let refreshed = std::time::Instant::now();
    // `crate::watch::look_at_holes()` runs on `victory-aside` AFTER `told.found(found)`
    // wakes `victory-submit`, keeping its `VirtualQuery` off the critical path.
    #[cfg(feature = "diagnostics")]
    for (sum, time) in HEAP_SPLIT.iter().zip([looked - started, refreshed - looked]) {
        sum.fetch_add(time.as_nanos() as u64, Ordering::Relaxed);
    }
    static LOGGED: AtomicU64 = AtomicU64::new(0);
    // The first pass and every growth of the set by half.
    let seen = LOGGED.load(Ordering::Relaxed);
    if u64::from(views) > seen + seen / 2 {
        LOGGED.store(u64::from(views), Ordering::Relaxed);
        tracing::info!(
            slots = slots.len(),
            views,
            copies,
            mb = bytes >> 20,
            ms = started.elapsed().as_millis(),
            "buffer views of the heap made ready for shaders that pick them by index"
        );
    }
    bundle
}

impl State {
    pub(crate) fn reset(&mut self, pipeline: This) {
        self.trim_dynamic_slab();
        crate::descriptor::release_dynamic_batch(&self.dynamic, true);
        self.dynamic.clear();
        self.pipeline = pipeline as usize;
        self.sample_mask = None;
        self.heaps = [0; 2];
        self.graphics.clear();
        self.compute.clear();
        self.vertex = Default::default();
        self.index = IndexView::default();
        self.targets.clear();
        self.depth = 0;
        self.depth_state = 0;
        self.targets_synced = false;
        self.last_depth_state = 0;
        self.targets_square_mrt4 = false;
        self.topology = 0;
        self.topology_set = false;
        self.host_targets = None;
        self.target_bounds = None;
        self.viewports.clear();
        self.scissors.clear();
        self.host_scissors.clear();
        self.blend = None;
        self.stencil = None;
        self.depth_bounds = None;
        self.window = None;
        self.window_list_gen = 0;
        self.batch = None;
        self.batch_list_gen = 0;
        self.quiet_list_gen = 0;
        self.heap_buffers_ready = (0, [0; 2], 0);
        self.heap_strides_ready = (0, [0; 2], 0);
        #[cfg(feature = "diagnostics")]
        self.user.clear();
        self.ambient_tables.clear();
        self.host_pipeline = 0;
        self.clear_all_host_roots();
        self.host_heaps = [0; 2];
        self.host_heaps_set = false;
        self.host_topology = None;
        self.host_vertex_mask = 0;
        self.host_index = None;
        self.host_viewports_set = false;
        self.host_scissors_set = false;
        self.host_blend_set = false;
        self.host_stencil_set = false;
        self.host_depth_bounds_set = false;
        self.fresh_tables.clear();
        self.root_srv_slots.clear();
        self.shared_root_ready.clear();
        self.bound_psos.clear();
        self.bound_psos_gen = 0;
        self.root_uav_slots.clear();
        self.root_view_cache.clear();
        self.bound_view_heap = None;
        self.tables_gone = false;
        self.recording = 0;
    }

    /// The title's topology; console-only ones become host lists (see
    /// [`crate::primitive`]).
    pub(crate) fn set_topology(&mut self, list: &HostList, topology: u32) {
        self.topology = topology;
        self.topology_set = true;
        let host = match topology {
            RECTANGLES => 4,
            TRIANGLE_FAN | LINE_LOOP | QUADS | QUAD_STRIP => {
                once!(topology, "console topology drawn as a triangle list");
                4
            }
            t => t,
        };
        if self.host_topology == Some(host) {
            return;
        }
        self.host_topology = Some(host);
        // SAFETY: an open list.
        unsafe {
            list.list
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY(host as i32))
        };
    }

    /// `OMSetSampleMaskX(mask)`: the mask later draws are made under
    /// ([`State::pixel_mask`]).
    pub(crate) fn set_sample_mask(&mut self, mask: u64) {
        self.sample_mask = (mask != u64::MAX).then_some(mask);
    }

    /// The pixels of each 2x2 quad the sample mask keeps, as the masked
    /// pixel shaders read them (`victory_shader::emit::USER_PIXEL_MASK`):
    /// bit `i` is sample 0 of pixel `i` (16 mask bits a pixel). `None` when
    /// it keeps all four.
    fn pixel_mask(&self) -> Option<u32> {
        let mask = self.sample_mask?;
        let pixels = (0..4).fold(0, |m, i| m | (((mask >> (16 * i)) & 1) as u32) << i);
        (pixels != 0xf).then_some(pixels)
    }

    #[inline]
    fn clear_host_roots(&mut self, compute: bool) {
        let i = usize::from(compute);
        self.host_roots[i] = 0;
        self.host_root_va_mask[i] = 0;
        self.host_root_table_mask[i] = 0;
    }

    #[inline]
    fn clear_all_host_roots(&mut self) {
        self.host_roots = [0; 2];
        self.host_root_va_mask = [0; 2];
        self.host_root_table_mask = [0; 2];
    }

    #[inline]
    fn set_root_srv(&mut self, l: &ID3D12GraphicsCommandList, compute: bool, param: u32, gpu: u64) {
        let side = usize::from(compute);
        let p = param as usize;
        if p < 64 {
            let bit = 1u64 << p;
            if self.host_root_va_mask[side] & bit != 0 && self.host_root_va.0[side][p] == gpu {
                return;
            }
            self.host_root_va.0[side][p] = gpu;
            self.host_root_va_mask[side] |= bit;
        }
        // SAFETY: an open list; `gpu` is a live buffer GPU virtual address.
        unsafe {
            if compute {
                l.SetComputeRootShaderResourceView(param, gpu);
            } else {
                l.SetGraphicsRootShaderResourceView(param, gpu);
            }
        }
    }

    #[inline]
    fn set_root_cbv(&mut self, l: &ID3D12GraphicsCommandList, compute: bool, param: u32, gpu: u64) {
        let side = usize::from(compute);
        let p = param as usize;
        if p < 64 {
            let bit = 1u64 << p;
            if self.host_root_va_mask[side] & bit != 0 && self.host_root_va.0[side][p] == gpu {
                return;
            }
            self.host_root_va.0[side][p] = gpu;
            self.host_root_va_mask[side] |= bit;
        }
        // SAFETY: an open list; `gpu` is a live buffer GPU virtual address.
        unsafe {
            if compute {
                l.SetComputeRootConstantBufferView(param, gpu);
            } else {
                l.SetGraphicsRootConstantBufferView(param, gpu);
            }
        }
    }

    #[inline]
    fn set_root_uav(&mut self, l: &ID3D12GraphicsCommandList, compute: bool, param: u32, gpu: u64) {
        let side = usize::from(compute);
        let p = param as usize;
        if p < 64 {
            let bit = 1u64 << p;
            if self.host_root_va_mask[side] & bit != 0 && self.host_root_va.0[side][p] == gpu {
                return;
            }
            self.host_root_va.0[side][p] = gpu;
            self.host_root_va_mask[side] |= bit;
        }
        // SAFETY: an open list; `gpu` is a live buffer GPU virtual address.
        unsafe {
            if compute {
                l.SetComputeRootUnorderedAccessView(param, gpu);
            } else {
                l.SetGraphicsRootUnorderedAccessView(param, gpu);
            }
        }
    }

    #[inline]
    fn set_root_table(
        &mut self,
        l: &ID3D12GraphicsCommandList,
        compute: bool,
        param: u32,
        handle: D3D12_GPU_DESCRIPTOR_HANDLE,
    ) {
        let side = usize::from(compute);
        let p = param as usize;
        if p < 64 {
            let bit = 1u64 << p;
            if self.host_root_table_mask[side] & bit != 0
                && self.host_root_table.0[side][p] == handle.ptr
            {
                return;
            }
            self.host_root_table.0[side][p] = handle.ptr;
            self.host_root_table_mask[side] |= bit;
        }
        // SAFETY: an open list; `handle` is in the bound descriptor heap.
        unsafe {
            if compute {
                l.SetComputeRootDescriptorTable(param, handle);
            } else {
                l.SetGraphicsRootDescriptorTable(param, handle);
            }
        }
    }

    /// The rest pipeline was bound on `list` since this state last bound
    /// (`crate::mesh_rest`): what it replaced is set again by the next bind.
    fn rested(&mut self, list: &HostList) {
        let rests = list.rests();
        if self.host_rests == rests {
            return;
        }
        self.host_rests = rests;
        self.host_pipeline = 0;
        self.clear_host_roots(false);
        if crate::mesh_rest::mode() == crate::mesh_rest::Mode::Draw && self.topology_set {
            self.set_topology(list, self.topology);
        }
    }

    pub(crate) fn set_pipeline(&mut self, pipeline: This) {
        self.pipeline = pipeline as usize;
    }

    pub(crate) fn set_heaps(&mut self, heaps: &[This]) {
        self.heaps = [0; 2];
        for &h in heaps {
            if !h.is_null() {
                let samplers = crate::descriptor::heap(h).samplers();
                self.heaps[usize::from(samplers)] = h as usize;
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn host_roots(&self) -> [usize; 2] {
        self.host_roots
    }

    fn roots(&mut self, compute: bool) -> &mut Vec<Root> {
        if compute {
            &mut self.compute
        } else {
            &mut self.graphics
        }
    }

    pub(crate) fn set_table(&mut self, compute: bool, slot: u32, handle: u64) {
        let _ = set(self.roots(compute), slot, Root::Table(handle));
    }

    pub(crate) fn set_view(&mut self, compute: bool, slot: u32, address: u64) {
        let _ = set(self.roots(compute), slot, Root::View(address));
    }

    pub(crate) fn set_constants(&mut self, compute: bool, slot: u32, values: &[u32], offset: u32) {
        let roots = self.roots(compute);
        let s = slot as usize;
        if !matches!(roots.get(s), Some(Root::Constants(_))) {
            let _ = set(roots, slot, Root::Constants(Vec::new()));
        }
        if let Root::Constants(c) = &mut roots[s] {
            let end = offset as usize + values.len();
            if c.len() < end {
                c.resize(end, 0);
            }
            c[offset as usize..end].copy_from_slice(values);
        }
    }

    pub(crate) fn set_vertex_buffers(&mut self, start: u32, views: &[VertexView]) {
        for (i, v) in views.iter().enumerate() {
            if let Some(slot) = self.vertex.get_mut(start as usize + i) {
                *slot = *v;
            }
        }
    }

    pub(crate) fn clear_vertex_buffers(&mut self, start: u32, count: u32) {
        for slot in self.vertex.iter_mut().skip(start as usize).take(count as usize) {
            *slot = VertexView::default();
        }
    }

    pub(crate) fn set_index_buffer(&mut self, view: Option<&IndexView>) {
        self.index = view.copied().unwrap_or_default();
    }

    /// Render targets and depth, set on the host list at once, unless it has
    /// the same ones already: the title sets the same targets again and
    /// again, each time a host view per target and a call of the driver
    /// (25,662 times in a frame of another fork). `VICTORY_BIND_CACHE=0`
    /// sets them every time.
    pub(crate) fn set_targets(&mut self, list: &HostList, handles: &[u64], depth: u64) {
        let Some(host) = crate::host::host() else {
            return;
        };
        self.targets_synced = false;
        self.last_depth_state = 0;
        self.targets.clear();
        let mut views = Vec::with_capacity(handles.len());
        let mut keys = Vec::with_capacity(handles.len());
        for &h in handles {
            let Some(record) = crate::descriptor::rtv_record(h) else {
                once!(
                    handle = format_args!("{h:#x}"),
                    "render target without a recorded view"
                );
                continue;
            };
            let Some(texture) = crate::resource::host_resource(record.resource) else {
                // A typed null view (or a target without a host copy) still
                // takes its slot: left out, the next live target would move
                // into it and the pixel shader's outputs reach the wrong
                // targets.
                // shortcut: a view without a description or a format has no
                // null view to stand for it and is left out, as before.
                let null = record
                    .desc()
                    .filter(|d| d.Format.0 != 0 && d.ViewDimension.0 != 0);
                if let Some(desc) = null {
                    views.push((None, Some(desc)));
                    keys.push((0, record.key()));
                }
                continue;
            };
            self.targets.push(record.resource as usize);
            #[cfg(feature = "diagnostics")]
            crate::capture::note_target(record.resource);
            views.push((Some(texture), record.desc()));
            keys.push((texture.as_raw() as usize, record.key()));
        }
        self.depth = 0;
        self.depth_state = DEPTH_WRITE;
        let dsv = crate::descriptor::dsv_record(depth).and_then(|record| {
            let texture = crate::resource::host_resource(record.resource)?;
            let desc = record.depth_desc();
            self.depth = record.resource as usize;
            self.depth_state = depth_state(texture, desc.as_ref());
            if crate::resource::depth_and_unordered(record.resource) {
                crate::resource::DEPTH_UNORDERED[1].fetch_add(1, Ordering::Relaxed);
            }
            #[cfg(feature = "diagnostics")]
            crate::capture::note_target(record.resource);
            Some((texture, record.key(), desc))
        });
        let now = (keys, dsv.as_ref().map(|&(texture, key, _)| (texture.as_raw() as usize, key)));
        self.targets_square_mrt4 = self.depth == 0
            && self.targets.len() >= 4
            && self
                .targets
                .first()
                .and_then(|&t| crate::resource::texture_kind(t as This))
                .is_some_and(|(w, h, _)| w >= 512 && w == u64::from(h));
        static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *CACHE.get_or_init(|| std::env::var("VICTORY_BIND_CACHE").map_or(true, |v| v != "0"))
            && self.host_targets.as_ref().is_some_and(|bound| bound.keys == now)
        {
            return;
        }
        let mut bounds: Option<(i32, i32)> = None;
        let mut fold_bounds = |(w, h): (i32, i32)| {
            bounds = Some(match bounds {
                Some((bw, bh)) => (bw.min(w), bh.min(h)),
                None => (w, h),
            });
        };
        for &(texture, ref desc) in &views {
            if let Some(t) = texture
                && let Some(b) = rtv_bounds(t, desc.as_ref())
            {
                fold_bounds(b);
            }
        }
        if let Some((texture, _, desc)) = &dsv {
            fold_bounds(dsv_bounds(texture, desc.as_ref()));
        }
        let bounds_changed = self.target_bounds != bounds;
        self.target_bounds = bounds;
        let bound = BoundTargets {
            keys: now,
            colour: views.into_iter().map(|(texture, desc)| (texture.cloned(), desc)).collect(),
            depth: dsv.map(|(texture, _, desc)| (texture.clone(), desc)),
        };
        bound.restore(list, host);
        self.host_targets = Some(bound);
        if bounds_changed {
            self.sync_scissors(list, false);
        }
    }

    /// Viewports, scissors, the blend factor and the stencil reference: set
    /// on the host list at once when changed, and kept for [`State::replay`].
    pub(crate) fn set_viewports(&mut self, list: &HostList, viewports: &[D3D12_VIEWPORT]) {
        let same = self.host_viewports_set
            && self.viewports.len() == viewports.len()
            && self.viewports.iter().zip(viewports).all(|(a, b)| {
                a.TopLeftX.to_bits() == b.TopLeftX.to_bits()
                    && a.TopLeftY.to_bits() == b.TopLeftY.to_bits()
                    && a.Width.to_bits() == b.Width.to_bits()
                    && a.Height.to_bits() == b.Height.to_bits()
                    && a.MinDepth.to_bits() == b.MinDepth.to_bits()
                    && a.MaxDepth.to_bits() == b.MaxDepth.to_bits()
            });
        if same {
            return;
        }
        self.viewports.clear();
        self.viewports.extend_from_slice(viewports);
        self.host_viewports_set = true;
        crate::draw::viewports(list, viewports);
    }

    pub(crate) fn set_scissors(&mut self, list: &HostList, rects: &[RECT]) {
        let same = self.host_scissors_set
            && self.scissors.len() == rects.len()
            && self.scissors.iter().zip(rects).all(|(a, b)| {
                a.left == b.left && a.top == b.top && a.right == b.right && a.bottom == b.bottom
            });
        if same {
            return;
        }
        self.scissors.clear();
        self.scissors.extend_from_slice(rects);
        self.host_scissors_set = true;
        if rects.is_empty() {
            self.host_scissors.clear();
            crate::draw::scissors(list, rects);
            return;
        }
        self.sync_scissors(list, false);
    }

    /// Sends `self.scissors` to `list`, clamped to `self.target_bounds` when a
    /// render target or depth buffer is bound so viewport/scissor render area
    /// never exceeds the bound target (`D3D12_MESSAGE_ID_DRAW_POTENTIALLY_OUTSIDE_OF_VALID_RENDER_AREA`).
    fn sync_scissors(&mut self, list: &HostList, force: bool) {
        if self.scissors.is_empty() {
            return;
        }
        let mut clamped: Few<RECT, 16> = Few::default();
        for &r in &self.scissors {
            clamped.push(clamp_scissor(r, self.target_bounds));
        }
        if force || self.host_scissors.as_slice() != &*clamped {
            self.host_scissors.clear();
            self.host_scissors.extend_from_slice(&clamped);
            crate::draw::scissors(list, &clamped);
        }
    }

    pub(crate) fn set_blend_factor(&mut self, list: &HostList, factor: Option<&[f32; 4]>) {
        let next = factor.copied();
        let same = self.host_blend_set
            && match (self.blend, next) {
                (Some(a), Some(b)) => a.map(f32::to_bits) == b.map(f32::to_bits),
                (None, None) => true,
                _ => false,
            };
        if same {
            return;
        }
        self.blend = next;
        self.host_blend_set = true;
        crate::draw::blend_factor(list, factor);
    }

    pub(crate) fn set_stencil_ref(&mut self, list: &HostList, reference: u32) {
        if self.host_stencil_set && self.stencil == Some(reference) {
            return;
        }
        self.stencil = Some(reference);
        self.host_stencil_set = true;
        crate::draw::stencil_ref(list, reference);
    }

    pub(crate) fn set_depth_bounds(&mut self, list: &HostList, min: f32, max: f32) {
        let next = [min, max];
        if self.host_depth_bounds_set
            && self.depth_bounds.is_some_and(|a| a.map(f32::to_bits) == next.map(f32::to_bits))
        {
            return;
        }
        self.depth_bounds = Some(next);
        self.host_depth_bounds_set = true;
        crate::draw::depth_bounds(list, min, max);
    }

    /// Restore guest bindings after a list cut or an internal depth pass.
    /// The next draw or dispatch sets its pipeline, heaps and root arguments.
    pub(crate) fn replay(&mut self, list: &HostList) {
        self.targets_synced = false;
        self.last_depth_state = 0;
        self.host_pipeline = 0;
        self.clear_all_host_roots();
        self.host_heaps = [0; 2];
        self.host_heaps_set = false;
        self.host_topology = None;
        self.host_vertex_mask = 0;
        self.host_index = None;
        self.host_viewports_set = false;
        self.host_scissors_set = false;
        self.host_blend_set = false;
        self.host_stencil_set = false;
        self.host_depth_bounds_set = false;
        self.root_view_cache.clear();
        if self.topology_set {
            self.set_topology(list, self.topology);
        }
        self.host_scissors.clear();
        if let (Some(targets), Some(host)) = (&self.host_targets, crate::host::host()) {
            targets.restore(list, host);
        }
        if !self.viewports.is_empty() {
            crate::draw::viewports(list, &self.viewports);
            self.host_viewports_set = true;
        }
        if !self.scissors.is_empty() && self.host_scissors.is_empty() {
            self.sync_scissors(list, true);
            self.host_scissors_set = true;
        }
        if let Some(factor) = self.blend {
            crate::draw::blend_factor(list, Some(&factor));
            self.host_blend_set = true;
        }
        if let Some(reference) = self.stencil {
            crate::draw::stencil_ref(list, reference);
            self.host_stencil_set = true;
        }
        if let Some([min, max]) = self.depth_bounds {
            crate::draw::depth_bounds(list, min, max);
            self.host_depth_bounds_set = true;
        }
    }

    /// The user-data value of a root argument, as translated shaders read
    /// it: a table's byte offset in its heap, a constant's value.
    fn user_value(&self, compute: bool, slot: u8, root: RootType, dword: u32) -> u32 {
        match (self.roots_ref(compute).get(usize::from(slot)), root) {
            (Some(Root::Table(handle)), RootType::Table) => match self.heap_of(*handle) {
                Some(heap) => (handle - heap.start) as u32,
                None => {
                    once!(
                        handle = format_args!("{handle:#x}"),
                        "descriptor table outside the bound heaps"
                    );
                    0
                }
            },
            (Some(Root::Constants(c)), RootType::Constants) => {
                c.get(dword as usize).copied().unwrap_or(0)
            }
            // The host's own ([`Self::host_word`]): no root argument.
            (_, RootType::Other(_)) => 0,
            _ => {
                once!(
                    slot,
                    ?root,
                    "a shader reads a root argument the title did not set"
                );
                0
            }
        }
    }

    /// A user-data dword the host computes for a translated shader
    /// (`victory_shader::emit::USER_MEMORY_BASE`, `USER_VIEW_ADDRESS`).
    fn host_word(
        &self,
        compute: bool,
        kind: u32,
        slot: u8,
        dword: u32,
        memory: Option<&crate::memory::Ready>,
    ) -> u32 {
        use victory_shader::emit::{USER_MEMORY_BASE, USER_ROOT_ADDRESS, USER_VIEW_ADDRESS, USER_VIEW_BIAS};
        if kind == USER_MEMORY_BASE {
            return memory.map_or(0, |m| m.base);
        }
        if kind == victory_shader::emit::USER_PIXEL_MASK {
            return self.pixel_mask().unwrap_or(0xf);
        }
        // All of every group, unless the dispatch says otherwise.
        if kind == victory_shader::emit::USER_DISPATCH_THREADS_X {
            return 0;
        }
        if kind == USER_ROOT_ADDRESS || kind == USER_ROOT_ADDRESS + 1 {
            return match self.roots_ref(compute).get(usize::from(slot)) {
                Some(&Root::View(address)) if kind == USER_ROOT_ADDRESS => address as u32,
                Some(&Root::View(address)) => (address >> 32) as u32,
                _ => 0,
            };
        }
        if kind == USER_VIEW_BIAS {
            // The view begins on 16 bytes of the copy the address finds
            // (`root_uav`, `root_srv_table`).
            // shortcut: found again here, not taken from the list's slot.
            return match self.roots_ref(compute).get(usize::from(slot)) {
                Some(&Root::View(address)) if address != 0 => {
                    crate::shadow::find(address, 1).map_or(0, |s| (s.offset(address) & 15) as u32)
                }
                _ => 0,
            };
        }
        if kind != USER_VIEW_ADDRESS && kind != USER_VIEW_ADDRESS + 1 {
            once!(kind, "a shader reads a host value this build does not know");
            return 0;
        }
        let address = self.view_address(compute, slot, dword);
        if address == 0 {
            // The first few say what lies there instead.
            static SAID: AtomicU64 = AtomicU64::new(0);
            if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
                let view = match self.roots_ref(compute).get(usize::from(slot)) {
                    Some(&Root::Table(table)) => crate::descriptor::view(table + u64::from(dword) * 4),
                    _ => None,
                };
                tracing::warn!(slot, dword, ?view, "a shader takes the address of a buffer view that is not there: it reads 0");
            }
        }
        if kind == USER_VIEW_ADDRESS {
            address as u32
        } else {
            (address >> 32) as u32
        }
    }

    /// The title address the view at dword `dword` of the table in root
    /// slot `slot` starts at, 0 without one.
    fn view_address(&self, compute: bool, slot: u8, dword: u32) -> u64 {
        match self.roots_ref(compute).get(usize::from(slot)) {
            Some(&Root::Table(table)) => crate::descriptor::view(table + u64::from(dword) * 4)
                .and_then(|view| crate::descriptor::host::view_address(&view))
                .unwrap_or(0),
            _ => 0,
        }
    }

    /// For a shader that reads title memory by address
    /// ([`crate::memory`]): its directory, fault notes and view slots,
    /// with the pages made ready of the root views the list has set and of
    /// the views whose addresses it takes (`t`: the ray-tracing structures
    /// it walks).
    fn memory_ready(
        &self,
        list: &HostList,
        t: &crate::pipeline::Translated,
        compute: bool,
        use_: crate::memory::Use,
    ) -> Option<crate::memory::Ready> {
        let heap = match self.heaps[0] {
            0 => None,
            h => crate::descriptor::heap(h as This).host(),
        }?;
        let mut addresses: Few<u64, 16> = Few::default();
        let mut constants: Few<u32, 64> = Few::default();
        let mut written: Few<u64, 8> = Few::default();
        if use_ != crate::memory::Use::Reads {
            for u in t
                .used
                .iter()
                .filter(|u| u.kind == ResourceType::Uav && u.root == RootType::Descriptor)
            {
                if let Some(&Root::View(address)) = self.roots_ref(compute).get(usize::from(u.slot)) {
                    written.push(address);
                }
            }
        }
        for root in self.roots_ref(compute) {
            match root {
                // (Of a program that only walks structures, the structures'
                // views below: its root views are constants and tables.)
                Root::View(address) if use_ != crate::memory::Use::Reads => addresses.push(*address),
                Root::Constants(values) => {
                    for &v in values.iter() {
                        constants.push(v);
                    }
                }
                _ => {}
            }
        }
        for u in &t.host.user_data {
            if u.root == RootType::Other(victory_shader::emit::USER_VIEW_ADDRESS) {
                addresses.push(self.view_address(compute, u.slot, u.dword));
            }
        }
        crate::memory::ready(list, heap, &addresses, &written, &constants, use_, t.threads)
    }

    /// The bound heap holding `handle`.
    fn heap_of(&self, handle: u64) -> Option<&'static crate::descriptor::Heap> {
        self.heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| h.index(handle).is_some())
    }

    /// The draw that makes a mirror view's material mask reads the view's
    /// colour: the 2D texture of 8 bits a channel among its tables' views.
    fn mirror_colour(&self, p: &HostPipeline) {
        for stage in &p.stages {
            let t = stage.translated();
            for u in t.used.iter().filter(|u| u.kind == ResourceType::Srv && u.root == RootType::Table) {
                let Some(Root::Table(table)) = self.roots_ref(false).get(usize::from(u.slot)) else {
                    continue;
                };
                let Some(view) = crate::descriptor::view(table + u64::from(u.table_offset_dwords) * 4) else {
                    continue;
                };
                let view = crate::descriptor::host::placed_texture(&view).unwrap_or(view);
                let View::Shader(resource, _) = view else {
                    continue;
                };
                let Some(texture) = crate::resource::host_resource(resource as This) else {
                    continue;
                };
                // SAFETY: a live resource.
                let d = unsafe { texture.GetDesc() };
                if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D && matches!(d.Format.0, 27..=29) {
                    crate::mirror::note_colour(resource);
                    return;
                }
            }
        }
    }

    /// Before the sky is drawn into a mirror view's lit image (this draw's
    /// first target): the light around, added there within the draw's
    /// scissor. True if the pass was recorded (it leaves its own state on
    /// the host list).
    fn mirror_light(&self, list: &HostList) -> bool {
        const RENDER_TARGET: u32 = 0x4;
        const PIXEL_SHADER_RESOURCE: u32 = 0x80;
        let (Some(&lit), Some(colour)) = (self.targets.first(), crate::mirror::colour()) else {
            return false;
        };
        if crate::mirror::level() == 0.0 || colour == lit {
            return false;
        }
        let rect = match (self.scissors.first(), self.viewports.first()) {
            (Some(rect), _) => *rect,
            (None, Some(v)) => RECT {
                left: v.TopLeftX as i32,
                top: v.TopLeftY as i32,
                right: (v.TopLeftX + v.Width) as i32,
                bottom: (v.TopLeftY + v.Height) as i32,
            },
            (None, None) => return false,
        };
        crate::list::ensure_states(list, &[(lit as This, RENDER_TARGET), (colour as This, PIXEL_SHADER_RESOURCE)]);
        crate::mirror::light(list, lit as This, colour as This, rect)
    }

    /// Called after a mid-list internal compute pass (such as hardware RT
    /// instance remapping) overwrote the host compute root signature and PSO.
    pub(crate) fn clobber_compute(&mut self) {
        self.clear_host_roots(true);
        self.host_pipeline = 0;
    }

    /// Brings the host list up to date for a draw; false if the draw cannot
    /// run on the host.
    fn prepare(&mut self, list: &HostList, indexed: bool) -> bool {
        self.prepare_for(list, indexed, false)
    }

    /// As [`State::prepare`], for draws (`mesh` false) or mesh dispatches.
    fn prepare_for(&mut self, list: &HostList, indexed: bool, mesh: bool) -> bool {
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            return false;
        }
        // Under a sample mask: the pipeline whose pixel shader discards the
        // pixels it leaves out, once made (the plain one meanwhile).
        let masked = self
            .pixel_mask()
            .and_then(|_| crate::pipeline::host_pipeline_masked(self.pipeline as This));
        let Some(p) = masked.or_else(|| crate::pipeline::host_pipeline(self.pipeline as This)) else {
            return false;
        };
        if p.compute || p.mesh != mesh {
            once!(mesh, "a draw or mesh dispatch with another kind of pipeline");
            return false;
        }
        if p.rects && self.topology != RECTANGLES {
            // Its geometry stage would turn each triangle into a rectangle.
            once!("a rectangle pipeline drawn with another topology");
        }
        // A mirror's view (`crate::mirror`): the draw that makes its material
        // mask names the image of its surfaces' colour; right before the sky
        // is drawn into its lit image the light around is added there (the
        // view's own lighting has the sun's alone without the title's rays).
        if let Some(part) = p.stages.iter().find_map(|s| s.shader.mirror) {
            match part {
                crate::mirror::Part::Mask => self.mirror_colour(p),
                crate::mirror::Part::Sky => {
                    if self.mirror_light(list) {
                        self.replay(list);
                    }
                }
            }
        }
        let _barrier_batch = crate::list::batch_state_barriers(list);
        if !self.bind(list, p, false) {
            list.discard_pending_writes();
            return false;
        }
        let l = &list.list;
        // Vertex buffers the input layout reads (skip stack zeroing & 32-slot
        // scan completely for mesh shaders and procedural draws where `p.slots == 0`).
        if p.slots != 0 {
            let count = 32 - p.slots.leading_zeros() as usize;
            let mut views = [D3D12_VERTEX_BUFFER_VIEW::default(); 32];
            let mut needs_vb = false;
            let mut rem = p.slots;
            while rem != 0 {
                let slot = rem.trailing_zeros() as usize;
                rem &= rem - 1;
                let v = self.vertex[slot];
                let view = &mut views[slot];
                if v.address != 0 && v.size != 0
                    && let Some(shadow) = crate::shadow::find_any(v.address, u64::from(v.size))
                {
                    shadow.refresh(list, v.address, u64::from(v.size));
                    *view = D3D12_VERTEX_BUFFER_VIEW {
                        BufferLocation: shadow.gpu(v.address),
                        SizeInBytes: v.size.min(u32::try_from(shadow.left(v.address)).unwrap_or(u32::MAX)),
                        StrideInBytes: v.stride,
                    };
                }
                let key = (view.BufferLocation, view.SizeInBytes, view.StrideInBytes);
                if self.host_vertex_mask & (1 << slot) == 0 || self.host_vertex[slot] != key {
                    needs_vb = true;
                }
            }
            if needs_vb {
                // SAFETY: an open list; the views name live host buffers.
                unsafe { l.IASetVertexBuffers(0, Some(&views[..count])) };
                let cleared = 1u32.checked_shl(count as u32).map_or(u32::MAX, |b| b - 1);
                self.host_vertex_mask &= !cleared;
                let mut rem = p.slots;
                while rem != 0 {
                    let slot = rem.trailing_zeros() as usize;
                    rem &= rem - 1;
                    let view = &views[slot];
                    self.host_vertex[slot] = (view.BufferLocation, view.SizeInBytes, view.StrideInBytes);
                    self.host_vertex_mask |= 1 << slot;
                }
            }
        }
        if indexed {
            let v = self.index;
            let Some(shadow) = crate::shadow::find_any(v.address, u64::from(v.size)) else {
                return false;
            };
            shadow.refresh(list, v.address, u64::from(v.size));
            let view = D3D12_INDEX_BUFFER_VIEW {
                BufferLocation: shadow.gpu(v.address),
                SizeInBytes: v.size.min(u32::try_from(shadow.left(v.address)).unwrap_or(u32::MAX)),
                Format: DXGI_FORMAT(v.format as i32),
            };
            let key = (view.BufferLocation, view.SizeInBytes, view.Format.0);
            if self.host_index != Some(key) {
                self.host_index = Some(key);
                // SAFETY: an open list; the view names a live host buffer.
                unsafe { l.IASetIndexBuffer(Some(&view)) };
            }
        }
        const RENDER_TARGET: u32 = 0x4;
        if !self.targets_synced {
            for &t in &self.targets {
                crate::list::queue_state(list, t as This, RENDER_TARGET);
            }
            self.targets_synced = true;
        }
        if self.depth != 0 {
            // A depth texture shaders also write: sync its twin before binding,
            // and only mark the colour twin behind if this draw can actually
            // write depth or stencil (depth-test-only draws leave it unchanged).
            let depth_writes = self.depth_state != DEPTH_READ && (p.writes_depth || p.writes_stencil);
            list.twin_use(self.depth as This, false, depth_writes);
            // A view that writes neither plane keeps the texture readable:
            // the depth read state, together with the shader read states
            // if this draw's shaders read the same texture (the write state
            // put it out of the state those views need, and a move to it
            // and back for every such draw).
            let state = if self.depth_state == DEPTH_READ {
                let (tested, read) = TESTED_DEPTH.get();
                if read && tested == self.depth {
                    DEPTH_READ | SHADER_RESOURCE
                } else {
                    DEPTH_READ
                }
            } else {
                DEPTH_WRITE
            };
            if state != self.last_depth_state {
                crate::list::queue_state(list, self.depth as This, state);
                self.last_depth_state = state;
            }
        }
        true
    }

    /// A descriptor a shader reads through a table: its host slot made if
    /// it changed, constant data copied, textures made readable.
    /// What draws and dispatches share: heaps, our root signature, the
    /// pipeline, and per stage the user data, root views and the
    /// descriptors its tables hold.
    /// False if the draw or dispatch must not run: a root SRV it reads
    /// could not be given a view.
    pub(crate) fn bind(&mut self, list: &HostList, p: &HostPipeline, compute: bool) -> bool {
        let _barrier_batch = crate::list::batch_state_barriers(list);
        #[cfg(feature = "diagnostics")]
        let mut mark = crate::copystat::stage_mark();
        let prof = crate::asked_for!("VICTORY_PROF_TABLES");
        let mut prof_t = prof.then(std::time::Instant::now);
        let l = &list.list;
        // Textures picked by index, before anything asks for them.
        self.early_textures(list, p, compute);
        if crate::host::walls_trace() {
            self.walls_census(p, compute);
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("bind.early_textures", &mut mark);
        // A list without a view heap: one of the title's for the views the
        // host itself puts into heap slots.
        if self.heaps[0] == 0
            && p.stages.iter().any(|s| !s.root_uavs.is_empty() || !s.root_srvs.is_empty())
            && let Some(heap) = crate::descriptor::lent_heap()
        {
            once!("a dispatch without a view heap that needs one gets the title's");
            self.heaps[0] = heap;
        }
        // Heaps first: a root signature with directly indexed heaps must be
        // set after them, with both a view heap and a sampler heap bound.
        if !self.host_heaps_set || self.host_heaps != self.heaps {
            let mut view_heap: Option<ID3D12DescriptorHeap> = None;
            let mut sampler_heap: Option<ID3D12DescriptorHeap> = None;
            for &h in &self.heaps {
                if h == 0 {
                    continue;
                }
                let title_heap = crate::descriptor::heap(h as This);
                if let Some(host_heap) = title_heap.host() {
                    if title_heap.samplers() {
                        sampler_heap = Some(host_heap.heap.clone());
                    } else {
                        view_heap = Some(host_heap.heap.clone());
                    }
                }
            }
            if view_heap.is_none() {
                view_heap = crate::host::host().and_then(|h| h.fallback_view_heap().cloned());
            }
            if sampler_heap.is_none() {
                sampler_heap = crate::host::host().and_then(|h| h.fallback_sampler_heap().cloned());
            }
            let mut heaps: [Option<ID3D12DescriptorHeap>; 2] = [None, None];
            let mut n_heaps = 0;
            if let Some(h) = view_heap {
                list.keep(&h);
                heaps[n_heaps] = Some(h);
                n_heaps += 1;
            }
            if let Some(h) = sampler_heap {
                list.keep(&h);
                heaps[n_heaps] = Some(h);
                n_heaps += 1;
            }
            if n_heaps > 0 {
                // SAFETY: an open list and shader-visible heaps.
                unsafe { l.SetDescriptorHeaps(&heaps[..n_heaps]) };
            }
            self.host_heaps = self.heaps;
            self.host_heaps_set = true;
            self.clear_all_host_roots();
        }
        // The depth target a draw only tests, for the views of it that the
        // draw's shaders read (`readable`).
        let tested = if !compute && self.depth_state == DEPTH_READ {
            self.depth
        } else {
            0
        };
        TESTED_DEPTH.set((tested, false));
        // A mesh pipeline is not left bound under a pipeline of another
        // kind (`crate::mesh_rest`); one the rest pipeline took the place of
        // is bound again, with its root signature (and the topology, which a
        // rest draw sets).
        if !p.mesh {
            crate::list::flush_state_barriers(list);
            list.leave_mesh();
        }
        self.rested(list);
        let root = p.root.as_raw() as usize;
        if self.host_roots[usize::from(compute)] != root {
            #[cfg(test)]
            {
                self.root_binds[usize::from(compute)] += 1;
            }
            // SAFETY: an open list and a live root signature.
            unsafe {
                if compute {
                    l.SetComputeRootSignature(&p.root);
                } else {
                    l.SetGraphicsRootSignature(&p.root);
                }
            }
            let side = usize::from(compute);
            self.host_roots[side] = root;
            self.host_root_va_mask[side] = 0;
            self.host_root_table_mask[side] = 0;
        }
        // By host object: a title pipeline released and another made at its
        // address is another host pipeline (the list keeps the old one).
        let pso_raw = p.pso.as_raw() as usize;
        if self.host_pipeline != pso_raw {
            // SAFETY: an open list and a live pipeline.
            unsafe { l.SetPipelineState(&p.pso) };
            self.host_pipeline = pso_raw;
            if p.mesh {
                list.mesh_bound();
            }
            // The title may release the pipeline before it submits the list.
            let rgen = list.reset_gen();
            if self.bound_psos_gen != rgen {
                self.bound_psos.clear();
                self.bound_psos_gen = rgen;
            }
            if self.bound_psos.insert(pso_raw) || crate::cardmeter::pipelines() {
                list.bind_pipeline(&p.name, &p.pso, &p.root);
            }
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("bind.heaps_root_pso", &mut mark);
        if let Some(t) = prof_t.as_mut() {
            DRAW_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            *t = std::time::Instant::now();
        }
        let mut bind_batch_ctx: Option<crate::descriptor::host::TableBatchContext> = None;
        for stage in &p.stages {
            let t = stage.translated();
            STORES.set(t.stores);
            IMAGE_STORES.set(t.image_stores);
            if t.stores && crate::picked::on() && crate::picked::picks(&stage.shader, &t.picks) {
                crate::picked::runs_in(list);
            }
            let made = self.tables_with_written(
                list,
                &t.tables,
                &t.written_uavs,
                compute,
                stage.needs_table_strides,
                &mut bind_batch_ctx,
            );
            STORES.set(true);
            IMAGE_STORES.set(true);
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("bind.tables", &mut mark);
            if let Some(t) = prof_t.as_mut() {
                DRAW_PROF[3].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                *t = std::time::Instant::now();
            }
            if made.iter().any(|m| m.1 == u32::MAX) {
                TABLE_SLOT_DROPS.fetch_add(1, Ordering::Relaxed);
                once!("a draw whose descriptor table found no free slots is dropped");
                return false;
            }
            if stage.shader.ambient.is_some() {
                self.ambient_tables.clear();
                self.ambient_tables.extend(made.iter().copied());
            }
            // What the shader stores through root views and raw addresses is
            // copied back into title memory afterwards.
            let writes = t.stores
                && !crate::pipeline::builder_quarantined(self.pipeline as This);
            // Title memory by address: what the shader finds it by.
            let mut r_t = prof.then(std::time::Instant::now);
            let memory = if t.host.root_srvs.contains(&victory_shader::emit::SLOT_MEMORY) {
                // Only through a store by address: what it stores through
                // views is declared with them.
                let use_ = if crate::pipeline::is_builder(self.pipeline as This) || writes && t.stores_by_address {
                    if let Some(b) = &mut self.batch {
                        b.anywhere = true;
                    }
                    crate::memory::Use::Builds { back: writes }
                } else {
                    crate::memory::Use::Reads
                };
                let Some(ready) = self.memory_ready(list, t, compute, use_) else {
                    once!("a shader that reads title memory by address without a view heap to hold its views: the draw is dropped");
                    return false;
                };
                Some(ready)
            } else {
                None
            };
            if let Some(rt) = r_t.as_mut() {
                ROOTS_PROF[0].fetch_add(rt.elapsed().as_nanos() as u64, Ordering::Relaxed);
                *rt = std::time::Instant::now();
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("bind.memory_ready", &mut mark);
            if let Some((param, dwords)) = stage.user_data {
                // (A root signature holds 64 dwords.)
                let mut room = [0u32; 64];
                let mut more = Vec::new();
                let values: &mut [u32] = match room.get_mut(..dwords as usize) {
                    Some(values) => values,
                    None => {
                        more.resize(dwords as usize, 0);
                        &mut more
                    }
                };
                for u in &t.host.user_data {
                    if let RootType::Other(kind) = u.root {
                        values[u.index as usize] =
                            self.host_word(compute, kind, u.slot, u.dword, memory.as_ref());
                        continue;
                    }
                    let fresh = if u.root == RootType::Table && !made.is_empty() {
                        made.iter().find(|m| m.0 == u.slot)
                    } else {
                        None
                    };
                    values[u.index as usize] = match fresh {
                        Some(&(_, offset)) => offset,
                        None => self.user_value(compute, u.slot, u.root, u.dword),
                    };
                }
                #[cfg(feature = "diagnostics")]
                {
                    self.user.clear();
                    self.user.extend_from_slice(values);
                }
                // SAFETY: an open list; `values` covers the parameter.
                unsafe {
                    if compute {
                        l.SetComputeRoot32BitConstants(param, dwords, values.as_ptr().cast(), 0);
                    } else {
                        l.SetGraphicsRoot32BitConstants(param, dwords, values.as_ptr().cast(), 0);
                    }
                }
            }
            if let Some(rt) = r_t.as_mut() {
                ROOTS_PROF[1].fetch_add(rt.elapsed().as_nanos() as u64, Ordering::Relaxed);
                *rt = std::time::Instant::now();
            }
            let mut hb_ns = 0u64;
            for (views, srv) in [(&stage.root_cbvs, false), (&stage.root_srvs, true)] {
                for &RootViewBinding { slot, param, biased } in views {
                    if srv && slot == victory_shader::emit::SLOT_MEMORY {
                        // Ours: the directory of title memory by address.
                        if let Some(m) = &memory {
                            self.set_root_srv(l, compute, param, m.directory);
                        }
                        continue;
                    }
                    if srv && slot == victory_shader::emit::SLOT_STRIDES {
                        // Ours, not the title's: the shader picks buffers
                        // from the view heap by an index it computes.
                        let hb_t = prof.then(std::time::Instant::now);
                        match self.heap_buffers(list) {
                            Some(gpu) => self.set_root_srv(l, compute, param, gpu),
                            None => once!("a shader picks buffers from a view heap that is not set"),
                        }
                        if let Some(ht) = hb_t {
                            hb_ns += ht.elapsed().as_nanos() as u64;
                        }
                        continue;
                    }
                    if srv && matches!(slot, victory_shader::emit::SLOT_TABLE_STRIDES | victory_shader::emit::SLOT_VIEW_ADDRESSES) {
                        // Reading descriptor metadata does not need the underlying buffers uploaded.
                        let offset = if slot == victory_shader::emit::SLOT_VIEW_ADDRESSES {
                            crate::descriptor::host::VIEW_ADDRESSES_OFFSET
                        } else {
                            0
                        };
                        match self.heap_strides(list).map(|gpu| gpu + offset) {
                            Some(gpu) => self.set_root_srv(l, compute, param, gpu),
                            None => {
                                once!("a shader reads descriptor metadata without a view heap set");
                                if slot == victory_shader::emit::SLOT_VIEW_ADDRESSES {
                                    return false;
                                }
                            }
                        }
                        continue;
                    }
                    if srv
                        && (victory_shader::emit::SLOT_TLAS_BASE
                            ..=victory_shader::emit::SLOT_TLAS_MAX)
                            .contains(&slot)
                    {
                        // Ours: a hardware-RT RayQuery TLAS SRV mapped from the
                        // title's descriptor table entry holding the console
                        // TLAS GPU VA.
                        let console_va = t
                            .host
                            .tlas_srvs
                            .iter()
                            .find(|&&(s, _, _)| s == slot)
                            .map(|&(_, table_slot, table_dword)| {
                                self.view_address(compute, table_slot, table_dword)
                            })
                            .unwrap_or(0);
                        crate::list::flush_state_barriers(list);
                        let gpu = crate::hwrt::tlas_gpu_va(list, console_va);
                        if gpu != 0 {
                            self.set_root_srv(l, compute, param, gpu);
                        } else {
                            once!(slot, "a hardware-RT shader requested a TLAS without an active DXR manager");
                        }
                        continue;
                    }
                    let tabled = srv && crate::pipeline::host::bounded_root_srvs();
                    let Some(&Root::View(address)) = self.roots_ref(compute).get(usize::from(slot))
                    else {
                        once!(slot, "a shader reads a root view the title did not set");
                        // A table left unset is undefined: a null view.
                        if tabled && !self.root_srv_table(list, None, param, compute, false) {
                            return false;
                        }
                        continue;
                    };
                    if tabled {
                        if !self.root_srv_table(list, Some(address), param, compute, biased) {
                            return false;
                        }
                        continue;
                    }
                    let cbv_t = prof.then(std::time::Instant::now);
                    let Some(mut gpu) = self.root_view(list, address, srv) else {
                        continue;
                    };
                    if let Some(ct) = cbv_t {
                        ROOTS_PROF[7].fetch_add(ct.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    }
                    if biased {
                        gpu -= u64::from(self.host_word(
                            compute,
                            victory_shader::emit::USER_VIEW_BIAS,
                            slot,
                            0,
                            None,
                        ));
                    }
                    if srv {
                        self.set_root_srv(l, compute, param, gpu);
                    } else {
                        self.set_root_cbv(l, compute, param, gpu);
                    }
                }
            }
            if let Some(rt) = r_t.as_mut() {
                let elapsed = rt.elapsed().as_nanos() as u64;
                if hb_ns > 0 {
                    ROOTS_PROF[2].fetch_add(hb_ns, Ordering::Relaxed);
                }
                ROOTS_PROF[3].fetch_add(elapsed.saturating_sub(hb_ns), Ordering::Relaxed);
                *rt = std::time::Instant::now();
            }
            for &RootViewBinding { slot, param, .. } in &stage.root_uavs {
                if slot == victory_shader::emit::SLOT_PAIR_MISSES {
                    // Ours: where a console wave's halves note a meeting that ran out.
                    if let Some(gpu) = crate::pairmiss::address() {
                        self.set_root_uav(l, compute, param, gpu);
                    }
                    continue;
                }
                if slot == victory_shader::emit::SLOT_MEET {
                    if let Some(gpu) = crate::host::bind_defrag_counter(&list.list)
                        && compute
                    {
                        self.set_root_uav(l, true, param, gpu);
                    }
                    continue;
                }
                if slot == victory_shader::emit::SLOT_FAULTS {
                    // Ours: where shaders note the pages they found empty.
                    if let Some(m) = &memory {
                        self.set_root_uav(l, compute, param, m.faults);
                    }
                    continue;
                }
                if slot == victory_shader::emit::SLOT_SAMPLED {
                    // Ours: where shaders mark the texture slots they read.
                    if let Some(gpu) = crate::sampled::gpu() {
                        self.set_root_uav(l, compute, param, gpu);
                    }
                    continue;
                }
                let address = match self.roots_ref(compute).get(usize::from(slot)) {
                    Some(&Root::View(address)) => Some(address),
                    _ => {
                        once!(slot, "a shader writes through a root view the title did not set");
                        None
                    }
                };
                let slot_writes = writes && t.written_uavs.writes_root_buffer(slot);
                if !self.root_uav(list, address, param, compute, slot_writes) {
                    return false;
                }
            }
            if let Some(rt) = r_t.as_mut() {
                ROOTS_PROF[4].fetch_add(rt.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("bind.roots", &mut mark);
            if let Some(t) = prof_t.as_mut() {
                DRAW_PROF[4].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                *t = std::time::Instant::now();
            }
        }
        true
    }

    /// Binds a root UAV: a raw unordered access view of the title buffer's
    /// host copy from `address` on, as a one-view table (a null view
    /// without an address, without a host copy shaders can write, or at an
    /// address not on 16 bytes), or as a root descriptor with
    /// `VICTORY_ROOT_SRV_DIRECT=1` (the dispatch is dropped then if there
    /// is nothing to bind). With `writes`, what the shader stored is copied
    /// back into title memory when the list has run. False if the draw
    /// must be dropped.
    /// shortcut: a root view has no size: the view, the refresh and the
    /// copy back cover all that is left of the title's buffer
    /// (`VICTORY_ROOT_UAV_MB` sets a limit for all three).
    fn root_uav(
        &mut self,
        list: &HostList,
        address: Option<u64>,
        param: u32,
        compute: bool,
        writes: bool,
    ) -> bool {
        static LIMIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let limit = *LIMIT.get_or_init(|| {
            std::env::var("VICTORY_ROOT_UAV_MB")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .map_or(u64::MAX, |mb| mb << 20)
        });
        let find = |a: u64| {
            let s = crate::shadow::find(a, 1)?;
            if !s.allow_uav() {
                once!("a root UAV of a buffer whose host copy shaders cannot write");
                return None;
            }
            Some(s)
        };
        let pipeline = self.pipeline;
        let ready = |a: u64, s: &std::sync::Arc<crate::shadow::Shadow>| {
            let len = s.left(a).min(limit);
            s.refresh(list, a, len);
            if writes {
                s.shader_writes(list, a, len, pipeline);
            }
        };
        if !crate::pipeline::host::bounded_root_srvs() {
            let Some((a, s)) = address.and_then(|a| Some((a, find(a)?))) else {
                once!("a root UAV with nothing to bind: the draw is dropped");
                return false;
            };
            ready(a, &s);
            // From the 16 bytes below: the shader adds the rest.
            let gpu = s.gpu(a) - (s.offset(a) & 15);
            self.set_root_uav(&list.list, compute, param, gpu);
            return true;
        }
        let Some((heap, host)) = self.current_view_heap() else {
            once!("a root UAV without a bound view heap: the draw is dropped");
            return false;
        };
        let key = (std::ptr::from_ref(heap) as usize, address.unwrap_or(0));
        let index = if let Some(entry) = self.root_uav_slots.get_mut(&key) {
            if let Some((a, s)) = address.zip(entry.shadow.as_ref()) {
                let cur = list.write_epoch();
                let len = s.left(a).min(limit);
                if entry.ready_epoch != cur {
                    s.refresh(list, a, len);
                    entry.ready_epoch = cur;
                }
                if writes && (!crate::host::declare_once() || entry.uav_written_epoch != cur) {
                    s.shader_writes(list, a, len, pipeline);
                    entry.uav_written_epoch = list.write_epoch();
                }
            }
            entry.index
        } else {
            let shadow = address.and_then(|a| find(a).map(|s| (a, s)));
            let Some(index) = self.alloc_dynamic(key.0, host, 1) else {
                return false;
            };
            let mut ready_epoch = 0;
            let mut uav_written_epoch = 0;
            if let Some((a, s)) = &shadow {
                let offset = s.offset(*a);
                // Raw views start on 16 bytes: from the 16 bytes
                // below, and the shader adds the rest to its offsets
                // (`victory_shader::emit::USER_VIEW_BIAS`). (An address
                // not on 16 bytes got a null view at first: the
                // builder's counters are at such addresses.)
                let bias = offset & 15;
                host.raw_uav_batched(index, s, offset - bias, s.left(*a).min(limit) + bias);
                let cur = list.write_epoch();
                ready(*a, s);
                ready_epoch = cur;
                if writes {
                    uav_written_epoch = list.write_epoch();
                }
            } else {
                host.null_raw_uav_at(index);
            }
            self.root_uav_slots.insert(
                key,
                RootSlot {
                    index,
                    shadow: shadow.map(|(_, s)| s),
                    ready_epoch,
                    uav_written_epoch,
                },
            );
            index
        };
        let handle = host.gpu_handle(index);
        self.set_root_table(&list.list, compute, param, handle);
        true
    }

    /// Binds a root SRV as a one-view table
    /// ([`crate::pipeline::host::bounded_root_srvs`]): a raw view of the
    /// title buffer's host copy from `address` to the copy's end, or a null
    /// view (no address, no host copy, or an address not on 16 bytes). One
    /// dynamic slot per address per list, given back with the list's
    /// others. False if no slot could be had or no view heap is bound.
    fn root_srv_table(
        &mut self,
        list: &HostList,
        address: Option<u64>,
        param: u32,
        compute: bool,
        biased: bool,
    ) -> bool {
        let Some((heap, host)) = self.current_view_heap() else {
            once!("a root SRV without a bound view heap: the draw is dropped");
            return false;
        };
        // A view that begins early is another view than one that does not
        // (title addresses stay below bit 63).
        let key = (
            std::ptr::from_ref(heap) as usize,
            address.unwrap_or(0) | u64::from(biased) << 63,
        );
        if crate::descriptor::host::shared_root_srv_enabled() {
            let cur = list.write_epoch();
            if let Some(&(slot, ready_epoch)) = self.shared_root_ready.get(&key)
                && ready_epoch == cur
            {
                let handle = host.gpu_handle(slot);
                self.set_root_table(&list.list, compute, param, handle);
                return true;
            }
            if let Some(slot) = host.with_shared_root_srv(address, biased, |slot, shadow| {
                if let Some((a, s)) = address.zip(shadow) {
                    s.refresh(list, a, s.left(a));
                }
                slot
            }) {
                self.shared_root_ready.insert(key, (slot, cur));
                let handle = host.gpu_handle(slot);
                self.set_root_table(&list.list, compute, param, handle);
                return true;
            }
        }
        let index = if let Some(entry) = self.root_srv_slots.get_mut(&key) {
            // As for root descriptors (`root_view`): all that is left of the
            // buffer is brought up to date. The first 1 MiB only left what lay
            // past it stale (most mesh vertex streams reach further).
            if let Some((a, s)) = address.zip(entry.shadow.as_ref()) {
                let cur = list.write_epoch();
                if entry.ready_epoch != cur {
                    s.refresh(list, a, s.left(a));
                    entry.ready_epoch = cur;
                }
            }
            entry.index
        } else {
            let prof = crate::asked_for!("VICTORY_PROF_TABLES");
            let ft = prof.then(std::time::Instant::now);
            let shadow = address
                .filter(|&a| a != 0)
                .and_then(|a| crate::shadow::find(a, 1).map(|s| (a, s)));
            if let Some(t) = ft {
                ROOTS_PROF[5].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            let Some(index) = self.alloc_dynamic(key.0, host, 1) else {
                return false;
            };
            let rt = prof.then(std::time::Instant::now);
            let mut ready_epoch = 0;
            match &shadow {
                Some((a, s)) => {
                    let offset = s.offset(*a);
                    if biased {
                        // From the 16 bytes below; the shader adds the
                        // rest (`victory_shader::emit::USER_VIEW_BIAS`).
                        let bias = offset & 15;
                        host.raw_srv_batched(index, s, offset - bias, s.left(*a) + bias);
                    } else if offset.is_multiple_of(16) {
                        host.raw_srv_batched(index, s, offset, s.left(*a));
                    } else {
                        // Raw views start on 16 bytes; one from the
                        // aligned start would shift every read.
                        once!(
                            address = format_args!("{a:#x}"),
                            "a root SRV not on 16 bytes reads zeros"
                        );
                        host.null_raw_batched(index);
                    }
                    let cur = list.write_epoch();
                    s.refresh(list, *a, s.left(*a));
                    ready_epoch = cur;
                }
                None => host.null_raw_batched(index),
            }
            if let Some(t) = rt {
                ROOTS_PROF[6].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            self.root_srv_slots.insert(
                key,
                RootSlot {
                    index,
                    shadow: shadow.map(|(_, s)| s),
                    ready_epoch,
                    uav_written_epoch: 0,
                },
            );
            index
        };
        let handle = host.gpu_handle(index);
        self.set_root_table(&list.list, compute, param, handle);
        true
    }

    /// [`root_view`] for a root CBV or SRV at `address`, skipping redundant
    /// `shadow::find` + `s.refresh` calls within the same list write epoch for
    /// aligned direct-shadow bindings.
    fn root_view(&mut self, list: &HostList, address: u64, srv: bool) -> Option<u64> {
        #[cfg(feature = "diagnostics")]
        let skip_cache = crate::book::on();
        #[cfg(not(feature = "diagnostics"))]
        let skip_cache = false;
        let cur = list.write_epoch();
        if !skip_cache
            && let Some(&(gpu, epoch)) = self.root_view_cache.get(&(address, srv))
            && epoch == cur
        {
            return Some(gpu);
        }
        let (gpu, direct_len) = root_view_len(list, address, srv)?;
        if !skip_cache && direct_len.is_some() {
            self.root_view_cache.insert((address, srv), (gpu, cur));
        }
        Some(gpu)
    }

    /// For a shader that picks buffers from the view heap by an index it
    /// computes (SM 6.6 dynamic resources): the GPU address of the heap's
    /// table of element strides, with every buffer view of the heap given
    /// its host slot and its memory brought up to date when `list` is
    /// submitted. Tables tell us which views a draw reads; nothing tells
    /// us which of the heap's a computed index names, so all of them are
    /// made ready, once per list.
    /// shortcut: the buffers are read, not written: what such a shader
    /// writes through a picked unordered access view stays in the host
    /// copy. A list refreshes them where it first runs such a shader;
    /// title writes recorded later in the same list are not seen.
    fn heap_buffers(&mut self, list: &HostList) -> Option<u64> {
        let rgen = list.reset_gen();
        if self.heap_buffers_ready.0 == rgen && self.heap_buffers_ready.1 == self.heaps {
            return Some(self.heap_buffers_ready.2);
        }
        let heap = self
            .heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| !h.samplers())?;
        let host = heap.host()?;
        let gpu = host.strides_gpu()?;
        self.heap_buffers_ready = (rgen, self.heaps, gpu);
        // Stride buffers have aligned GPU addresses. Tag the list key so it
        // is distinct from aligned guest resource pointers.
        if !list.first_use(gpu as usize | 1) {
            return Some(gpu);
        }
        // The list may outlive the title's heap object, which owns the table.
        if let Some(buffer) = host.strides_buffer() {
            list.keep(buffer);
        }
        // The pass itself once per frame: per list it ran up to 51 times a
        // frame over 81,000 views and 4,100 host copies, 18 s of every
        // frame (2026-11-24, run 11).
        // shortcut: what the title writes into such buffers between lists
        // of one frame is seen a frame late.
        let frame = crate::frame::current();
        if host.buffer_frame.swap(frame, Ordering::Relaxed) == frame {
            return Some(gpu);
        }
        let started = std::time::Instant::now();
        let mut stage = crate::timeline::span("the heap pass: begun, or done here");
        let at = std::ptr::from_ref(heap) as usize;
        list.refreshes_coming(move || {
            crate::descriptor::with_heap(at, |heap| {
                // The list retains the original stride buffer. A newly
                // allocated heap at the same CPU address has another one.
                heap.host().filter(|h| h.strides_gpu() == Some(gpu)).map(|h| heap_buffer_pass(heap, h, frame))
            })
                .flatten()
                .unwrap_or_else(|| std::sync::Arc::new(crate::host::aside::ComingBundle::default()))
        });
        #[cfg(feature = "diagnostics")]
        let refreshed = std::time::Instant::now();
        stage.next("the heap pass: textures");
        if async_heap_textures() {
            host.texture_views_remade();
            host.texture_slots_flip();
            wake_async_heap_textures(at, gpu);
        } else {
            let _ = self.heap_textures(list, heap, host, None);
        }
        stage.end();
        #[cfg(feature = "diagnostics")]
        HEAP_SPLIT[2].fetch_add(refreshed.elapsed().as_nanos() as u64, Ordering::Relaxed);
        HEAP_BUFFER_PASSES.fetch_add(1, Ordering::Relaxed);
        HEAP_BUFFER_MICROS.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        crate::cores::log::note(crate::cores::log::HEAP, started.elapsed().as_micros() as u64);
        Some(gpu)
    }

    /// The GPU address of the bound view heap's stride/kind table without
    /// running the bindless heap buffer/texture sweep (for shaders that only
    /// inspect descriptors already mirrored via their descriptor tables).
    fn heap_strides(&mut self, list: &HostList) -> Option<u64> {
        let rgen = list.reset_gen();
        if self.heap_strides_ready.0 == rgen && self.heap_strides_ready.1 == self.heaps {
            return Some(self.heap_strides_ready.2);
        }
        let heap = self
            .heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| !h.samplers())?;
        let host = heap.host()?;
        let gpu = host.strides_gpu()?;
        self.heap_strides_ready = (rgen, self.heaps, gpu);
        // Tag bit 1 (distinct from `heap_buffers`'s `| 1` and aligned guest pointers).
        if list.first_use(gpu as usize | 2)
            && let Some(buffer) = host.strides_buffer()
        {
            list.keep(buffer);
        }
        Some(gpu)
    }

    /// Ensures textures claimed by background copy-queue uploads
    /// (`VICTORY_UPLOAD_AHEAD=1`) or deferred behind the `neutral()` gray
    /// stand-in (`VICTORY_SHOW_AFTER=1` / `shows_other`) have finished
    /// uploading and flipped to their real descriptors before a one-shot
    /// decoration bake draw samples them.
    fn flush_for_bake(
        &self,
        list: &HostList,
        host: &crate::descriptor::host::HostHeap,
        mut sync: Option<&mut BakeSync>,
    ) {
        static RESCUED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
        let drained = crate::texture::ahead::drain();
        let mut settled = false;
        let mut flipped = 0usize;
        for _ in 0..4 {
            let need_settle = host.needs_gpu_settle_for_bake();
            if need_settle {
                settled = true;
                crate::host::settle_for_fence();
            }
            flipped += host.texture_views_remade();
            flipped += host.texture_slots_flip();
            if !need_settle || !host.needs_gpu_settle_for_bake() {
                break;
            }
        }
        let pending = host.take_pending_list_flips();
        let mut promoted = 0usize;
        if !pending.is_empty() {
            let this_list = (std::ptr::from_ref(list) as usize, list.epoch());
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
            for item in pending {
                let (origin, index, handle, key) = (item.origin, item.index(), item.handle(), item.key());
                if !host.slot_still_at(handle, key) {
                    continue;
                }
                let Some(view) = crate::descriptor::view(handle) else {
                    continue;
                };
                if let View::Placed(_, resource, desc) = &view {
                    let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                    let len = crate::resource::placed_bytes(resource).unwrap_or(1);
                    if crate::texture::mapped_bytes(address as *const u8, len as usize) == 0 {
                        host.restore_pending_list_flip(item);
                        continue;
                    }
                }
                if sync.is_some() || origin != this_list {
                    let placed = crate::descriptor::host::placed_texture(&view);
                    if let Some(&View::Shader(resource, _)) = placed.as_ref().or(Some(&view)) {
                        let resource = resource as This;
                        let texture = crate::resource::host_resource(resource);
                        let title_fills = texture.is_some_and(crate::texture::title_written);
                        let first = match (&placed, &view) {
                            (Some(_), View::Placed(_, _, desc)) => crate::resource::first_mip(desc),
                            _ => 0,
                        };
                        if let (Some(sync), Some(copy)) = (sync.as_deref_mut(), crate::resource::host_copy(resource)) {
                            sync.keep.push(copy);
                        }
                        if title_fills
                            && !crate::texture::ahead::there(resource)
                            && (sync.is_some() || !crate::texture::unchanged(resource, first))
                        {
                            let was_staged = crate::texture::is_staged(resource);
                            let _ = crate::residency::take_staging_deferred();
                            readable(list, sampled.kind, &view);
                            let failed = crate::residency::take_staging_deferred() || crate::residency::upload_refused();
                            if !was_staged {
                                crate::texture::unstage(resource);
                            }
                            if failed {
                                host.restore_pending_list_flip(item);
                                continue;
                            }
                        }
                    }
                }
                if let Some(sync) = sync.as_deref_mut() {
                    sync.publish.push((index, handle, key));
                } else {
                    let _ = host.mirror(index, handle, true);
                }
                promoted += 1;
            }
        }
        if drained > 0 || settled || flipped > 0 || promoted > 0 {
            let n = RESCUED[0].fetch_add(1, Ordering::Relaxed) + 1;
            let all_drained = RESCUED[1].fetch_add(drained as u64, Ordering::Relaxed) + drained as u64;
            let all_flipped = RESCUED[2].fetch_add(flipped as u64, Ordering::Relaxed) + flipped as u64;
            let all_promoted = RESCUED[3].fetch_add(promoted as u64, Ordering::Relaxed) + promoted as u64;
            if n.is_power_of_two() {
                tracing::info!(
                    frame = crate::frame::current(),
                    flushes = n,
                    drained_ahead = all_drained,
                    flipped = all_flipped,
                    promoted_from_lists = all_promoted,
                    settled,
                    "flushed deferred texture stand-ins before decoration bake"
                );
            }
        }
    }

    /// Whether a graphics draw is a one-shot texture compositor / decoration
    /// bake whose bindless texture inputs must be flushed and up to date
    /// before recording the draw. Matches known bake pixel/geometry shaders
    /// and structurally detects depth-less 4+ MRT square atlas bakes
    /// (`>= 512x512`) so unseen NPC/head/clothing shader permutations never
    /// bake `neutral()` or `null` stand-ins into permanent ped textures.
    fn is_bake_draw(&self, p: &HostPipeline) -> bool {
        p.is_bake_shader || self.targets_square_mrt4
    }

    /// The title slots a draw of the title's bake can pick textures from.
    ///
    /// The bake programs (`PS_BakeDecorations_*`, `PS_DecorationBlend_*`,
    /// from their native code) name no texture in a table: the skin's own
    /// texture is the heap slot at byte 0x20 of the constants at table 1,
    /// and each decoration's textures are slots named in its record of the
    /// structured buffer at table 1 (304 bytes a record), the records from
    /// the one the constants hold at 0x78 to the one at 0x7c. So: every
    /// word of the draw's constants (root and table) and of the records of
    /// its buffers that is the number of a slot holding a texture view. The
    /// records of a buffer are those the constants' words at 0x78 and 0x7c
    /// name when they make a range of a few records inside it; else its
    /// first 64 KiB. A word that is a slot number by chance costs one look
    /// at that texture's memory (and its upload if the card's copy is not
    /// what that memory holds).
    fn bake_sources(&self, p: &HostPipeline, heap: &crate::descriptor::Heap) -> Vec<u32> {
        const MOST_BYTES: u64 = 64 << 10;
        let read = |address: u64, len: u64, words: &mut Vec<u32>| {
            let mut bytes = vec![0u8; (len.min(MOST_BYTES) as usize) & !3];
            if !bytes.is_empty() && crate::host::read_into(address as *const u8, &mut bytes) {
                words.extend(bytes.chunks_exact(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])));
            }
        };
        let roots = self.roots_ref(false);
        let entry = |slot: u8, dwords: u32| -> Option<View> {
            let Some(Root::Table(table)) = roots.get(usize::from(slot)) else {
                return None;
            };
            crate::descriptor::view(table + u64::from(dwords) * 4)
        };
        let mut words = Vec::new();
        // (Vertex or mesh stage, then the pixel stage: the one that samples.)
        let last = p.stages.len().saturating_sub(1);
        for (i, stage) in p.stages.iter().enumerate() {
            let t = stage.translated();
            // Constants first: they say which records the buffers' are.
            let mut range = None;
            for u in t.used.iter().filter(|u| u.root == RootType::Table && u.kind == ResourceType::Cbv) {
                let Some(View::Constant(address, size)) = entry(u.slot, u.table_offset_dwords) else {
                    continue;
                };
                let from = words.len();
                read(address, u64::from(size), &mut words);
                range = bake_record_range(&words[from..]).or(range);
            }
            for u in t.used.iter().filter(|u| u.root == RootType::Constants) {
                if let Some(Root::Constants(constants)) = roots.get(usize::from(u.slot)) {
                    words.extend_from_slice(constants);
                }
            }
            // The pixel stage's buffers alone: a mesh stage's are vertices and
            // meshlets, whose small integers would name slots by the hundred.
            if i != last {
                continue;
            }
            for u in t.used.iter().filter(|u| u.root == RootType::Table && u.kind == ResourceType::Srv) {
                let Some((address, len)) = entry(u.slot, u.table_offset_dwords)
                    .as_ref()
                    .and_then(crate::descriptor::host::buffer_range)
                else {
                    continue;
                };
                let stride = u64::from(u.stride);
                match range {
                    Some((first, end)) if stride > 0 && u64::from(end) * stride <= len => {
                        let at = u64::from(first) * stride;
                        read(address + at, u64::from(end - first) * stride, &mut words);
                    }
                    _ => read(address, len, &mut words),
                }
            }
        }
        // (Not a null view: slot 1 and others hold views of no resource,
        // which small numbers among the words name all the time; they were
        // the "failed" sources of the first runs, 588 of 3,720.)
        bake_candidates(words, |w| {
            heap.handle(w).and_then(crate::descriptor::view).as_ref().is_some_and(|view| {
                crate::descriptor::host::is_texture_view(view) && !matches!(view, View::Shader(0, _))
            })
        })
    }

    /// Before a draw of the title's bake: every slot it can pick a texture
    /// from ([`State::bake_sources`]) shows that texture as title memory
    /// holds it now, whatever the pass over the queue got to. That pass
    /// serves due slots newest write first within a budget, refuses new
    /// host copies while the card has no room (and holds such slots back
    /// for about four seconds), and does not look at a slot it served
    /// before unless something told of a change: a bake that ran with one
    /// of its sources missed baked that slot's stand-in (another texture of
    /// the same kind, `VICTORY_KEEP_SHOWN`) or the texture's old bytes, for
    /// good. Here, a source whose host slot is not made from its present
    /// view, or whose host copy was not filled from the bytes its memory
    /// holds now (`crate::texture::unchanged`), is uploaded on `list` (the
    /// bake's own, run before the bake) whatever the card's room and the
    /// pass's budget, and published with the others in `sync`. Returns
    /// the counts for the line ([`BAKE_SOURCES`]). `VICTORY_BAKE_SOURCES=0`:
    /// not done (only the pass, as before).
    fn bring_bake_sources(
        &self,
        list: &HostList,
        p: &HostPipeline,
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
        sync: &mut BakeSync,
    ) -> Option<[u64; BAKE_SOURCE_COUNTS]> {
        let mut n = [0u64; BAKE_SOURCE_COUNTS];
        n[0] = 1;
        for index in self.bake_sources(p, heap) {
            let Some(handle) = heap.handle(index) else { continue };
            let Some((view, key)) = host.prepare_bake_slot(index, handle) else { continue };
            n[1] += 1;
            let placed = crate::descriptor::host::placed_texture(&view);
            let resource = match placed.as_ref().or(Some(&view)) {
                Some(&View::Shader(resource, _)) => resource as This,
                _ => continue,
            };
            let mut first = 0;
            if let View::Placed(false, desc_words, desc) = &view {
                let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                first = crate::resource::first_mip(desc);
                let len = crate::resource::placed_bytes_from(desc_words, first).unwrap_or(1);
                if crate::texture::mapped_bytes(address as *const u8, len as usize) == 0 {
                    // Not there (yet): what the console reads there is no
                    // texture either.
                    n[6] += 1;
                    continue;
                }
            }
            let shown = host.texture_slot_made_from(index, handle);
            let had_copy = crate::resource::made_copy(resource).is_some();
            let Some(texture) = crate::resource::host_resource(resource) else {
                // The host refused it (its creation failed).
                n[8] += 1;
                bake_source_failed(index, &view, "the host has no copy of it (refused)");
                continue;
            };
            // A view placed in the memory of a texture the host writes, in
            // another format (`crate::resource::alias_of`): `readable`
            // copies that texture's texels into it on the host, no upload.
            // (Lighting tables read as R9G9B9E5: 6 to 13 sources a run were
            // counted as failed for want of an upload.)
            if crate::resource::is_aliased(resource) {
                readable(list, ResourceType::Srv, &view);
                n[if shown { 2 } else { 5 }] += 1;
                if !shown {
                    sync.publish.push((index, handle, key));
                }
                continue;
            }
            if !crate::texture::title_written(texture) || crate::texture::host_wrote(resource as usize) {
                // A texture the host renders to, writes or copied into: its
                // contents are the host's own; the slot only has to show it.
                if shown {
                    n[2] += 1;
                } else {
                    n[5] += 1;
                    sync.publish.push((index, handle, key));
                }
                continue;
            }
            if shown && crate::texture::unchanged(resource, first) {
                n[2] += 1;
                continue;
            }
            // Why it is not what the bake must read: the slot shows
            // another view; the texture has no host copy yet; its host copy
            // holds other bytes than its memory now.
            n[if !shown { 3 } else if !had_copy { 4 } else { 7 }] += 1;
            // The pass recorded its upload on this list already (with
            // `BAKING`: read exactly at submission): nothing more to do.
            if crate::texture::upload_listed(list, resource, first) {
                sync.publish.push((index, handle, key));
                continue;
            }
            let was_staged = crate::texture::is_staged(resource);
            let _ = crate::residency::take_staging_deferred();
            crate::texture::UPLOAD_STAGED.set(false);
            readable(list, ResourceType::Srv, &view);
            let why = if crate::residency::take_staging_deferred() {
                Some("its staging buffer was deferred")
            } else if crate::residency::upload_refused() {
                Some("uploads are refused for a moment after the host ran out of memory")
            } else if !crate::texture::UPLOAD_STAGED.get() {
                Some("no upload was recorded (no console layout, an XOR mode, or no staging buffer)")
            } else {
                None
            };
            if !was_staged {
                crate::texture::unstage(resource);
            }
            if let Some(why) = why {
                n[8] += 1;
                bake_source_failed(index, &view, why);
                continue;
            }
            if let Some(copy) = crate::resource::host_copy(resource) {
                sync.keep.push(copy);
            }
            sync.publish.push((index, handle, key));
        }
        Some(n)
    }

    /// Runs the pass that uploads textures picked by index
    /// ([`State::heap_textures`]) where nothing has asked for it yet
    /// ([`early_budgets`]): once a frame for a few milliseconds, at the
    /// frame's first draw with a view heap set, and with a larger budget
    /// of its own before every draw whose pixel shader is one of the
    /// title's bake programs. For decoration bakes, uploads run synchronously
    /// on a dedicated internal command list and descriptors are published only
    /// after the GPU copy finishes so concurrent `VICTORY_THIN=1` lists can
    /// never submit a bake draw ahead of its texture uploads.
    fn early_textures(&self, list: &HostList, p: &HostPipeline, compute: bool) {
        let (early_ms, bake_ms) = early_budgets();
        if compute {
            return;
        }
        let is_bake = self.is_bake_draw(p);
        static FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
        // The milliseconds this frame's bake draws have taken so far: a
        // frame has several, and together they get `bake_ms`.
        static BAKED_MS: AtomicU64 = AtomicU64::new(0);
        let frame = crate::frame::current();
        let first = if !is_bake {
            if early_ms == 0 || FRAME.load(Ordering::Relaxed) == frame {
                return;
            }
            if FRAME.swap(frame, Ordering::Relaxed) == frame {
                return;
            }
            BAKED_MS.store(0, Ordering::Relaxed);
            true
        } else {
            let f = FRAME.load(Ordering::Relaxed) != frame
                && FRAME.swap(frame, Ordering::Relaxed) != frame;
            if f {
                BAKED_MS.store(0, Ordering::Relaxed);
            }
            f
        };
        let Some(heap) = self
            .heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| !h.samplers())
        else {
            return;
        };
        let Some(host) = heap.host() else {
            return;
        };
        // Once gameplay has begun (`heap_buffers` already runs `heap_textures`
        // every frame via `buffer_frame`), stop running the pre-world loading
        // `early_textures` pass twice per frame (still keep bake passes active).
        if !is_bake && host.buffer_frame.load(Ordering::Relaxed) != 0 {
            return;
        }
        if is_bake {
            let _bake_guard = BakeActiveGuard::enter();
            let began = std::time::Instant::now();
            let mut bake_slot = BAKE_UPLOAD.lock().unwrap_or_else(|e| e.into_inner());
            let gpu = crate::host::host();
            if bake_slot.is_none()
                && let Some(gpu) = gpu
            {
                match gpu.new_list() {
                    Ok(upload_list) => *bake_slot = Some(BakeList(upload_list)),
                    Err(e) => tracing::warn!(error = %e, "no host list for synchronous bake uploads"),
                }
            }
            if let (Some(gpu), Some(BakeList(bake_list))) = (gpu, bake_slot.as_ref()) {
                let mut sync = BakeSync { publish: Vec::new(), keep: Vec::new() };
                crate::texture::BAKING.set(true);
                self.flush_for_bake(bake_list, host, Some(&mut sync));
                let left = bake_ms.saturating_sub(BAKED_MS.load(Ordering::Relaxed));
                let run_pass = left > 0
                    && (first
                        || {
                            let (writes, noted) = host.texture_news();
                            noted || BAKE_SERVED.load(Ordering::Relaxed) != writes + 1
                        });
                let mut served = false;
                if run_pass {
                    let n = EARLY_TEXTURE_PASSES[1].fetch_add(1, Ordering::Relaxed) + 1;
                    if n.is_power_of_two() {
                        let [slots, due, ..] = HEAP_TEXTURES_QUEUE.each_ref().map(|c| c.load(Ordering::Relaxed));
                        tracing::info!(
                            frame,
                            bakes = n,
                            queued_at_the_last_pass = slots,
                            due_at_the_last_pass = due,
                            uploaded_so_far = HEAP_TEXTURES.load(Ordering::Relaxed),
                            "a draw of the title's decoration bake: textures picked by index are uploaded synchronously first (VICTORY_BAKE_TEXTURES_MS=0: not)"
                        );
                    }
                    BAKE_SERVED.store(0, Ordering::Relaxed);
                    PASS_BUDGET.set(Some((left, 2 << 30, true)));
                    served = self.heap_textures(bake_list, heap, host, Some(&mut sync));
                    PASS_BUDGET.set(None);
                }
                // Whatever the pass got to: the slots this very draw picks
                // from are what title memory holds (still uploading with
                // `BAKING`, on the bake's own list).
                if let Some(n) = self.bring_bake_sources(bake_list, p, heap, host, &mut sync) {
                    note_bake_sources(frame, n);
                }
                crate::texture::BAKING.set(false);
                if bake_list.has_recorded_work() {
                    bake_list.close();
                    gpu.execute_sync_internal(bake_list);
                    bake_list.reset();
                } else if !sync.publish.is_empty() {
                    crate::host::settle_for_fence();
                }
                for (index, handle, key) in sync.publish {
                    let _ = host.publish_uploaded_slot(index, handle, key);
                }
                host.texture_views_remade();
                host.texture_slots_flip();
                drop(sync.keep);
                if run_pass && served {
                    BAKE_SERVED.store(host.texture_news().0 + 1, Ordering::Relaxed);
                }
                BAKED_MS.fetch_add(began.elapsed().as_millis() as u64, Ordering::Relaxed);
                return;
            }
            // Fallback when no host GPU list can be created (e.g. headless tests).
            crate::texture::BAKING.set(true);
            self.flush_for_bake(list, host, None);
            crate::texture::BAKING.set(false);
            let left = bake_ms.saturating_sub(BAKED_MS.load(Ordering::Relaxed));
            if left == 0 {
                return;
            }
            if !first {
                let (writes, noted) = host.texture_news();
                if !noted && BAKE_SERVED.load(Ordering::Relaxed) == writes + 1 {
                    return;
                }
            }
            EARLY_TEXTURE_PASSES[1].fetch_add(1, Ordering::Relaxed);
            PASS_BUDGET.set(Some((left, 2 << 30, true)));
            crate::texture::BAKING.set(true);
            let _ = self.heap_textures(list, heap, host, None);
            crate::texture::BAKING.set(false);
            PASS_BUDGET.set(None);
            BAKED_MS.fetch_add(began.elapsed().as_millis() as u64, Ordering::Relaxed);
            return;
        }
        let budget = if first && early_ms > 0 {
            (early_ms, 64 << 20)
        } else {
            return;
        };
        if async_heap_textures()
            && let Some(gpu) = host.strides_gpu()
        {
            host.texture_views_remade();
            host.texture_slots_flip();
            wake_async_heap_textures(std::ptr::from_ref(heap) as usize, gpu);
            return;
        }
        EARLY_TEXTURE_PASSES[0].fetch_add(1, Ordering::Relaxed);
        PASS_BUDGET.set(Some((budget.0, budget.1, false)));
        let _ = self.heap_textures(list, heap, host, None);
        PASS_BUDGET.set(None);
    }

    /// The queue's side of the card accounting line
    /// (`crate::resource::card_accounting`, which says what the line
    /// holds): the slots that are due, by what their texture has on the
    /// card. Off unless `VICTORY_CARD_ACCOUNTING=1`; then at the first pass
    /// that finds the card without room, and every five seconds after it.
    /// Nothing is made, uploaded or counted as used here. For 18,000 due
    /// slots: 18,000 looks at a title slot and at the texture it views, a
    /// lock each, some milliseconds of the thread that records the frame.
    fn card_accounting(
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
        frame: u64,
        room: bool,
    ) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("VICTORY_CARD_ACCOUNTING").is_some_and(|v| v == "1")) {
            return;
        }
        // When the next line is due (0: none yet, the card has had room).
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let now = crate::host::now_ms().max(1);
        let next = NEXT.load(Ordering::Relaxed);
        // (With levels on demand the card may never be without room: the
        // lines then start with the first texture made that way.)
        let by_level = crate::tiles::STATS[4].load(Ordering::Relaxed) > 0;
        let due_now = if next == 0 { !room || by_level } else { now >= next };
        if !due_now || NEXT.compare_exchange(next, now + 5000, Ordering::Relaxed, Ordering::Relaxed).is_err() {
            return;
        }
        // Due slots; of them uploaded before; of them viewing nothing the
        // title fills; and the textures (each once) whose host copy is
        // alive, with their bytes on the card.
        let mut due = [0u64; 5];
        // Textures (each once) that never had a host copy, and ones whose
        // host copy was let go: where their memory is, and its bytes.
        let (mut never, mut gone) = (Vec::new(), Vec::new());
        let mut seen = std::collections::BTreeSet::new();
        for (index, uploaded) in host.texture_slots_all_due(frame) {
            due[0] += 1;
            due[1] += u64::from(uploaded);
            let state = match heap.handle(index).and_then(crate::descriptor::view) {
                Some(View::Placed(false, resource, desc)) if resource[0] != 1 => {
                    let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                    match crate::resource::placed_known(address, &resource) {
                        Some(texture) => crate::resource::copy_state(texture),
                        // No title texture was made for it: the pass never
                        // got as far as making one.
                        None => Some((0, crate::resource::placed_bytes(&resource).unwrap_or(0), address)),
                    }
                }
                Some(View::Shader(object, _)) if crate::resource::title_fills(object as This) => {
                    crate::resource::copy_state(object as This)
                }
                _ => None,
            };
            let Some((state, bytes, memory)) = state else {
                due[2] += 1;
                continue;
            };
            if !seen.insert(memory) {
                continue;
            }
            match state {
                2 => {
                    due[3] += 1;
                    due[4] += bytes;
                }
                1 => gone.push((memory, bytes)),
                _ => never.push((memory, bytes)),
            }
        }
        crate::resource::card_accounting(room, due, never, gone);
    }

    /// The texture side of [`State::heap_buffers`]: textures the title fills
    /// itself (streamed pages, layout-library copies) whose views sit in the
    /// view heap are created (placed textures have no host texture until
    /// something reads them) and uploaded, as a table read would do, for
    /// shaders that pick them by a computed index. Within a budget of bytes
    /// per frame and in all; the rest waits for later lists and frames.
    /// The most recently written slots first (`TextureQueue::due`); slots
    /// draws read through tables are not in the queue.
    /// shortcut: uploaded once, and again only when the title rewrites the
    /// slot. A placed texture not all mapped yet is uploaded with what is
    /// there and looked at again (1, 2, 4, ... frames later, at most about
    /// a second): uploaded again when more of it is mapped. Pages mapped
    /// in place of others, and contents changed with no descriptor write,
    /// are missed (hook the page-mapping events for those).
    /// `VICTORY_HEAP_TEXTURES=0` turns it off.
    fn heap_textures(
        &self,
        list: &HostList,
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
        sync: Option<&mut BakeSync>,
    ) -> bool {
        run_heap_textures(list, heap, host, sync, false, false).0
    }
}

/// Shared reference wrapper allowing scoped marina catch-up workers to call
/// read-only and internally-synchronized methods on `Heap` and `HostHeap`
/// while `SHADER_HEAPS.read()` is held by the parent `victory-heap-textures`
/// thread.
struct ParallelHeapRef<'a> {
    heap: &'a crate::descriptor::Heap,
    host: &'a crate::descriptor::host::HostHeap,
}

// SAFETY: `Heap` and `HostHeap` are already shared concurrently across all
// `SHADER_HEAPS.read()` holders (`victory-list-*`, `victory-heap-textures`,
// `uploads ahead`); `prep_fresh_ahead_slot` invokes only atomic/read-only
// queries and internally-locked per-slot helpers (`show_later`, `ahead`).
unsafe impl Sync for ParallelHeapRef<'_> {}

enum FreshSlotOutcome {
    Skipped,
    Away(u32, u64),
    Ahead {
        index: u32,
        write: u64,
        bytes: u64,
        recheck: (u64, u64, u64),
    },
    Fallback(u32, u64),
    Stop,
}

fn tex_prep_workers() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_TEX_PREP_WORKERS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map_or(4, |n| n.clamp(1, 6))
    })
}

fn prep_fresh_ahead_slot(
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
    let mapped = crate::texture::mapped_bytes(address as *const u8, len as usize);
    if mapped == 0 {
        return FreshSlotOutcome::Away(index, write);
    }
    if mapped < len {
        return FreshSlotOutcome::Fallback(index, write);
    }
    if !crate::residency::admit_texture_pass(false) {
        return FreshSlotOutcome::Stop;
    }
    if (crate::resource::held_only() && refs.host.texture_slot_shows_other(index, handle))
        || refs.host.texture_slot_made_from(index, handle)
    {
        return FreshSlotOutcome::Fallback(index, write);
    }
    let placed = crate::descriptor::host::placed_texture(&held);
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
    let texture = crate::resource::host_resource(resource);
    if crate::residency::upload_refused() {
        return FreshSlotOutcome::Stop;
    }
    let Some(texture) = texture else {
        return FreshSlotOutcome::Fallback(index, write);
    };
    if !crate::texture::title_written(texture)
        || crate::texture::is_staged(resource)
        || crate::texture::unchanged(resource, first)
        || !crate::pool::fresh(texture)
    {
        return FreshSlotOutcome::Fallback(index, write);
    }
    let _ = crate::residency::take_staging_deferred();
    let Some(taken) = crate::texture::ahead::take(resource, first, mapped) else {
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
    refs.host.texture_slot_show_ahead(job, index, handle);
    let (at, staged_len) = job.staged_memory();
    let bytes = if is_new {
        crate::texture::ahead::send(job);
        crate::texture::unstage(resource);
        job.staged_bytes()
    } else {
        0
    };
    let print = crate::texture::fingerprint(at, staged_len);
    FreshSlotOutcome::Ahead { index, write, bytes, recheck: (at, staged_len, print) }
}

fn run_heap_textures(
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
        // (And what the queue knew of each, `known`: see `Tells`.)
        let due_cap = if baking { 1 << 16 } else if async_bg { 8192 } else { 4096 };
        let (mut due, mut known, census) = before(2, || host.texture_slots_due_known(frame, due_cap));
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
        // The frames in about four seconds, between 16 and 256: how long a
        // slot with nothing to upload waits at most for its next look. In
        // frames alone it was 120: four minutes at the opening cutscene's
        // half a frame per second, while the title streams by the clock.
        // (About a second before the runtime told of the memory it maps:
        // the looks are now only for what that does not tell.)
        static PASSED: AtomicU64 = AtomicU64::new(0);
        let now = crate::host::now_ms();
        let took = now.saturating_sub(PASSED.swap(now, Ordering::Relaxed)).max(1);
        let most = (4000 / took).clamp(16, 256);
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
            std::env::var("VICTORY_TEXTURE_STAGE_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(250)
        }));
        // A backlog of never-uploaded textures (e.g. world entry: 38,000 fresh
        // slots causing untextured white/clay models) gets an aggressive catch-up
        // burst until the fresh backlog drains, while keeping calm gameplay
        // recheck bursts at the normal cap. Gate the time budget on `critical`
        // commit exhaustion rather than soft `pressured` (`prefetch_limit` below
        // still keeps staging bytes capped under soft pressure);
        // `VICTORY_TEXTURE_CATCHUP=0` keeps the plain budget.
        let fresh_due = known.iter().filter(|k| k.is_none()).count();
        let catchup_active = catchup && fresh_due >= 512 && on_time >= 512 && room && !critical;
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
            let capped = crate::residency::prefetch_limit(
                bytes_at_most,
                pressured,
                critical,
                crate::residency::limited_host_ram(),
                staging,
            );
            if catchup_active && !critical && staging < (256 << 20) {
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
        let span = if async_bg && catchup_active {
            std::time::Duration::from_millis(100)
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
        let mut pass_bytes = 0u64;
        let mut tells = Tells { host, told: Vec::with_capacity(Tells::BATCH), rechecks: Vec::new() };
        use crate::descriptor::host::Told;
        let bg_unbounded_frame = async_bg
            && catchup_active
            && !critical
            && room
            && crate::texture::live_staging_bytes() < (256 << 20);
        // Parallel fresh marina/world-entry catch-up: spread `CreatePlacedResource`
        // + staging + `ahead::take` + `fingerprint` across CCD1 workers so the
        // 35,000+ fresh marina textures drain in ~1s (including during the BLAS
        // load screen) instead of saturating a single `BELOW_NORMAL` thread.
        let mut seq_items: Vec<((u32, u64), Option<crate::descriptor::host::Checked>)> = Vec::new();
        let use_parallel = crate::toggled!("VICTORY_PARALLEL_TEX_CATCHUP")
            && async_bg
            && catchup_active
            && !baking
            && sync.is_none()
            && room
            && crate::descriptor::host::show_after()
            && crate::texture::ahead::on()
            && fresh_due >= 256
            && tex_prep_workers() > 1;
        if use_parallel {
            let mut fresh_items = Vec::with_capacity(fresh_due);
            seq_items.reserve(due.len().saturating_sub(fresh_due));
            for (item, knew) in due.into_iter().zip(known) {
                if knew.is_none() {
                    fresh_items.push(item);
                } else {
                    seq_items.push((item, knew));
                }
            }
            let refs = ParallelHeapRef { heap, host };
            let workers = tex_prep_workers();
            let mut stopped = false;
            for chunk in fresh_items.chunks(1024) {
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
                let per = chunk.len().div_ceil(workers).max(1);
                let batch_results: Vec<Vec<FreshSlotOutcome>> = std::thread::scope(|s| {
                    let mut handles = Vec::with_capacity(workers);
                    for (wi, sub) in chunk.chunks(per).enumerate() {
                        let refs_ref = &refs;
                        handles.push(
                            std::thread::Builder::new()
                                .name(format!("victory-tex-prep-{wi}"))
                                .spawn_scoped(s, move || {
                                    crate::cores::keep_off_the_frames_cores("victory-tex-prep");
                                    let mut out = Vec::with_capacity(sub.len());
                                    for &(index, write) in sub {
                                        out.push(prep_fresh_ahead_slot(refs_ref, index, write));
                                    }
                                    out
                                })
                                .expect("scoped tex-prep worker"),
                        );
                    }
                    handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
                });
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
                                let (wait, looks) = first_look(at, RECHECK_FRAMES[0], 0);
                                tells.tell(index, write, Told::Recheck(frame + wait, (at, len), print, looks, frame));
                            }
                            FreshSlotOutcome::Fallback(index, write) => {
                                if ahead_only {
                                    served = false;
                                } else {
                                    seq_items.push(((index, write), None));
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
            if stopped {
                seq_items.clear();
            }
        } else {
            seq_items = due.into_iter().zip(known).collect();
        }
        for ((index, write), knew) in seq_items {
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
            // `VICTORY_QUEUE_BATCH=0`) asked now.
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
            if !room && is_texture {
                let has_its_texture = rest(1, || heap.handle(index).is_some_and(|handle| host.texture_slot_made_from(index, handle)));
                if !has_its_texture {
                    // A slot with no host texture at all is the black face:
                    // `has_its_texture` cannot help it. Admit a bounded
                    // number of first uploads just over the line, up to the
                    // hard 80% ceiling that keeps the target/buffer reserves.
                    let reserve = placed_len;
                    let visible = crate::sampled::sampled_lately(index, 120).unwrap_or(true);
                    first_upload = visible
                        && rest(6, || crate::resource::room_for_first_upload(memory, reserve))
                        // Both checks use the bytes this upload actually
                        // takes. The old 64 MiB floor let only two small
                        // faces through per window and could refuse a face
                        // while hundreds of MiB were still under the hard
                        // ceiling. The window bounds the total per 5 s.
                        && first_upload_reserve(reserve, memory, reserve);
                    if !first_upload {
                        refused += 1;
                        outcome(slot_outcome::HELD);
                        // Held back for the frames of about four seconds
                        // (`most`), or until the card has room; the pass
                        // goes on, within a count that bounds one pass.
                        tells.tell(index, write, Told::Held(frame + most));
                        if refused > 1024 {
                            break;
                        }
                        continue;
                    }
                    let n = HEAP_TEXTURES_FIRST_FULL.fetch_add(1, Ordering::Relaxed) + 1;
                    if n == 1 || n.is_multiple_of(250) {
                        tracing::info!(
                            so_far = n,
                            slot = index,
                            bytes = reserve,
                            "a first host texture was admitted just over the room line (black face fix)"
                        );
                    }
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
            if !rest(6, || crate::residency::admit_texture_pass(required)) {
                served = false;
                break;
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
            if ahead_only && (!late || shows_other) {
                served = false;
                continue;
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
            let placed = timed(6, || view.as_ref().and_then(crate::descriptor::host::placed_texture));
            if crate::residency::upload_refused() {
                served = false;
                break;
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
            let texture = timed(5, || crate::resource::host_resource(resource));
            if crate::residency::upload_refused() {
                served = false;
                break;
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
            let same = !tabled && timed(2, || crate::texture::unchanged(resource, first));
            if same {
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
                let memory = rest(2, || {
                    let memory = if again.is_none() { crate::texture::title_span(resource, first) } else { None };
                    memory.map(|(at, len)| (at, len, crate::texture::fingerprint(at, len)))
                });
                tells.tell(index, write, match memory {
                    Some((at, len, print)) => {
                        let (wait, looks) = first_look(at, again_in, looks_next);
                        Told::Recheck(frame + wait, (at, len), print, looks, frame)
                    }
                    None => Told::Done(again),
                });
                continue;
            }
            // The first upload of a texture no list has used: on a queue of
            // its own, and the slot shows it as soon as that has run.
            let ahead = if late && !tabled && texture.is_some_and(crate::pool::fresh) {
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
        if frame_pass && texspk_pass_ms().is_some() {
            PASS_FRAME_NANOS.fetch_add(took, Ordering::Relaxed);
        }
        // Only chain continuous background chunks during genuine large
        // scene/marina load backlogs (`census[1] >= 512` due slots with real
        // uploads making progress); normal gameplay runs once per frame wakeup.
        let burst_more = catchup_active
            && census[1] >= 512
            && uploaded_now > 0
            && (!hit_bytes || bg_unbounded_frame)
            && room
            && !critical;
        (served, burst_more)
    }

impl State {

    /// For the frame listing, after a dropped dispatch's line: its group
    /// counts and the compute root arguments it was recorded with (root
    /// constants as hex dwords, root views with the title buffer they
    /// point into). A program that does not translate has no bindings to
    /// list; these say which memory it would have read and written (the
    /// ray-tracing structure builder passes its buffers this way).
    #[cfg(feature = "diagnostics")]
    fn list_dropped_roots(&self, groups: [u32; 3]) {
        crate::capture::op(0, || {
            use std::fmt::Write;
            let [x, y, z] = groups;
            let mut text = format!("  its roots ({x}x{y}x{z}):");
            for (slot, root) in self.compute.iter().enumerate() {
                match root {
                    Root::None => {}
                    Root::Table(a) => {
                        let _ = write!(text, " {slot}=table {a:#x}");
                    }
                    Root::Constants(v) => {
                        let _ = write!(text, " {slot}=constants {:x?}", &v[..v.len().min(48)]);
                    }
                    Root::View(a) => {
                        let _ = write!(text, " {slot}=view {a:#x}");
                        match crate::shadow::extent(*a) {
                            Some((start, len)) => {
                                let _ = write!(text, " in buffer {start:#x}+{len:#x}");
                            }
                            None => text.push_str(" in no buffer"),
                        }
                    }
                }
            }
            text
        });
    }

    /// Runs a dispatch on the host.
    pub(crate) fn dispatch(&mut self, list: &HostList, x: u32, y: u32, z: u32, flags: u32) {
        // It may write the arguments a window holds clamped.
        self.window = None;
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            crate::pipeline::note_drop(self.pipeline as This);
            return;
        }
        // The ray-tracing structure builder's stages run all or none.
        if crate::pipeline::is_builder(self.pipeline as This) && !crate::pipeline::builder_runs() {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            {
                crate::pipeline::note_why("a stage of the ray-tracing structure builder, which is off".to_owned());
                self.list_dropped_roots([x, y, z]);
            }
            return;
        }
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            once!(
                pipeline = format_args!("{:#x}", self.pipeline),
                "a dispatch without a host pipeline dropped"
            );
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            {
                crate::pipeline::note_drop(self.pipeline as This);
                self.list_dropped_roots([x, y, z]);
            }
            return;
        };
        if !p.compute {
            once!("a dispatch with a graphics pipeline");
            return;
        }
        if self.sky_miss_left_out(p) {
            return;
        }
        if !self.bind(list, p, true) {
            list.discard_pending_writes();
            DROPPED.fetch_add(1, Ordering::Relaxed);
            // A stage of the structure builder that cannot be bound is a
            // dropped stage: the others stop too.
            if crate::pipeline::is_builder(self.pipeline as This) {
                crate::pipeline::builder_rests("one of its dispatches could not be bound");
            }
            return;
        }
        #[cfg(feature = "diagnostics")]
        list.note_op(|| self.op_text(format!("dispatch {x}x{y}x{z}"), true));
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_builder(self.pipeline as This) {
            crate::capture::op(list as *const _ as usize, || format!("builder {}", p.name));
            self.list_dropped_roots([x, y, z]);
        }
        // Counted in threads: whole groups of them, and the program is told
        // how many of the last one run, where it asks (its `bind` set that to
        // all of them).
        let size = (flags & THREAD_DIMENSIONS != 0)
            .then(|| p.stages.first().and_then(|s| s.translated().threads))
            .flatten();
        let threads = [x, y, z];
        let [x, y, z] = size.map_or(threads, |size| dispatch_groups(threads, size));
        if size.is_some() {
            if !crate::pipeline::is_builder(self.pipeline as This) {
                once!(pipeline = p.name, "a dispatch counted in threads that is not the structure builder's");
            }
            if let Some((param, word)) = compute_word(p, victory_shader::emit::USER_DISPATCH_THREADS_X) {
                // SAFETY: an open list; the root signature has the word.
                unsafe { list.list.SetComputeRoot32BitConstant(param, threads[0], word) };
            }
        }
        note_defrag(p, Some(u64::from(x) * u64::from(y) * u64::from(z)));
        #[cfg(feature = "diagnostics")]
        let wbi_tok = list.wbi_begin(|| format!("dispatch {} ({x},{y},{z})", p.name));
        // SAFETY: an open list with everything set.
        unsafe { list.list.Dispatch(x, y, z) };
        #[cfg(feature = "diagnostics")]
        list.wbi_end(wbi_tok);
        if crate::barstat::on() {
            let access = self.barstat_access(p, true);
            self.bar.dispatch(access, false);
        }
        self.buffers_written(list);
        DISPATCHED.fetch_add(1, Ordering::Relaxed);
        if let Some(role) = p.stages.first().and_then(|s| s.shader.ambient)
            && crate::ambient::on(role)
            && ![x, y, z].contains(&0)
            && self.ambient(list, p, role)
        {
            self.host_pipeline = 0;
            self.clear_host_roots(true);
        }
        self.finish_depth_writes(list);
    }

    /// Which surfaces a dispatch of the reflections' miss program (`CS_RayMiss`) is of: its first
    /// root constant (`crate::ambient::MISS_OPAQUE`, `MISS_ALPHA`, then water's); `u32::MAX` if unknown.
    fn miss_layer(&self, p: &HostPipeline) -> u32 {
        p.stages
            .first()
            .map(|s| s.translated())
            .and_then(|t| t.used.iter().find(|u| u.root == RootType::Constants))
            .and_then(|u| match self.roots_ref(true).get(usize::from(u.slot)) {
                Some(Root::Constants(c)) => c.first().copied(),
                _ => None,
            })
            .unwrap_or(u32::MAX)
    }

    /// Whether this dispatch of `p` is the reflections' miss program for opaque or transparent
    /// surfaces, which is left out (`VICTORY_RAYMISS_KEEP=1`: run, as before). Without the
    /// ray-tracing structures nearly every ray the screen-space march does not resolve reaches it,
    /// and it gives each the sky's light: on floors seen at a grazing angle, a white grain the
    /// title's denoiser cannot smooth (play session 2026-11-27, the house's parquet). Left out,
    /// those rays keep what the screen-space passes found. Water's are kept: without them its
    /// reflections hold earlier frames' bytes.
    fn sky_miss_left_out(&self, p: &HostPipeline) -> bool {
        static KEEP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        !*KEEP.get_or_init(|| crate::switch::on("VICTORY_RAYMISS_KEEP"))
            && p.stages.first().and_then(|s| s.shader.ambient) == Some(crate::ambient::Role::Miss)
            && matches!(self.miss_layer(p), crate::ambient::MISS_OPAQUE | crate::ambient::MISS_ALPHA)
    }

    /// The stand-in for the indirect light after a dispatch of `p`
    /// (`crate::ambient`). Whether it recorded anything.
    fn ambient(&self, list: &HostList, p: &HostPipeline, role: crate::ambient::Role) -> bool {
        use crate::ambient::{AIR, DEPTH, LIGHT, MISS_DEPTH, MISS_LIGHT, MissNote, RADIANCE, Role, Views};
        let Some(t) = p.stages.first().map(|s| s.translated()) else {
            return false;
        };
        // Which surfaces the miss program's rays are of (its first root
        // constant): water's reflections are left as they are (the depth
        // here is of what lies under it).
        let layer = match role {
            Role::Miss => self.miss_layer(p),
            _ => 0,
        };
        // The alpha layer only with VICTORY_AMBIENT_SPECULAR_ALPHA=1: its pixels
        // are of transparent surfaces (glass, foam, wakes on water) and the
        // depth read is the opaque one behind them; outdoors on water that is
        // the bottom, the reflected direction is wrong and the estimate dark
        // (play session 2026-11-27: dark patches on the water around a boat).
        // On again by default (2026-11-27): those dark patches were water tiles the tile
        // list had dropped (`VICTORY_LOOPS_WAVE`), not this; without it glass in a dark room
        // mirrors the bright sky (run fix2, spectacles 75 s into the opening). `=0`: off.
        let alpha_too = !std::env::var("VICTORY_AMBIENT_SPECULAR_ALPHA").is_ok_and(|v| v.trim() == "0");
        if role == Role::Miss
            && !(layer == crate::ambient::MISS_OPAQUE || (alpha_too && layer == crate::ambient::MISS_ALPHA))
        {
            crate::ambient::note_miss(MissNote::Water);
            return false;
        }
        let Some(heap) = (self.heaps[0] != 0).then(|| crate::descriptor::heap(self.heaps[0] as This).host()).flatten()
        else {
            return false;
        };
        // The title resources of the shader views found, by their handle: the
        // depth the pass reads is made readable before it runs (it may still
        // be in the depth-read state the title's draws left it in).
        let found_views: std::cell::RefCell<Vec<(u64, usize)>> = std::cell::RefCell::default();
        let entry = |kind: ResourceType, (slot, offset): (u8, u32)| {
            t.used.iter().find(|u| {
                u.kind == kind && u.root == RootType::Table && (u.slot, u.table_offset_dwords) == (slot, offset)
            })?;
            let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(slot)) else {
                return None;
            };
            // A view of a texture the title placed in its memory is a placed
            // record; its host texture is the one placed_texture names (run
            // final-3: the miss program's depth and most of its textures).
            let view = crate::descriptor::view(table + u64::from(offset) * 4)?;
            let view = crate::descriptor::host::placed_texture(&view).unwrap_or(view);
            let resource = match view {
                View::Shader(r, _) | View::Unordered(r, ..) => r,
                _ => return None,
            };
            let start = match self.ambient_tables.iter().find(|m| m.0 == slot) {
                Some(m) => m.1,
                None => self.user_value(true, slot, RootType::Table, 0),
            };
            let host = crate::resource::host_resource(resource as This)?;
            // SAFETY: a live resource.
            let desc = unsafe { host.GetDesc() };
            let handle = heap.gpu_handle((start + offset * 4) / 32);
            if kind == ResourceType::Srv {
                found_views.borrow_mut().push((handle.ptr, resource));
            }
            Some((desc, handle))
        };
        let at = match role {
            Role::Resolve => LIGHT,
            Role::Radiance => RADIANCE,
            Role::Air => AIR,
            Role::Miss => MISS_LIGHT,
        };
        // Variants of the miss program bind the rays' image and the depth at
        // other places of their tables than the one found first (run
        // final-1: 416 of 472 dispatches had "other tables"): where the
        // usual place has none, the first table entry of that kind that
        // fits (a 2D R11G11B10 image; a 2D 32-bit depth at least its size).
        // A depth-stencil texture's view of its stencil plane (formats
        // X32_TYPELESS_G8X24_UINT, X24_TYPELESS_G8_UINT, or a 2D view of plane
        // 1) is no depth: the estimate made of it puts every point far away
        // with its normal to the camera (flat floors). Seen in the capture
        // haze2: after the _ReflectiveCaustics variant 34fb51b8a0312e82 the
        // place (0,464) named #6481's stencil plane.
        // (The description's words are D3D12_SHADER_RESOURCE_VIEW_DESC's: its
        // union starts at word 4, so a 2D view's plane is word 6; word 5 is
        // its levels, which run final-3 mistook for the plane.)
        fn stencil_view(view: Option<View>) -> bool {
            let view = view.map(|v| crate::descriptor::host::placed_texture(&v).unwrap_or(v));
            match view {
                Some(View::Shader(_, Some(d))) => {
                    matches!(crate::resource::pc_format(d[0]), 22 | 47) || (d[1] == 4 && d[6] == 1)
                }
                _ => false,
            }
        }
        let stencil_at = |(slot, offset): (u8, u32)| {
            let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(slot)) else {
                return false;
            };
            stencil_view(crate::descriptor::view(table + u64::from(offset) * 4))
        };
        let depth_like = |d: &D3D12_RESOURCE_DESC| {
            use windows::Win32::Graphics::Dxgi::Common::{
                DXGI_FORMAT_D24_UNORM_S8_UINT, DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT,
                DXGI_FORMAT_R24G8_TYPELESS, DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32G8X24_TYPELESS,
            };
            d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
                && matches!(
                    d.Format,
                    DXGI_FORMAT_R32_TYPELESS
                        | DXGI_FORMAT_D32_FLOAT
                        | DXGI_FORMAT_R32G8X24_TYPELESS
                        | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
                        | DXGI_FORMAT_R24G8_TYPELESS
                        | DXGI_FORMAT_D24_UNORM_S8_UINT
                )
        };
        let scan = |kind: ResourceType, fits: &dyn Fn(&D3D12_RESOURCE_DESC) -> bool| {
            t.used
                .iter()
                .filter(|u| u.kind == kind && u.root == RootType::Table)
                .filter(|u| kind != ResourceType::Srv || !stencil_at((u.slot, u.table_offset_dwords)))
                .filter_map(|u| entry(kind, (u.slot, u.table_offset_dwords)))
                .find(|(desc, _)| fits(desc))
        };
        let image = match role {
            Role::Miss => entry(ResourceType::Uav, at).or_else(|| {
                scan(ResourceType::Uav, &|d| {
                    d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D && d.Format.0 == 26
                })
            }),
            _ => entry(ResourceType::Uav, at),
        };
        // The optional neutral probe pass has no depth dependency. It has
        // its own root signature and must also work when real depth exists.
        let neutral_view = || {
            let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(at.0)) else { return false };
            let Some(view) = crate::descriptor::view(table + u64::from(at.1) * 4) else { return false };
            match crate::descriptor::host::placed_texture(&view).unwrap_or(view) {
                View::Unordered(_, _, words) => crate::ambient::neutral_uav(words.as_ref()),
                _ => false,
            }
        };
        if role == Role::Resolve && crate::ambient::neutral_level().is_some() && neutral_view()
            && let Some((desc, handle)) = image.as_ref()
            && crate::ambient::neutral_after(list, role, desc, *handle)
        {
            return true;
        }
        let usual_depth = |at: (u8, u32)| {
            if stencil_at(at) {
                static STENCIL: AtomicU64 = AtomicU64::new(0);
                if STENCIL.fetch_add(1, Ordering::Relaxed) == 0 {
                    tracing::info!(?role, ?at, "stand-in: the depth place names a stencil plane; another depth view of the tables is taken (counted once)");
                }
                None
            } else {
                entry(ResourceType::Srv, at)
            }
        };
        let depth = match role {
            Role::Resolve => usual_depth(DEPTH).or_else(|| {
                let size = image.as_ref().map(|(d, _)| (d.Width, d.Height));
                scan(ResourceType::Srv, &|d| depth_like(d) && size == Some((d.Width, d.Height)))
            }),
            Role::Miss => usual_depth(MISS_DEPTH)
                .filter(|(d, _)| {
                    image.as_ref().is_some_and(|(i, _)| {
                        d.Width.abs_diff(i.Width * 2) <= 1 && u64::from(d.Height).abs_diff(u64::from(i.Height) * 2) <= 1
                    })
                })
                .or_else(|| {
                let half = image.as_ref().map(|(d, _)| (d.Width, d.Height));
                // The picture's depth: twice the rays' image each way (run
                // final-4: a looser match took another depth texture, which the
                // size check then refused, "another image").
                scan(ResourceType::Srv, &|d| {
                    use windows::Win32::Graphics::Dxgi::Common::{
                        DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_TYPELESS,
                        DXGI_FORMAT_R32G8X24_TYPELESS,
                    };
                    depth_like(d)
                        && matches!(
                            d.Format,
                            DXGI_FORMAT_R32_TYPELESS
                                | DXGI_FORMAT_D32_FLOAT
                                | DXGI_FORMAT_R32G8X24_TYPELESS
                                | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
                        )
                        && half.is_some_and(|(w, h)| {
                            d.Width.abs_diff(w * 2) <= 1 && u64::from(d.Height).abs_diff(u64::from(h) * 2) <= 1
                        })
                })
            })
            .or_else(|| {
                // In the opening's cutscenes the miss program's own places hold no depth of
                // the picture (its usual place a 1x1 texture; run loops1: no stand-in for 80 s,
                // reflections of the bright sky in dark rooms and on eyes). The picture's
                // depth is still in the frame's table, at a place this program does not read
                // (capture haze2: place 752 of table 0, the depth plane of the depth-stencil
                // target; place 448 its stencil plane). So: every place of that table, the
                // depth-stencil target's depth plane first, then any 32-bit depth of that size.
                use windows::Win32::Graphics::Dxgi::Common::{
                    DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_TYPELESS,
                    DXGI_FORMAT_R32G8X24_TYPELESS,
                };
                let (w, h) = image.as_ref().map(|(d, _)| (d.Width, d.Height))?;
                let Some(Root::Table(table)) = self.roots_ref(true).first() else { return None };
                let start = match self.ambient_tables.iter().find(|m| m.0 == 0) {
                    Some(m) => m.1,
                    None => self.user_value(true, 0, RootType::Table, 0),
                };
                let mut plain = None;
                for offset in (0..1600u32).step_by(8) {
                    let Some(view) = crate::descriptor::view(table + u64::from(offset) * 4) else { continue };
                    if stencil_view(Some(view.clone())) {
                        continue;
                    }
                    let view = crate::descriptor::host::placed_texture(&view).unwrap_or(view);
                    let View::Shader(resource, _) = view else { continue };
                    let Some(host) = crate::resource::host_resource(resource as This) else { continue };
                    // SAFETY: a live resource.
                    let d = unsafe { host.GetDesc() };
                    let fits = d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
                        && d.Width.abs_diff(w * 2) <= 1
                        && u64::from(d.Height).abs_diff(u64::from(h) * 2) <= 1;
                    if !fits {
                        continue;
                    }
                    let found = (d, heap.gpu_handle((start + offset * 4) / 32));
                    found_views.borrow_mut().push((found.1.ptr, resource));
                    match d.Format {
                        DXGI_FORMAT_R32G8X24_TYPELESS | DXGI_FORMAT_D32_FLOAT_S8X24_UINT => {
                            static WIDE: AtomicU64 = AtomicU64::new(0);
                            if WIDE.fetch_add(1, Ordering::Relaxed) == 0 {
                                tracing::info!(offset, "reflections stand-in: the picture's depth taken from the frame's table, a place the miss program does not read (counted once)");
                            }
                            return Some(found);
                        }
                        DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_D32_FLOAT if plain.is_none() => plain = Some(found),
                        _ => {}
                    }
                }
                plain
            }),
            Role::Radiance | Role::Air => image,
        };
        // The rays' image alone, for a miss program whose tables hold no depth
        // of the picture (`crate::ambient::without_depth`).
        let without_depth = |of: &D3D12_RESOURCE_DESC, image: D3D12_GPU_DESCRIPTOR_HANDLE| {
            role == Role::Miss
                && of.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
                && of.Format.0 == 26
                && crate::ambient::without_depth(list, &Views {
                    image,
                    depth: image,
                    size: [of.Width as u32, of.Height],
                    slices: 1,
                    depth_size: [of.Width as u32, of.Height],
                })
        };
        let (Some((of, image)), Some((seen, depth))) = (image, depth) else {
            once!(?role, "no stand-in for the indirect light: other tables");
            // With the image and no depth: the light around, without a
            // direction, if that is asked for.
            let bound = image.is_some_and(|(of, image)| without_depth(&of, image));
            if role == Role::Miss {
                crate::ambient::note_miss(if bound { MissNote::Bound } else { MissNote::NotReady });
                // Once per program: what its tables hold, so one run names
                // the place of the rays' image and of the depth.
                static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
                let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
                if seen.len() < 16 && !seen.contains(&p.name) {
                    seen.push(p.name.clone());
                    let held: Vec<String> = t
                        .used
                        .iter()
                        .filter(|u| u.root == RootType::Table && matches!(u.kind, ResourceType::Uav | ResourceType::Srv))
                        .map(|u| {
                            let at = (u.slot, u.table_offset_dwords);
                            match entry(u.kind, at) {
                                Some((d, _)) => format!(
                                    "{:?}{:?} {}x{} f{} dim{}{}",
                                    u.kind,
                                    at,
                                    d.Width,
                                    d.Height,
                                    d.Format.0,
                                    d.Dimension.0,
                                    if stencil_at(at) { " stencil" } else { "" }
                                ),
                                None => format!("{:?}{:?} -", u.kind, at),
                            }
                        })
                        .collect();
                    tracing::info!(program = %p.name, tables = %held.join("; "), "reflections stand-in: a miss program whose rays' image or depth was not found");
                }
            }
            return bound;
        };
        // (R32_UINT holding R9G9B9E5; R11G11B10_FLOAT.)
        let format = if role == Role::Resolve { 42 } else { 26 };
        let volume = of.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
        // The miss program's image is of half the picture's size, its depth
        // (32-bit) of the whole.
        let sizes = match role {
            Role::Miss => {
                use windows::Win32::Graphics::Dxgi::Common::{
                    DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_FLOAT,
                    DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32G8X24_TYPELESS,
                };
                matches!(
                    seen.Format,
                    DXGI_FORMAT_R32_TYPELESS
                        | DXGI_FORMAT_R32_FLOAT
                        | DXGI_FORMAT_D32_FLOAT
                        | DXGI_FORMAT_R32G8X24_TYPELESS
                        | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
                ) && seen.Width >= of.Width
                    && seen.Height >= of.Height
                    && seen.Width <= of.Width * 4
            }
            _ => (seen.Width, seen.Height) == (of.Width, of.Height),
        };
        if of.Format.0 != format || !sizes || volume != (role == Role::Air) {
            once!(?role, format = of.Format.0, "no stand-in for the indirect light: another image");
            // The image is the rays', the depth found is not the picture's.
            if without_depth(&of, image) {
                crate::ambient::note_miss(MissNote::Bound);
                return true;
            }
            if role == Role::Miss {
                crate::ambient::note_miss(MissNote::NotReady);
            }
            return false;
        }
        // The depth the pass reads (Resolve and Miss; Radiance and Air read
        // none): a shader resource, and still depth-read for the title's
        // draws that test it (D3D12 debug layer message 538 otherwise). A
        // texture that is no depth target takes the shader states only.
        let depth_title = found_views.borrow().iter().find(|(h, _)| *h == depth.ptr).map(|&(_, r)| r);
        if let Some(resource) = depth_title {
            let state = if seen.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL) {
                DEPTH_READ | SHADER_RESOURCE
            } else {
                SHADER_RESOURCE
            };
            crate::list::ensure_state(list, resource as This, state);
        }
        let ran = crate::ambient::after(list, role, &Views {
            image,
            depth,
            size: [of.Width as u32, of.Height],
            slices: u32::from(of.DepthOrArraySize),
            depth_size: [seen.Width as u32, seen.Height],
        });
        if ran && role == Role::Miss {
            crate::ambient::note_miss(MissNote::Ran(layer));
        }
        ran
    }

    /// What a draw or dispatch runs, for the device-removed report
    /// (diagnostics): the pipeline, then per stage the user data it gets
    /// (with the view at that heap index, if one is), the host addresses
    /// of its root views and the views its tables name.
    #[cfg(feature = "diagnostics")]
    fn op_text(&self, kind: String, compute: bool) -> String {
        use std::fmt::Write;
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return kind;
        };
        let mut text = format!("{kind} {}", p.name);
        // What it draws into (a dispatch writes through its views below).
        if !compute {
            let described = |t: usize| {
                crate::resource::host_made(t as This).map(|r| {
                    // SAFETY: a live resource.
                    let d = unsafe { r.GetDesc() };
                    format!("{t:#x} {}x{} f{}", d.Width, d.Height, d.Format.0)
                })
            };
            let targets: Vec<String> = self.targets.iter().filter_map(|&t| described(t)).collect();
            let _ = write!(text, " targets {targets:?} depth {:?} state [{}]", described(self.depth), p.state);
            // The title's scissor and viewport at this draw (the first of
            // each): the title draws what it sees through a
            // portal (a window, from inside a room) under the portal's
            // rectangle, and the listing did not say which draws those are.
            if let Some(r) = self.scissors.first() {
                let _ = write!(text, " scissor [{} {} {} {}]", r.left, r.top, r.right, r.bottom);
            }
            if let Some(v) = self.viewports.first() {
                let _ = write!(
                    text,
                    " viewport [{} {} {} {} depth {}..{}]",
                    v.TopLeftX, v.TopLeftY, v.Width, v.Height, v.MinDepth, v.MaxDepth
                );
            }
        }
        let views = (self.heaps[0] != 0)
            .then(|| crate::descriptor::heap(self.heaps[0] as This).host())
            .flatten();
        for stage in &p.stages {
            let t = stage.translated();
            let _ = write!(text, " | {}:", stage.shader.hash);
            for u in &t.host.user_data {
                let v = match u.root {
                    RootType::Other(kind) => self.host_word(compute, kind, u.slot, u.dword, None),
                    _ => self.user_value(compute, u.slot, u.root, u.dword),
                };
                let _ = write!(text, " u{}={v:#x}", u.index);
                let index = if u.root == RootType::Table { v / 32 } else { v };
                if let Some(slot) = views.and_then(|h| h.describe_slot(index)) {
                    let _ = write!(text, " [heap {index}: {slot}]");
                }
            }
            for &RootViewBinding { slot, .. } in stage.root_cbvs.iter().chain(&stage.root_srvs).chain(&stage.root_uavs) {
                if let Some(Root::View(address)) = self.roots_ref(compute).get(usize::from(slot)) {
                    let host = crate::shadow::find(*address, 1)
                        .map(|s| (s.gpu(*address), s.left(*address)));
                    let _ = write!(text, " root{slot}={address:#x} host {host:#x?}");
                }
            }
        }
        let _ = write!(text, " tables {:?}", self.reads(compute));
        if !compute && !list_slots().is_empty() {
            text.push_str(&self.slots_text());
        }
        text
    }

    /// For the frame listing, after a draw whose shader `VICTORY_LIST_SLOTS`
    /// names: the heap slots it will pick textures from by index, and what
    /// the title and the host hold there (one `~slot` line each), with the
    /// words they were read from (`~raw` lines, to decode offline what is
    /// not decoded here).
    ///
    /// Where the slots are, for the title's character shaders
    /// (`PS_DeferredPedTexturedNC`, from their native code): in the small
    /// buffers and constants of the draw's own table (every word of those
    /// that names a texture view gets a line); in the material record, at
    /// the byte offset the draw's constants (table 1, dword 56) hold at
    /// 0x1c, of the buffer at table 0, dword 160; and in the record at the
    /// byte offset the second root constant holds of the buffer at table 0,
    /// dword 688. A word that is a small number by chance and names a
    /// texture gets a line too.
    #[cfg(feature = "diagnostics")]
    fn slots_text(&self) -> String {
        use std::fmt::Write;
        const MATERIALS: u32 = 160;
        const GLOBAL: u32 = 688;
        const DRAW_CONSTANTS: u32 = 56;
        let wanted = list_slots();
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return String::new();
        };
        let Some(stage) = p.stages.iter().find(|s| wanted.iter().any(|w| s.shader.hash.starts_with(w.as_str())))
        else {
            return String::new();
        };
        let Some(heap) = self
            .heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| !h.samplers())
        else {
            return String::new();
        };
        let t = stage.translated();
        let mut text = String::new();
        let entry = |slot: u8, dwords: u32| -> Option<View> {
            let Some(Root::Table(table)) = self.roots_ref(false).get(usize::from(slot)) else {
                return None;
            };
            crate::descriptor::view(table + u64::from(dwords) * 4)
        };
        let mut material = None;
        for u in t.used.iter().filter(|u| u.root == RootType::Table && u.kind != ResourceType::Sampler) {
            let label = format!("s{}+{}", u.slot, u.table_offset_dwords);
            let Some(view) = entry(u.slot, u.table_offset_dwords) else {
                let _ = write!(text, "\n    ~table {label} no view");
                continue;
            };
            let range = match &view {
                View::Constant(address, size) => Some((*address, u64::from(*size))),
                other => crate::descriptor::host::buffer_range(other),
            };
            match range {
                // A small buffer or constants: its words.
                Some((address, len)) if len <= 2048 => {
                    Self::slot_words(&mut text, heap, &label, address, len as usize);
                    if u.slot == 1 && u.table_offset_dwords == DRAW_CONSTANTS && len >= 0x20 {
                        let mut word = [0u8; 4];
                        if crate::host::read_into((address + 0x1c) as *const u8, &mut word) {
                            material = Some(u32::from_le_bytes(word));
                        }
                    }
                }
                Some(_) => {}
                // A texture read through the table: the title slot it sits in.
                None => {
                    let Some(Root::Table(table)) = self.roots_ref(false).get(usize::from(u.slot)) else {
                        continue;
                    };
                    match heap.index(table + u64::from(u.table_offset_dwords) * 4) {
                        Some(index) => text.push_str(&Self::slot_line(heap, &format!("table:{label}"), 0, index)),
                        None => {
                            let _ = write!(text, "\n    ~table {label} title=[{}]", view_state(Some(&view)));
                        }
                    }
                }
            }
        }
        let uses = |slot: u8, dwords: u32| {
            t.used.iter().any(|u| u.root == RootType::Table && u.slot == slot && u.table_offset_dwords == dwords)
        };
        if let Some(at) = material
            && uses(0, MATERIALS)
            && let Some((base, len)) = entry(0, MATERIALS).as_ref().and_then(crate::descriptor::host::buffer_range)
        {
            let at = u64::from(at);
            let _ = write!(text, "\n    ~material record at {at:#x} of the buffer at {base:#x} bytes {len}");
            if at + 64 <= len {
                Self::slot_words(&mut text, heap, "M", base + at, 64);
            }
            if at + 1936 + 512 <= len {
                Self::slot_words(&mut text, heap, "M+1936", base + at + 1936, 512);
            }
        }
        if uses(0, GLOBAL)
            && let Some(slot) = t.used.iter().find(|u| u.root == RootType::Constants).map(|u| u.slot)
            && let Some(Root::Constants(words)) = self.roots_ref(false).get(usize::from(slot))
            && let Some(&at) = words.get(1)
            && let Some((base, len)) = entry(0, GLOBAL).as_ref().and_then(crate::descriptor::host::buffer_range)
        {
            let at = u64::from(at);
            let _ = write!(text, "\n    ~root constants {words:08x?}: record at {at:#x} of the buffer at {base:#x} bytes {len}");
            if at + 64 <= len {
                Self::slot_words(&mut text, heap, "G", base + at, 64);
            }
        }
        text
    }

    /// Up to 512 bytes of title memory at `address` as hex words (a `~raw`
    /// line), and a `~slot` line for every word of them that names a
    /// texture view in `heap`.
    #[cfg(feature = "diagnostics")]
    fn slot_words(text: &mut String, heap: &crate::descriptor::Heap, label: &str, address: u64, len: usize) {
        use std::fmt::Write;
        let mut bytes = vec![0u8; len.min(512) & !3];
        if bytes.is_empty() || !crate::host::read_into(address as *const u8, &mut bytes) {
            let _ = write!(text, "\n    ~raw {label} at {address:#x} bytes {len}: unreadable");
            return;
        }
        let words: Vec<u32> =
            bytes.chunks_exact(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
        let _ = write!(text, "\n    ~raw {label} at {address:#x} bytes {len}:");
        for w in &words {
            let _ = write!(text, " {w:08x}");
        }
        for (i, &index) in words.iter().enumerate() {
            let names = index != 0
                && heap
                    .handle(index)
                    .and_then(crate::descriptor::view)
                    .as_ref()
                    .is_some_and(crate::descriptor::host::is_texture_view);
            if names {
                text.push_str(&Self::slot_line(heap, label, i * 4, index));
            }
        }
    }

    /// One `~slot` line: where the slot number was read (`from`, byte
    /// `at`), what the title's heap holds in slot `index` with the state
    /// of that texture ([`view_state`]), what the host slot was made from,
    /// and what the queue of textures picked by index knows of it.
    #[cfg(feature = "diagnostics")]
    fn slot_line(heap: &crate::descriptor::Heap, from: &str, at: usize, index: u32) -> String {
        let title = heap.handle(index).and_then(crate::descriptor::view);
        let host: String = heap
            .host()
            .and_then(|h| h.describe_slot(index))
            .unwrap_or_else(|| "none".into())
            .chars()
            .take(90)
            .collect();
        let queue = match heap.host() {
            Some(h) => h.texture_slot_state(index, crate::frame::current()),
            None => "no host heap".into(),
        };
        format!(
            "\n    ~slot from={from}+{at:#x} slot={index} title=[{}] host=[{host}] queue=[{queue}]",
            view_state(title.as_ref())
        )
    }

    /// Records the three group counts supplied by the command list.
    pub(crate) fn dispatch_mesh(&mut self, list: &HostList, groups: [u32; 3]) {
        self.window = None;
        let grid = direct_mesh_grid(groups);
        if grid.map(|(dims, _)| dims) != Some(groups) {
            once!(?groups, "mesh dispatch exceeds D3D12 grid limits");
        }
        #[cfg(feature = "diagnostics")]
        self.trace("mesh", groups[0], 0);
        let ran = if let Some(([x, y, z], _total)) = grid
            && self.prepare_for(list, false, true)
        {
            match list.list.cast::<ID3D12GraphicsCommandList6>() {
                Ok(l6) => {
                    #[cfg(feature = "diagnostics")]
                    list.note_op(|| self.op_text(format!("mesh {x}x{y}x{z}"), false));
                    #[cfg(feature = "diagnostics")]
                    if let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) {
                        list.ran_indirect(p.pso.as_raw() as usize, &p.name, crate::host::indirects::DIRECT, _total, &self.user);
                    }
                    #[cfg(feature = "diagnostics")]
                    let wbi_tok = list.wbi_begin(|| {
                        let name = crate::pipeline::host_pipeline(self.pipeline as This)
                            .map_or("?", |p| p.name.as_str());
                        format!("mesh_draw {name} ({x},{y},{z})")
                    });
                    // SAFETY: an open list with the pipeline bound and a grid within host limits.
                    unsafe { l6.DispatchMesh(x, y, z) };
                    #[cfg(feature = "diagnostics")]
                    list.wbi_end(wbi_tok);
                    self.drew(list, crate::pipeline::host_pipeline(self.pipeline as This));
                    self.finish_depth_writes(list);
                    DRAWN.fetch_add(1, Ordering::Relaxed);
                    true
                }
                Err(_) => false,
            }
        } else {
            false
        };
        if !ran {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            dropped(self.pipeline);
        }
    }

    /// The walls trace (`crate::host::walls_trace`): one log line per
    /// frame with the draws of its main pass (four or more colour targets)
    /// by scissor rectangle, and how often each of the title's culling
    /// programs was dispatched. The title clips what it draws
    /// through a window or door to that opening's rectangle while it holds
    /// the camera to be in a room (run 182, frame 1529: 1,386 draws under
    /// `531 0 1789 1337`); in a launch without the room's walls the same
    /// shot has no such rectangle (run 187, frame 1414). The line shows
    /// the frame in which that changes.
    fn walls_census(&self, p: &HostPipeline, compute: bool) {
        const CULL: [(&str, &str); 9] = [
            ("55679a0547649d0b", "tree"),
            ("89d08e561897d4e5", "tree_imposter"),
            ("9209777e8face9dd", "grass"),
            ("17af15c4015cb4b6", "prop"),
            ("fdd56d97a806bcca", "prop_nocull"),
            ("42f717f1b4d18e94", "simple"),
            ("1c4b3c0547e3e6fa", "slod"),
            ("9146291b38ea9ce1", "meshlet_args"),
            ("42683eebec081520", "depth_pyramid_cpu_occlusion"),
        ];
        type Census = (u64, std::collections::BTreeMap<[i32; 4], u32>, [u32; 9]);
        static CENSUS: std::sync::Mutex<Census> =
            std::sync::Mutex::new((u64::MAX, std::collections::BTreeMap::new(), [0; 9]));
        let frame = crate::frame::current();
        let mut census = CENSUS.lock().unwrap_or_else(|e| e.into_inner());
        if census.0 != frame {
            let draws: u32 = census.1.values().sum();
            if draws > 0 {
                let mut rects: Vec<([i32; 4], u32)> = census.1.iter().map(|(r, n)| (*r, *n)).collect();
                rects.sort_unstable_by_key(|r| std::cmp::Reverse(r.1));
                let scissors: Vec<String> = rects
                    .iter()
                    .take(5)
                    .map(|(r, n)| format!("{} {} {} {} x{n}", r[0], r[1], r[2], r[3]))
                    .collect();
                let counts = census.2;
                let culling: Vec<String> = CULL
                    .iter()
                    .zip(counts)
                    .filter(|(_, n)| *n > 0)
                    .map(|(c, n)| format!("{}={n}", c.1))
                    .collect();
                tracing::info!(
                    frame = census.0,
                    main_pass_draws = draws,
                    rectangles = rects.len(),
                    scissors = ?scissors,
                    culling = ?culling,
                    "walls trace: the frame's main pass by scissor rectangle, and its culling dispatches"
                );
            }
            census.0 = frame;
            census.1.clear();
            census.2 = [0; 9];
        }
        if compute {
            for (i, c) in CULL.iter().enumerate() {
                if p.stages.iter().any(|s| s.shader.hash.as_str() == c.0) {
                    census.2[i] += 1;
                }
            }
        } else if self.targets.iter().filter(|&&t| t != 0).count() >= 4 {
            let r = self.scissors.first().map_or([0; 4], |r| [r.left, r.top, r.right, r.bottom]);
            *census.1.entry(r).or_insert(0) += 1;
        }
    }

    fn roots_ref(&self, compute: bool) -> &Vec<Root> {
        if compute {
            &self.compute
        } else {
            &self.graphics
        }
    }

    /// The descriptors a shader reads through tables. Tables holding a
    /// constant buffer are made afresh for the draw in dynamic slots, with
    /// the constant data copied to upload memory when the list is
    /// submitted: the host wants constant buffers 256-byte aligned, the
    /// console only 16. Returns those tables' new byte offsets by root
    /// parameter; the other tables' slots are made from the title's.
    ///
    /// Within a list, the same table holding the same descriptors is made
    /// once: its constant data is copied at submission either way, and the
    /// big tables the world binds would otherwise take hundreds of slots per
    /// draw, wrapping the dynamic slots onto lists not yet submitted.
    #[allow(dead_code)]
    pub(crate) fn tables(
        &mut self,
        list: &HostList,
        plan: &TablePlan,
        compute: bool,
    ) -> Few<(u8, u32), 16> {
        let all = victory_shader::WrittenUavs::all();
        let mut ctx = None;
        self.tables_with_written(list, plan, &all, compute, true, &mut ctx)
    }

    fn tables_with_written(
        &mut self,
        list: &HostList,
        plan: &TablePlan,
        written: &victory_shader::WrittenUavs,
        compute: bool,
        needs_table_strides: bool,
        batch_ctx: &mut Option<crate::descriptor::host::TableBatchContext>,
    ) -> Few<(u8, u32), 16> {
        #[cfg(feature = "diagnostics")]
        let mut mark = crate::copystat::stage_mark();
        let prof = crate::asked_for!("VICTORY_PROF_TABLES");
        let mut prof_t = prof.then(std::time::Instant::now);
        let mut retired: Vec<ID3D12Resource> = Vec::new();
        let mut fresh = [0u64; 4];
        let selected_slot = |mask: &[u64; 4], slot: u8| mask[usize::from(slot / 64)] & (1u64 << (slot % 64)) != 0;
        let mut resolved: Few<Option<(u64, &'static crate::descriptor::Heap, &'static crate::descriptor::host::HostHeap)>, 8> =
            Few::default();
        let mut any_direct = false;
        for group in &plan.groups {
            let slot = group.slot;
            let info = match self.roots_ref(compute).get(usize::from(slot)) {
                Some(&Root::Table(table)) => self
                    .heap_of(table)
                    .and_then(|heap| heap.host().map(|host| (table, heap, host))),
                _ => None,
            };
            let needs_snapshot = group.has_cbv
                || info.is_some_and(|(table, heap, host)| {
                    group.needs_snapshot(heap, host.count(), table)
                });
            if needs_snapshot {
                fresh[usize::from(slot / 64)] |= 1u64 << (slot % 64);
            } else if info.is_some() {
                any_direct = true;
            }
            resolved.push(info);
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("tables.check", &mut mark);
        if let Some(t) = prof_t.as_mut() {
            TABLES_PROF[0].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            *t = std::time::Instant::now();
        }
        let mut direct_n = 0u64;
        let stores_on = STORES.get();
        let img_stores_on = IMAGE_STORES.get();
        let declare_once = crate::host::declare_once();
        let same_on = table_same();
        let read_ready_epoch = || {
            list.epoch()
                .wrapping_add(crate::watch::changes().rotate_left(32))
        };
        let read_write_ready_epoch = || {
            list.write_epoch()
                .wrapping_add(crate::watch::changes().rotate_left(32))
        };
        if any_direct && !plan.direct.is_empty() {
            let mut cur_epoch = read_ready_epoch();
            let mut cur_w_epoch = read_write_ready_epoch();
            SAME_ENTRIES.with_borrow_mut(|(at, seen)| {
                SAME_BUF_ENTRIES.with_borrow_mut(|(bat, bseen)| {
                    for &(g, e) in &plan.direct {
                        let group = &plan.groups[g];
                        if selected_slot(&fresh, group.slot) {
                            continue;
                        }
                        direct_n += 1;
                        let u = &group.entries[e];
                        let Some((table, heap, host)) = resolved[g] else {
                            continue;
                        };
                        let handle = table + u64::from(u.table_offset_dwords) * 4;
                        let (heap, host, index) = match heap.index(handle) {
                            Some(index) => (heap, host, index),
                            None => {
                                let Some(h) = self.heap_of(handle) else {
                                    continue;
                                };
                                let (Some(hh), Some(idx)) = (h.host(), h.index(handle)) else {
                                    continue;
                                };
                                (h, hh, idx)
                            }
                        };
                        let _ = heap;
                        #[cfg(feature = "diagnostics")]
                        crate::copystat::add(crate::copystat::C::TableEntries, 1);
                        let used_idx = group.used_indices[e];
                        let buf_writes = stores_on && written.writes_used_buffer(used_idx);
                        let img_writes = img_stores_on && written.writes_used_image(used_idx);
                        let depth_before = TESTED_DEPTH.get();
                        // Never cache UAV entries: repeated buffer UAV writes in
                        // the same command list must always invoke
                        // `shadow.shader_writes` -> `list.note_pending_write` so
                        // `commit_in_list_writes` invalidates any aliasing shadow
                        // refreshed between two dispatches.
                        let cache_ok = same_on && u.kind != ResourceType::Uav;
                        let desc_key: Option<u64> = cache_ok
                            .then(|| crate::descriptor::record_at(handle))
                            .flatten()
                            .map(|[_, i, generation]| u64::from(generation) << 32 | u64::from(i));
                        if let Some(dkey) = desc_key {
                            if u.kind == ResourceType::Srv {
                                if *bat != cur_w_epoch {
                                    *bat = cur_w_epoch;
                                    bseen.clear();
                                } else if !bseen.is_empty() && bseen.contains(&(handle, dkey)) {
                                    #[cfg(feature = "diagnostics")]
                                    crate::copystat::add(crate::copystat::C::TableEntriesSame, 1);
                                    continue;
                                }
                            }
                            let flags = (u8::from(buf_writes) << 1) | u8::from(img_writes);
                            let key: SameEntry = (handle, dkey, u.kind, depth_before.0, flags);
                            if *at != cur_epoch {
                                *at = cur_epoch;
                                seen.clear();
                            } else if let Some(&depth) = seen.get(&key) {
                                if depth {
                                    TESTED_DEPTH.set((depth_before.0, true));
                                }
                                #[cfg(feature = "diagnostics")]
                                crate::copystat::add(crate::copystat::C::TableEntriesSame, 1);
                                continue;
                            }
                            let _ = crate::residency::take_staging_deferred();
                            TESTED_DEPTH.set((depth_before.0, false));
                            if let Some(is_buf_srv) = host.mirror_with(index, handle, true, |view| {
                                readable_uav(list, u.kind, view, buf_writes, img_writes);
                                let is_tex = crate::descriptor::host::is_texture_view(view);
                                if is_tex {
                                    host.texture_slot_tabled(index, true);
                                } else {
                                    host.slot_tabled(index);
                                }
                                u.kind == ResourceType::Srv
                                    && crate::descriptor::host::is_buffer_srv_view(view)
                            }) {
                                cur_epoch = read_ready_epoch();
                                cur_w_epoch = read_write_ready_epoch();
                                let depth = TESTED_DEPTH.get().1;
                                TESTED_DEPTH.set((depth_before.0, depth_before.1 || depth));
                                if !crate::residency::take_staging_deferred() {
                                    if is_buf_srv {
                                        if *bat != cur_w_epoch {
                                            *bat = cur_w_epoch;
                                            bseen.clear();
                                        }
                                        if bseen.len() < 4096 {
                                            bseen.insert((handle, dkey));
                                        }
                                    } else {
                                        if *at != cur_epoch {
                                            *at = cur_epoch;
                                            seen.clear();
                                        }
                                        if seen.len() < 4096 {
                                            seen.insert(key, depth);
                                        }
                                    }
                                }
                            } else {
                                TESTED_DEPTH.set(depth_before);
                            }
                        } else if host
                            .mirror_with(index, handle, true, |view| {
                                readable_uav(list, u.kind, view, buf_writes, img_writes);
                                if crate::descriptor::host::is_texture_view(view) {
                                    host.texture_slot_tabled(index, true);
                                } else {
                                    host.slot_tabled(index);
                                }
                            })
                            .is_some()
                        {
                            cur_epoch = read_ready_epoch();
                            cur_w_epoch = read_write_ready_epoch();
                        }
                    }
                });
            });
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("tables.direct", &mut mark);
        if let Some(t) = prof_t.as_mut() {
            TABLES_PROF[1].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            if direct_n > 0 {
                TABLES_PROF_N[0].fetch_add(direct_n, Ordering::Relaxed);
            }
            *t = std::time::Instant::now();
        }
        let mut made = Few::default();
        for (g_idx, group) in plan.groups.iter().enumerate() {
            let slot = group.slot;
            if !selected_slot(&fresh, slot) {
                continue;
            }
            let Some((table, heap, host)) = resolved[g_idx] else {
                continue;
            };
            let entries = &group.entries;
            if heap.samplers() || (table - heap.start) % 32 != 0 {
                continue;
            }
            let mut selected: Few<u32, 16> = Few::default();
            for index in &group.indexed {
                let constant = self.user_value(
                    compute,
                    index.constant_slot,
                    RootType::Constants,
                    index.constant_dword,
                );
                // The shader adds i32 byte offsets and shifts by 5.
                selected.push(index.byte_offset.wrapping_add(constant << index.shift) / 32);
            }
            if selected.len() > 1 {
                selected.sort_unstable();
                selected.dedup();
            }
            let n = (group.max_dword / 8).max(selected.last().copied().unwrap_or(0)) + 1;
            let last = table.checked_add(u64::from(n - 1) * 32);
            if n > crate::descriptor::host::DYNAMIC
                || last.and_then(|handle| heap.index(handle)).is_none()
            {
                once!(slot, n, "fresh descriptor table exceeds the available span");
                continue;
            }
            // The table and what its entries hold (record words). Cache up to
            // 64 slot headers on the stack without pre-zeroing unused slots so
            // the miss path avoids re-reading title memory for every slot.
            let mut rec_words = [const { std::mem::MaybeUninit::<[u32; 3]>::uninit() }; 64];
            let stack_n = (n as usize).min(rec_words.len());
            let key = {
                let mut h = RecordHash::default();
                for (k, dst) in rec_words.iter_mut().enumerate().take(stack_n) {
                    let at = table + (k as u64) * 32;
                    // SAFETY: a descriptor slot in title memory.
                    let w = unsafe { (at as *const [u32; 3]).read_unaligned() };
                    dst.write(w);
                    h.add(w);
                }
                for k in (stack_n as u32)..n {
                    let at = table + u64::from(k) * 32;
                    // SAFETY: a descriptor slot in title memory.
                    h.add(unsafe { (at as *const [u32; 3]).read_unaligned() });
                }
                (table, n, h.0)
            };
            // Who reads of it, and as what, as far as [`readable`] goes by it.
            let reader = ReadyReader {
                plan: std::ptr::from_ref(plan) as usize,
                tested_depth: TESTED_DEPTH.get().0,
                direct_len: plan.direct.len() as u32,
                stores: stores_on,
                image_stores: img_stores_on,
                depth: false,
            };
            let heap_ptr = std::ptr::from_ref(heap) as usize;
            let (dyn_buf_writes, dyn_img_writes) = if !selected.is_empty() {
                group.dynamic_uav_writes(written)
            } else {
                (false, false)
            };
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("tables.key", &mut mark);
            if let Some(known) = self.fresh_tables.get_mut(&key) {
                if prof {
                    TABLES_PROF_N[1].fetch_add(1, Ordering::Relaxed);
                }
                let first = known.first;
                if needs_table_strides && !known.strides_written {
                    for k in 0..n {
                        let at = table + u64::from(k) * 32;
                        let rec = if (k as usize) < stack_n {
                            // SAFETY: `rec_words[..stack_n]` was initialized above.
                            let w = unsafe { rec_words[k as usize].assume_init() };
                            (w[0] == crate::descriptor::VIEW_TAG).then_some(w)
                        } else {
                            crate::descriptor::record_at(at)
                        };
                        host.backfill_dynamic_stride(first + k, rec, at);
                    }
                    known.strides_written = true;
                }
                // This reader had it brought up to date, and nothing in the
                // list changed since: nothing to do again.
                let once = selected.is_empty() && (!group.has_uav || declare_once);
                let use_buf_epoch = once && known.buf_only && !group.has_uav;
                let mut cur_ready_epoch = read_ready_epoch();
                let mut cur_w_ready_epoch = if use_buf_epoch { read_write_ready_epoch() } else { 0 };
                let hit_ready = if use_buf_epoch {
                    let mut buf_reader = reader;
                    buf_reader.tested_depth = 0;
                    known.find_ready(cur_w_ready_epoch, &buf_reader)
                } else if once {
                    known.find_ready(cur_ready_epoch, &reader)
                } else {
                    None
                };
                if let Some(depth) = hit_ready {
                    if depth {
                        TESTED_DEPTH.set((reader.tested_depth, true));
                    }
                    #[cfg(feature = "diagnostics")]
                    crate::copystat::stage("tables.hit", &mut mark);
                    if let Some(t) = prof_t.as_mut() {
                        TABLES_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        *t = std::time::Instant::now();
                    }
                    made.push((slot, first * 32));
                    continue;
                }
                let _ = crate::residency::take_staging_deferred();
                let mut any_deferred = false;
                let depth_before = TESTED_DEPTH.get();
                TESTED_DEPTH.set((depth_before.0, false));
                let mut cur_write_epoch = list.write_epoch();
                crate::descriptor::host::with_listed_entries(|lookup| {
                    let mut key_readable =
                        |handle: u64, slot_k: Option<usize>, kind: Option<ResourceType>, buf_w: bool, img_w: bool| {
                            let bw = stores_on && buf_w;
                            let iw = img_stores_on && img_w;
                            let rec = match slot_k {
                                Some(k) if k < stack_n => {
                                    // SAFETY: `rec_words[..stack_n]` was initialized above.
                                    let w = unsafe { rec_words[k].assume_init() };
                                    (w[0] == crate::descriptor::VIEW_TAG).then_some(w)
                                }
                                _ => crate::descriptor::record_at(handle),
                            };
                            if let Some(words) = rec
                                && lookup
                                    .with_entry(words, |listed| {
                                        let Some(kind) = kind.or_else(|| listed.kind()) else {
                                            return;
                                        };
                                        if kind == ResourceType::Srv
                                            && listed.is_buffer_srv()
                                            && listed.ready_buf() == cur_write_epoch
                                        {
                                            return;
                                        }
                                        let tested = TESTED_DEPTH.get();
                                        if kind == ResourceType::Srv {
                                            let r = listed.ready();
                                            if r.0 == cur_ready_epoch && r.1 == tested.0 {
                                                if r.2 {
                                                    TESTED_DEPTH.set((tested.0, true));
                                                }
                                                return;
                                            }
                                        }
                                        if kind == ResourceType::Uav
                                            && declare_once
                                            && !bw
                                            && listed.ready_uav() == (cur_ready_epoch, bw, iw)
                                        {
                                            return;
                                        }
                                        let _ = crate::residency::take_staging_deferred();
                                        TESTED_DEPTH.set((tested.0, false));
                                        readable_listed_uav(
                                            list,
                                            kind,
                                            listed.view_ref(),
                                            listed.buf_copy_ref(),
                                            bw,
                                            iw,
                                        );
                                        cur_ready_epoch = read_ready_epoch();
                                        cur_write_epoch = list.write_epoch();
                                        if use_buf_epoch {
                                            cur_w_ready_epoch = read_write_ready_epoch();
                                        }
                                        let d = TESTED_DEPTH.get().1;
                                        TESTED_DEPTH.set((tested.0, tested.1 || d));
                                        let deferred = crate::residency::take_staging_deferred();
                                        any_deferred |= deferred;
                                        if !deferred {
                                            if kind == ResourceType::Srv && listed.is_buffer_srv() {
                                                listed.set_ready_buf(cur_write_epoch);
                                            } else if kind == ResourceType::Srv {
                                                listed.set_ready((cur_ready_epoch, tested.0, d));
                                            } else if kind == ResourceType::Uav && declare_once {
                                                listed.set_ready_uav((cur_ready_epoch, bw, iw));
                                            }
                                        }
                                    })
                                    .is_some()
                            {
                                return;
                            }
                            if let Some(view) = crate::descriptor::view(handle)
                                && let Some(kind) = kind.or_else(|| view_kind(&view))
                            {
                                readable_uav(list, kind, &view, bw, iw);
                                cur_ready_epoch = read_ready_epoch();
                                cur_write_epoch = list.write_epoch();
                                if use_buf_epoch {
                                    cur_w_ready_epoch = read_write_ready_epoch();
                                }
                                any_deferred |= crate::residency::take_staging_deferred();
                            }
                        };
                    for (ei, u) in entries
                        .iter()
                        .enumerate()
                        .filter(|(_, u)| u.kind != ResourceType::Cbv)
                    {
                        let handle = table + u64::from(u.table_offset_dwords) * 4;
                        let slot_k = (u.table_offset_dwords % 8 == 0).then_some((u.table_offset_dwords / 8) as usize);
                        let used_idx = group.used_indices[ei];
                        key_readable(
                            handle,
                            slot_k,
                            Some(u.kind),
                            written.writes_used_buffer(used_idx),
                            written.writes_used_image(used_idx),
                        );
                    }
                    for &k in selected.iter() {
                        if group.entry(k).is_some() {
                            continue;
                        }
                        let handle = table + u64::from(k) * 32;
                        key_readable(handle, Some(k as usize), None, dyn_buf_writes, dyn_img_writes);
                    }
                });
                let depth = TESTED_DEPTH.get().1;
                TESTED_DEPTH.set((depth_before.0, depth_before.1 || depth));
                if once
                    && !any_deferred
                    && !crate::residency::take_staging_deferred()
                {
                    // (The epoch as it is now: what this changed itself it
                    // need not do again.)
                    if use_buf_epoch {
                        let mut buf_reader = reader;
                        buf_reader.tested_depth = 0;
                        known.note_ready(cur_w_ready_epoch, buf_reader, false);
                    } else {
                        known.note_ready(cur_ready_epoch, reader, depth);
                    }
                }
                #[cfg(feature = "diagnostics")]
                crate::copystat::stage("tables.hit", &mut mark);
                if let Some(t) = prof_t.as_mut() {
                    TABLES_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    *t = std::time::Instant::now();
                }
                made.push((slot, first * 32));
                continue;
            }
            if let Some(t) = prof_t.as_mut() {
                TABLES_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                *t = std::time::Instant::now();
            }
            let prep_t = prof.then(std::time::Instant::now);
            let Some(first) = self.alloc_dynamic_raw(heap_ptr, host, n) else {
                // The draw must not run with the title's own offsets
                // (slots never made for it); `bind` drops it.
                made.push((slot, u32::MAX));
                continue;
            };
            if prof {
                TABLES_PROF_N[2].fetch_add(1, Ordering::Relaxed);
                TABLES_PROF_N[3].fetch_add(u64::from(n), Ordering::Relaxed);
            }
            // The title's own slots of this table: what the draw reads of
            // them it brings up to date here, in the dynamic slots.
            let title_first = heap.index(table).filter(|first| first + n <= host.count());
            // They are such a table's, whatever they hold. (Of a big one,
            // which may lie over slots shaders pick by index, only the ones
            // the shader names.)
            let ctx = *batch_ctx.get_or_insert_with(crate::descriptor::host::TableBatchContext::current);
            if let Some(title) = title_first {
                if n <= 64 {
                    host.mark_slots_tabled(title, n, ctx.frame());
                } else {
                    for k in (0..n).filter(|&k| group.entry(k).is_some()) {
                        host.slot_tabled(title + k);
                    }
                }
            }
            if self.recording == 0 {
                static NEXT: AtomicU64 = AtomicU64::new(1);
                self.recording = NEXT.fetch_add(1, Ordering::Relaxed);
            }
            let recording = self.recording;
            let mut batch = host.begin_table_batch_with(ctx, needs_table_strides);
            if let Some(pt) = prep_t {
                TABLES_PROF[10].fetch_add(pt.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            let mut listed_ns = 0u64;
            let mut other_ns = 0u64;
            let mut stage_hit_ns = 0u64;
            let mut stage_cold_ns = 0u64;
            let mut rd_run_ns = 0u64;
            let mut tabled_ns = 0u64;
            let tabled_reread = crate::descriptor::host::tabled_reread();
            let mut cur_ready_epoch = read_ready_epoch();
            let mut cur_write_epoch = list.write_epoch();
            let mut entry_cursor = 0usize;
            let mut sel_cursor = 0usize;
            let _ = crate::residency::take_staging_deferred();
            let mut miss_any_deferred = false;
            let mut miss_buf_only = !group.has_uav && selected.is_empty();
            let miss_depth_before = TESTED_DEPTH.get();
            TESTED_DEPTH.set((miss_depth_before.0, false));
            // The whole range: a shader may index past the entries its
            // used-resource list names (descriptor arrays).
            batch.with_session(recording, |session| {
                let cur_frame = session.frame();
                for k in 0..n {
                    let slot_t = prof.then(std::time::Instant::now);
                    let index = first + k;
                    let at = table + u64::from(k) * 32;
                    while entry_cursor < group.by_descriptor.len()
                        && group.by_descriptor[entry_cursor].0 < k
                    {
                        entry_cursor += 1;
                    }
                    let span_start = entry_cursor;
                    let mut span_end = entry_cursor;
                    while span_end < group.by_descriptor.len()
                        && group.by_descriptor[span_end].0 == k
                    {
                        span_end += 1;
                    }
                    let entry_span = &group.by_descriptor[span_start..span_end];
                    let used = (!entry_span.is_empty()).then(|| &group.entries[entry_span[0].1]);
                    while sel_cursor < selected.len() && selected[sel_cursor] < k {
                        sel_cursor += 1;
                    }
                    let is_selected = sel_cursor < selected.len() && selected[sel_cursor] == k;
                    let record_words = if (k as usize) < stack_n {
                        // SAFETY: `rec_words[..stack_n]` was initialized above.
                        let w = unsafe { rec_words[k as usize].assume_init() };
                        (w[0] == crate::descriptor::VIEW_TAG).then_some(w)
                    } else {
                        crate::descriptor::record_at(at)
                    };
                    // A view this list has made before: its descriptor staged for
                    // one coalesced CopyDescriptors call, and nothing more if
                    // nothing changed in the list since. Non-listable views
                    // (CBV/RTAS) are returned directly to skip a second lock.
                    let direct_view = if let Some(words) = record_words {
                        if let Some((address, size)) = crate::descriptor::constant_from_record(words) {
                            Some(View::Constant(address, size))
                        } else {
                            let outcome = session.stage_listed_with(
                                words,
                                index,
                                &mut retired,
                                |listed, hit| {
                                    if let Some(t) = slot_t {
                                        let ns = t.elapsed().as_nanos() as u64;
                                        if hit {
                                            stage_hit_ns += ns;
                                        } else {
                                            stage_cold_ns += ns;
                                        }
                                        TABLES_PROF_N[if hit { 4 } else { 5 }]
                                            .fetch_add(1, Ordering::Relaxed);
                                    }
                                    let is_buf_srv = listed.is_buffer_srv();
                                    if !is_buf_srv {
                                        miss_buf_only = false;
                                    }
                                    let kind = used
                                        .map(|u| u.kind)
                                        .or_else(|| is_selected.then(|| listed.kind()).flatten());
                                    if let Some(kind) = kind {
                                        if kind == ResourceType::Srv
                                            && is_buf_srv
                                            && listed.ready_buf() == cur_write_epoch
                                        {
                                            if prof {
                                                TABLES_PROF_N[6].fetch_add(1, Ordering::Relaxed);
                                            }
                                        } else if kind == ResourceType::Srv && !is_buf_srv {
                                            let tested = TESTED_DEPTH.get();
                                            let r = listed.ready();
                                            if r.0 == cur_ready_epoch && r.1 == tested.0 {
                                                if prof {
                                                    TABLES_PROF_N[6].fetch_add(1, Ordering::Relaxed);
                                                }
                                                if r.2 {
                                                    TESTED_DEPTH.set((tested.0, true));
                                                }
                                            } else {
                                                let rd_t = prof.then(std::time::Instant::now);
                                                if prof {
                                                    TABLES_PROF_N[7].fetch_add(1, Ordering::Relaxed);
                                                }
                                                let _ = crate::residency::take_staging_deferred();
                                                TESTED_DEPTH.set((tested.0, false));
                                                readable_listed_uav(
                                                    list,
                                                    kind,
                                                    listed.view_ref(),
                                                    listed.buf_copy_ref(),
                                                    false,
                                                    false,
                                                );
                                                cur_ready_epoch = read_ready_epoch();
                                                cur_write_epoch = list.write_epoch();
                                                let depth = TESTED_DEPTH.get().1;
                                                TESTED_DEPTH.set((tested.0, tested.1 || depth));
                                                let deferred = crate::residency::take_staging_deferred();
                                                miss_any_deferred |= deferred;
                                                if !deferred {
                                                    listed.set_ready((cur_ready_epoch, tested.0, depth));
                                                }
                                                if let Some(rt) = rd_t {
                                                    rd_run_ns += rt.elapsed().as_nanos() as u64;
                                                }
                                            }
                                        } else if kind == ResourceType::Srv {
                                            // Buffer SRV whose `ready_buf != cur_write_epoch`: skip
                                            // `TESTED_DEPTH` & `take_staging_deferred` (buffers never
                                            // read tested depth or defer texture staging).
                                            let rd_t = prof.then(std::time::Instant::now);
                                            if prof {
                                                TABLES_PROF_N[7].fetch_add(1, Ordering::Relaxed);
                                            }
                                            readable_listed_uav(
                                                list,
                                                kind,
                                                listed.view_ref(),
                                                listed.buf_copy_ref(),
                                                false,
                                                false,
                                            );
                                            cur_ready_epoch = read_ready_epoch();
                                            cur_write_epoch = list.write_epoch();
                                            listed.set_ready_buf(cur_write_epoch);
                                            if let Some(rt) = rd_t {
                                                rd_run_ns += rt.elapsed().as_nanos() as u64;
                                            }
                                        } else {
                                            let (buf_w, img_w) = if !entry_span.is_empty() {
                                                group.span_uav_writes(entry_span, written)
                                            } else {
                                                (dyn_buf_writes, dyn_img_writes)
                                            };
                                            let bw = stores_on && buf_w;
                                            let iw = img_stores_on && img_w;
                                            if kind == ResourceType::Uav
                                                && declare_once
                                                && !bw
                                                && listed.ready_uav() == (cur_ready_epoch, bw, iw)
                                            {
                                                if prof {
                                                    TABLES_PROF_N[6].fetch_add(1, Ordering::Relaxed);
                                                }
                                            } else {
                                                let tested = TESTED_DEPTH.get();
                                                let rd_t = prof.then(std::time::Instant::now);
                                                if prof {
                                                    TABLES_PROF_N[7].fetch_add(1, Ordering::Relaxed);
                                                }
                                                let _ = crate::residency::take_staging_deferred();
                                                TESTED_DEPTH.set((tested.0, false));
                                                readable_listed_uav(
                                                    list,
                                                    kind,
                                                    listed.view_ref(),
                                                    listed.buf_copy_ref(),
                                                    bw,
                                                    iw,
                                                );
                                                cur_ready_epoch = read_ready_epoch();
                                                cur_write_epoch = list.write_epoch();
                                                let depth = TESTED_DEPTH.get().1;
                                                TESTED_DEPTH.set((tested.0, tested.1 || depth));
                                                let deferred = crate::residency::take_staging_deferred();
                                                miss_any_deferred |= deferred;
                                                if !deferred && kind == ResourceType::Uav && declare_once {
                                                    listed.set_ready_uav((cur_ready_epoch, bw, iw));
                                                }
                                                if let Some(rt) = rd_t {
                                                    rd_run_ns += rt.elapsed().as_nanos() as u64;
                                                }
                                            }
                                        }
                                    }
                                    // (Told once per record and frame; with
                                    // `VICTORY_TABLED_REREAD=1` also of a slot the queue
                                    // holds again since, or if its host slot was unmade.)
                                    if listed.is_texture()
                                        && let Some(title) = title_first
                                    {
                                        let key = (u64::from(words[2]) << 32) | u64::from(words[1]);
                                        let need_mirror = kind.is_some() && !host.is_quick_key(title + k, key);
                                        if listed.tabled_rec() != cur_frame
                                            || listed.tabled() != Some((title + k, kind.is_some()))
                                            || need_mirror
                                            || (tabled_reread
                                                && kind.is_some()
                                                && host.texture_slot_queued(title + k))
                                        {
                                            let tb_t = prof.then(std::time::Instant::now);
                                            listed.set_tabled(Some((title + k, kind.is_some())), cur_frame);
                                            host.texture_slot_tabled(title + k, kind.is_some());
                                            if need_mirror {
                                                host.mirror_after(list, title + k, at);
                                            }
                                            if let Some(tt) = tb_t {
                                                tabled_ns += tt.elapsed().as_nanos() as u64;
                                            }
                                        }
                                    }
                                },
                            );
                            match outcome {
                                crate::descriptor::host::ListedOutcome::Hit => {
                                    if let Some(t) = slot_t {
                                        listed_ns += t.elapsed().as_nanos() as u64;
                                    }
                                    continue;
                                }
                                crate::descriptor::host::ListedOutcome::Direct(view) => Some(view),
                                crate::descriptor::host::ListedOutcome::Empty => None,
                            }
                        }
                    } else {
                        crate::descriptor::view(at)
                    };
                    match direct_view {
                        Some(View::Constant(address, size)) => {
                            // Renderer port 5: title memory in place is the
                            // card's to read where it is; nothing is copied.
                            if crate::port_cbv::in_place_on() {
                                match crate::shadow::find(address, u64::from(size))
                                    .filter(|s| s.in_place())
                                {
                                    Some(shadow) => {
                                        session.flush();
                                        if host.constant_raw_at(
                                            index,
                                            &shadow.buffer,
                                            shadow.gpu(address),
                                            size,
                                        ) {
                                            crate::port_cbv::in_place(size);
                                            if let Some(t) = slot_t {
                                                other_ns += t.elapsed().as_nanos() as u64;
                                            }
                                            continue;
                                        }
                                        crate::port_cbv::copied(false);
                                    }
                                    None => crate::port_cbv::copied(true),
                                }
                            }
                            if let Some((buffer, gpu)) =
                                list.place_constant(address as usize, size as usize)
                            {
                                session.constant_at(index, &buffer, gpu, size, &mut retired);
                                if let Some(t) = slot_t {
                                    other_ns += t.elapsed().as_nanos() as u64;
                                }
                                continue;
                            }
                            let slot_id = (std::ptr::from_ref(heap) as usize, index);
                            if !list.with_constants_held(
                                address as *const u8,
                                u64::from(size),
                                slot_id,
                                |buffer, gpu| {
                                    session.constant_at(index, buffer, gpu, size, &mut retired);
                                },
                            ) {
                                session.make_null(index, &mut retired);
                            }
                        }
                        Some(view) => {
                            miss_buf_only = false;
                            session.make_at(index, &view, &mut retired);
                            let kind = used
                                .map(|u| u.kind)
                                .or_else(|| is_selected.then(|| view_kind(&view)).flatten());
                            if let Some(kind) = kind {
                                let (buf_w, img_w) = if !entry_span.is_empty() {
                                    group.span_uav_writes(entry_span, written)
                                } else {
                                    (dyn_buf_writes, dyn_img_writes)
                                };
                                readable_uav(
                                    list,
                                    kind,
                                    &view,
                                    stores_on && buf_w,
                                    img_stores_on && img_w,
                                );
                                cur_ready_epoch = read_ready_epoch();
                                cur_write_epoch = list.write_epoch();
                                miss_any_deferred |= crate::residency::take_staging_deferred();
                            }
                            // The title's slot is a table's: out of the queue
                            // of textures picked by index if the draw read it
                            // (its texture is up to date now), and made in
                            // place as the texture pass would have made it,
                            // for a shader that picks it by index all the same.
                            if let Some(title) = title_first
                                && crate::descriptor::host::is_texture_view(&view)
                            {
                                host.texture_slot_tabled(title + k, kind.is_some());
                                if kind.is_some() {
                                    host.mirror_after(list, title + k, at);
                                }
                            }
                        }
                        None => {
                            session.make_null(index, &mut retired);
                            if used.is_some() {
                                once!(slot, "a table entry without a view");
                            }
                        }
                    }
                    if let Some(t) = slot_t {
                        other_ns += t.elapsed().as_nanos() as u64;
                    }
                }
            });
            let miss_depth = TESTED_DEPTH.get().1;
            TESTED_DEPTH.set((miss_depth_before.0, miss_depth_before.1 || miss_depth));
            let once = selected.is_empty() && (!group.has_uav || declare_once);
            let mut ft = FreshTable::new(first, miss_buf_only, needs_table_strides);
            if once && !miss_any_deferred && !crate::residency::take_staging_deferred() {
                if miss_buf_only {
                    let mut buf_reader = reader;
                    buf_reader.tested_depth = 0;
                    ft.note_ready(read_write_ready_epoch(), buf_reader, false);
                } else {
                    ft.note_ready(cur_ready_epoch, reader, miss_depth);
                }
            }
            self.fresh_tables.insert(key, ft);
            let flush_t = prof.then(std::time::Instant::now);
            batch.finish();
            self.push_dynamic(heap_ptr, host.id(), first, n);
            if prof {
                if listed_ns > 0 {
                    TABLES_PROF[3].fetch_add(listed_ns, Ordering::Relaxed);
                }
                if other_ns > 0 {
                    TABLES_PROF[4].fetch_add(other_ns, Ordering::Relaxed);
                }
                if stage_hit_ns > 0 {
                    TABLES_PROF[6].fetch_add(stage_hit_ns, Ordering::Relaxed);
                }
                if stage_cold_ns > 0 {
                    TABLES_PROF[7].fetch_add(stage_cold_ns, Ordering::Relaxed);
                }
                if rd_run_ns > 0 {
                    TABLES_PROF[8].fetch_add(rd_run_ns, Ordering::Relaxed);
                }
                if tabled_ns > 0 {
                    TABLES_PROF[9].fetch_add(tabled_ns, Ordering::Relaxed);
                }
                if let Some(t) = flush_t {
                    TABLES_PROF[5].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
                prof_t = Some(std::time::Instant::now());
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("tables.new", &mut mark);
            made.push((slot, first * 32));
        }
        if !retired.is_empty() {
            let retire_t = prof.then(std::time::Instant::now);
            crate::host::retire_resources(retired);
            if let Some(t) = retire_t {
                TABLES_PROF[5].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
        }
        made
    }

    /// The first draws, at debug level: what they bind and read
    /// (diagnostics builds).
    #[cfg(feature = "diagnostics")]
    fn trace(&self, kind: &str, count: u32, first: u32) {
        static TRACED: AtomicU64 = AtomicU64::new(0);
        if !tracing::enabled!(tracing::Level::DEBUG) {
            return;
        }
        let listed = crate::capture::listed(crate::queue::presented() + 1);
        let logged = listed || TRACED.fetch_add(1, Ordering::Relaxed) < 64;
        let targets: Vec<String> = self
            .targets
            .iter()
            .filter_map(|&t| crate::resource::host_made(t as This))
            .map(|t| {
                // SAFETY: a live resource.
                let d = unsafe { t.GetDesc() };
                format!("{}x{} f{}", d.Width, d.Height, d.Format.0)
            })
            .collect();
        let v = self.vertex[0];
        let line = format!(
            "{kind} {count} from {first} topology {} pipeline {:#x} targets {targets:?} vb {:#x}+{} stride {} reads {:?}",
            self.topology,
            self.pipeline,
            v.address,
            v.size,
            v.stride,
            self.reads(false)
        );
        if logged {
            tracing::debug!("draw {line}");
        }
        let mut frame = FRAME.lock().unwrap_or_else(|e| e.into_inner());
        if frame.len() < 256 {
            frame.push(line);
        }
    }

    /// What a draw's shaders read, one line per used resource (diagnostics
    /// builds).
    #[cfg(feature = "diagnostics")]
    fn reads(&self, compute: bool) -> Vec<String> {
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return vec!["no host pipeline".into()];
        };
        let mut out = Vec::new();
        for stage in &p.stages {
            let t = stage.translated();
            for u in &t.used {
                let what = match (u.root, self.roots_ref(compute).get(usize::from(u.slot))) {
                    (RootType::Table, Some(Root::Table(table))) => {
                        let handle = table + u64::from(u.table_offset_dwords) * 4;
                        describe(crate::descriptor::view(handle).as_ref())
                    }
                    (root, _) => format!("{root:?}"),
                };
                out.push(format!(
                    "{} {:?} s{}+{}: {what}",
                    stage.shader.hash, u.kind, u.slot, u.table_offset_dwords
                ));
            }
        }
        out
    }

    fn record_framegen_camera(&self, list: &HostList) {
        if !crate::streamline::fsr::ml_active() {
            return;
        }
        let Some(pipeline) = crate::pipeline::host_pipeline(self.pipeline as This) else { return };
        // The fullscreen velocity pass verified in Marvisak/VIctory PR #2751.
        if !pipeline.stages.iter().any(|stage| stage.shader.hash == "4adcfeaa24ae6450")
            || !pipeline.stages.iter().any(|stage| stage.shader.hash == "9ab96b7a002d6ac8")
        {
            return;
        }
        let Some(Root::Table(table)) = self.roots_ref(false).get(1) else { return };
        let Some(handle) = table.checked_add(8 * 4) else { return };
        let Some(View::Constant(address, size)) = crate::descriptor::view(handle) else { return };
        let Some(viewport) = self.viewports.first() else { return };
        crate::streamline::fsr::camera::record(list, address, size, [viewport.Width, viewport.Height]);
    }

    pub(crate) fn draw(
        &mut self,
        list: &HostList,
        vertices: u32,
        instances: u32,
        first: u32,
        first_instance: u32,
    ) {
        self.window = None;
        #[cfg(feature = "diagnostics")]
        self.trace("draw", vertices, first);
        if crate::streamline::hudless_wanted() {
            self.before_shown_target(list, vertices == 3 && instances == 1);
        }
        let ready = self.prepare(list, false);
        // A pipeline with the rectangle geometry stage draws the title's
        // vertices as they are; any other gets its rectangles expanded.
        let rects = self.topology == RECTANGLES && !self.completes_rects();
        let ran = ready && (!rects || self.rectangles(list, vertices, first));
        if ran {
            // Rectangles were expanded into their own vertex buffers.
            let (count, from) = if rects {
                (vertices / 3 * 6, 0)
            } else {
                (vertices, first)
            };
            #[cfg(feature = "diagnostics")]
            list.note_op(|| self.op_text(format!("draw {count}x{instances}"), false));
            let frontend = if count == 3 && instances == 1 { self.native_frontend_viewport() } else { None };
            if let Some(viewport) = frontend {
                viewports(list, &[viewport]);
            }
            #[cfg(feature = "diagnostics")]
            let wbi_tok = list.wbi_begin(|| {
                let name = crate::pipeline::host_pipeline(self.pipeline as This)
                    .map_or("?", |p| p.name.as_str());
                format!("draw {name} v={count} i={instances}")
            });
            // SAFETY: an open list with everything set.
            unsafe {
                list.list
                    .DrawInstanced(count, instances, from, first_instance)
            };
            #[cfg(feature = "diagnostics")]
            list.wbi_end(wbi_tok);
            if frontend.is_some() {
                viewports(list, &self.viewports);
            }
            if count == 3 && instances == 1 {
                self.record_framegen_camera(list);
            }
            self.drew(list, crate::pipeline::host_pipeline(self.pipeline as This));
            self.finish_depth_writes(list);
            DRAWN.fetch_add(1, Ordering::Relaxed);
        }
        if !ran {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            dropped(self.pipeline);
        }
    }

    /// With frame generation (`crate::streamline`), before a draw into one
    /// colour target without depth: if the target is one the title presents,
    /// the draw is told there, where the colour without the interface is
    /// copied in front of the title's interface composite. `triangle`: one
    /// triangle, one instance (the composite's shape). Only copies and
    /// barriers are recorded; the target is moved back to a render target by
    /// the draw's own preparation.
    fn before_shown_target(&self, list: &HostList, triangle: bool) {
        if self.depth != 0 {
            return;
        }
        let &[target] = self.targets.as_slice() else {
            return;
        };
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return;
        };
        if p.compute || p.mesh {
            return;
        }
        crate::streamline::before_target_draw(list, target as This, p, triangle);
    }

    /// Whether the bound pipeline completes rectangles itself, in the
    /// geometry stage rectangle pipelines get (`HostPipeline::rects`).
    fn completes_rects(&self) -> bool {
        crate::pipeline::host_pipeline(self.pipeline as This).is_some_and(|p| p.rects)
    }

    /// With a 1440p output (`VICTORY_NATIVE_1440P=1`, set by the runner when
    /// it patches the image for it): the frontend's last triangle is drawn
    /// in output pixels, but some screens project it against the legacy
    /// 3840x2160 canvas; for that draw the viewport is the canvas, so that
    /// the projection lands on the 2560x1440 target. The scissor and target
    /// stay 1440p. From DexNom's fork (`State::native_frontend_viewport`,
    /// GPL-3.0-or-later).
    fn native_frontend_viewport(&self) -> Option<D3D12_VIEWPORT> {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ENABLED.get_or_init(|| std::env::var("VICTORY_NATIVE_1440P").as_deref() == Ok("1"))
            || self.depth != 0
        {
            return None;
        }
        let [viewport] = self.viewports.as_slice() else {
            return None;
        };
        if (viewport.TopLeftX, viewport.TopLeftY, viewport.Width, viewport.Height) != (0.0, 0.0, 2560.0, 1440.0) {
            return None;
        }
        let pipeline = crate::pipeline::host_pipeline(self.pipeline as This)?;
        if !pipeline.stages.iter().any(|stage| stage.shader.hash == "0602c2384acbb3b2")
            || !pipeline.stages.iter().any(|stage| stage.shader.hash == "a78d088fa55aa495")
        {
            return None;
        }
        let Root::Table(table) = self.roots_ref(false).first()? else {
            return None;
        };
        let View::Constant(address, 480) = crate::descriptor::view(table.checked_add(64)?)? else {
            return None;
        };
        let mut matrix = [0u8; 64];
        if !crate::host::read_into(address.checked_add(64)? as *const u8, &mut matrix) {
            return None;
        }
        #[rustfmt::skip]
        let legacy_projection: [f32; 16] = [
            2.0 / 3840.0, 0.0, 0.0, 0.0,
            0.0, -2.0 / 2160.0, 0.0, 0.0,
            0.0, 0.0, -1.0, 0.0,
            -1.0, 1.0, 0.0, 1.0,
        ];
        if !matrix.as_chunks::<4>().0.iter().zip(legacy_projection).all(|(word, expected)| f32::from_le_bytes(*word) == expected)
        {
            return None;
        }
        static FIRST: std::sync::Once = std::sync::Once::new();
        FIRST.call_once(|| tracing::info!("the frontend's legacy 4K projection drawn on the 1440p target"));
        Some(D3D12_VIEWPORT { Width: 3840.0, Height: 2160.0, ..*viewport })
    }

    /// Binds vertex buffers holding the rectangles of vertices `first..first
    /// + count` as triangles, made when the list is submitted.
    fn rectangles(&mut self, list: &HostList, count: u32, first: u32) -> bool {
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return false;
        };
        let rects = u64::from(count / 3);
        for slot in 0..32 {
            let elements: Vec<(u32, u32)> = p
                .inputs
                .iter()
                .filter(|e| e.slot == slot && !e.per_instance)
                .map(|e| (e.offset, e.format))
                .collect();
            if elements.is_empty() {
                continue;
            }
            let v = self.vertex[slot as usize];
            let stride = u64::from(v.stride);
            let from = v.address + u64::from(first) * stride;
            if v.address == 0
                || stride == 0
                || u64::from(first + count) * stride > u64::from(v.size)
                || crate::shadow::find(from, rects * 3 * stride).is_none()
            {
                once!(slot, "rectangle vertices outside their buffer");
                return false;
            }
            let Some((gpu, to)) = list.scratch(rects * 6 * stride) else {
                return false;
            };
            let (from, to, stride) = (from as usize, to as usize, stride as usize);
            let n = rects as usize;
            list.defer_host_read(from, n * 3 * stride, move || {
                // The vertices are read through the kernel, at submission; in
                // place only if that fails, with no change of mapping under
                // the read (see `crate::watch::title_memory_reading`): while
                // the world streams a change is under way most of the time,
                // and this is the thread that submits.
                let mut read = vec![0u8; n * 3 * stride];
                let held = (!crate::host::read_into(from as *const u8, &mut read)).then(crate::watch::title_memory_reading);
                // SAFETY: the vertices lie in a title buffer (checked when
                // recorded) and the scratch memory is the list's.
                let (src, dst) = unsafe {
                    (
                        if held.is_some() { std::slice::from_raw_parts(from as *const u8, n * 3 * stride) } else { &read[..] },
                        std::slice::from_raw_parts_mut(to as *mut u8, n * 6 * stride),
                    )
                };
                crate::primitive::expand_rects(src, dst, stride, &elements);
            });
            let view = D3D12_VERTEX_BUFFER_VIEW {
                BufferLocation: gpu,
                SizeInBytes: (rects * 6 * stride as u64) as u32,
                StrideInBytes: v.stride,
            };
            self.host_vertex_mask &= !(1u32 << slot);
            // SAFETY: an open list; the view names live scratch memory.
            unsafe { list.list.IASetVertexBuffers(slot, Some(&[view])) };
        }
        true
    }

    pub(crate) fn draw_indexed(
        &mut self,
        list: &HostList,
        indices: u32,
        instances: u32,
        first: u32,
        base: i32,
        first_instance: u32,
    ) {
        self.window = None;
        #[cfg(feature = "diagnostics")]
        self.trace("indexed", indices, first);
        if crate::streamline::hudless_wanted() {
            self.before_shown_target(list, false);
        }
        // Indexed rectangles are drawn by the rectangle geometry stage
        // alone (nothing expands them on the CPU).
        let lost = self.topology == RECTANGLES && !self.completes_rects();
        if lost {
            once!("indexed rectangles not drawn");
        }
        let ran = !lost && self.prepare(list, true);
        if ran {
            #[cfg(feature = "diagnostics")]
            list.note_op(|| self.op_text(format!("indexed {indices}x{instances}"), false));
            #[cfg(feature = "diagnostics")]
            let wbi_tok = list.wbi_begin(|| {
                let name = crate::pipeline::host_pipeline(self.pipeline as This)
                    .map_or("?", |p| p.name.as_str());
                format!("draw_idx {name} idx={indices} i={instances}")
            });
            // SAFETY: an open list with everything set.
            unsafe {
                list.list
                    .DrawIndexedInstanced(indices, instances, first, base, first_instance)
            };
            #[cfg(feature = "diagnostics")]
            list.wbi_end(wbi_tok);
            self.drew(list, crate::pipeline::host_pipeline(self.pipeline as This));
            self.finish_depth_writes(list);
            DRAWN.fetch_add(1, Ordering::Relaxed);
        }
        if !ran {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            dropped(self.pipeline);
        }
    }
}

impl State {
    fn finish_depth_writes(&mut self, list: &HostList) {
        if list.twins_written() {
            self.replay(list);
        }
    }

    /// Shaders that can write buffers were recorded: arguments may be others
    /// from here on (compute dispatch only — does not escalate `gfx_dirty`).
    fn buffers_written(&mut self, list: &HostList) {
        list.commit_in_list_writes();
        self.quiet = false;
        self.uav_synced.clear();
        match &mut self.batch {
            Some(batch) if batches() >= 2 => batch.wrote = true,
            batch => *batch = None,
        }
    }

    /// `VICTORY_BARRIER_STATS`: what a dispatch of `p` touches, from its bindings (`None`: not known).
    fn barstat_access(&self, p: &HostPipeline, compute: bool) -> Option<crate::barstat::Access> {
        use crate::barstat::{Access, Key};
        let mut a = Access::default();
        let roots = self.roots_ref(compute);
        // A view as the shader reads or writes it; false if it is not understood.
        let view = |a: &mut Access, v: &View| -> bool {
            let (resource, counter, write) = match v {
                View::Constant(address, size) => {
                    a.range(*address, u64::from(*size), false);
                    return true;
                }
                View::Sampler(_) | View::ConsoleSampler(_) => return true,
                View::Placed(..) => return false,
                View::Shader(r, _) => (*r, 0, false),
                View::Unordered(r, c, _) => (*r, *c, true),
            };
            let one = |a: &mut Access, r: usize, range: Option<(u64, u64)>| -> bool {
                if let Some((at, len)) = range {
                    a.range(at, len, write);
                } else if let Some((data, size)) = crate::resource::buffer_bytes(r as This) {
                    a.range(data as u64, size, write);
                } else if crate::resource::alias_of(r as This).is_some() {
                    return false;
                } else {
                    let twin = crate::resource::twin_resource(r as This).map(|t| t.as_raw() as usize);
                    let host = crate::resource::host_resource(r as This).map(|t| t.as_raw() as usize);
                    if twin.is_none() && host.is_none() {
                        return false;
                    }
                    for t in twin.into_iter().chain(host) {
                        a.0.push((Key::Texture(t), write));
                    }
                }
                true
            };
            if !one(a, resource, crate::descriptor::host::buffer_range(v).filter(|r| r.1 > 0)) {
                return false;
            }
            counter == 0 || one(a, counter, None)
        };
        for stage in &p.stages {
            let t = stage.translated();
            if stage.root_srvs.iter().any(|b| b.slot == victory_shader::emit::SLOT_MEMORY || b.slot == victory_shader::emit::SLOT_STRIDES) {
                return None;
            }
            for group in &t.tables.groups {
                if !group.indexed.is_empty() {
                    return None;
                }
                let Some(&Root::Table(table)) = roots.get(usize::from(group.slot)) else {
                    return None;
                };
                for u in &group.entries {
                    let v = crate::descriptor::view(table + u64::from(u.table_offset_dwords) * 4)?;
                    if !view(&mut a, &v) {
                        return None;
                    }
                }
            }
            for (views, write) in [(&stage.root_cbvs, false), (&stage.root_srvs, false), (&stage.root_uavs, true)] {
                for &RootViewBinding { slot, .. } in views {
                    if slot == victory_shader::emit::SLOT_FAULTS || slot == victory_shader::emit::SLOT_TABLE_STRIDES {
                        continue;
                    }
                    let Some(&Root::View(address)) = roots.get(usize::from(slot)) else {
                        return None;
                    };
                    let (start, len) = crate::shadow::extent(address)?;
                    a.range(address, start + len - address.min(start + len), write);
                }
            }
        }
        Some(a)
    }

    /// A draw with the pipeline `p` was recorded (as [`State::buffers_written`]
    /// if its shaders can store to buffers).
    fn drew(&mut self, list: &HostList, p: Option<&HostPipeline>) {
        list.commit_in_list_writes();
        if crate::barstat::on() {
            self.bar.other_work();
        }
        if p.is_none_or(|p| p.stages.iter().any(|stage| stage.translated().stores)) {
            self.batch = None;
        }
        if p.is_none_or(|p| p.stages.iter().any(|stage| stage.translated().writes)) {
            self.quiet = false;
            self.gfx_dirty = true;
            self.uav_synced.clear();
        }
    }

    /// A copy, clear or resolve was recorded ([`quiet_waits`]).
    pub(crate) fn wrote(&mut self) {
        self.quiet = false;
        self.gfx_dirty = true;
        self.uav_synced.clear();
    }

    /// Whether a full wait recorded now in `list` has anything to wait for,
    /// or is kept anyway ([`quiet_waits`]).
    pub(crate) fn wait_needed(&mut self, list: &HostList) -> bool {
        const QUIET_USE: usize = usize::MAX - 0x79;
        let rgen = list.reset_gen();
        if self.quiet_list_gen != rgen {
            self.quiet_list_gen = rgen;
            if list.first_use(QUIET_USE) {
                self.quiet = false;
                self.gfx_dirty = true;
                self.uav_synced.clear();
            }
        }
        let needed = !self.quiet;
        self.quiet = true;
        self.gfx_dirty = false;
        self.uav_synced.clear();
        #[cfg(feature = "diagnostics")]
        if !needed {
            crate::copystat::add(crate::copystat::C::WaitsQuiet, 1);
        }
        needed || !quiet_waits()
    }

    /// Filters `bufs` to the distinct buffers not yet synchronized for indirect
    /// clamp compute reads since the last write on `list`, and returns the
    /// minimal sound `SyncBefore` stage mask (`COMPUTE_SHADING | COPY` when
    /// only compute dispatches wrote since the last global wait, else
    /// `ALL_SHADING | COPY`). Unlike [`Self::wait_needed`], this does NOT set
    /// `self.quiet = true`, so unsynced buffers remain unsynced.
    fn unsynced_for_clamp<'a>(
        &mut self,
        list: &HostList,
        bufs: &[&'a ID3D12Resource],
        out: &mut [&'a ID3D12Resource],
    ) -> (usize, D3D12_BARRIER_SYNC) {
        const QUIET_USE: usize = usize::MAX - 0x79;
        let rgen = list.reset_gen();
        if self.quiet_list_gen != rgen {
            self.quiet_list_gen = rgen;
            if list.first_use(QUIET_USE) {
                self.quiet = false;
                self.gfx_dirty = true;
                self.uav_synced.clear();
            }
        }
        let sync_before = if self.gfx_dirty {
            D3D12_BARRIER_SYNC_ALL_SHADING | D3D12_BARRIER_SYNC_COPY
        } else {
            D3D12_BARRIER_SYNC_COMPUTE_SHADING | D3D12_BARRIER_SYNC_COPY
        };
        if self.quiet && quiet_waits() {
            return (0, sync_before);
        }
        let mut n = 0usize;
        for &buf in bufs {
            if n >= out.len() {
                break;
            }
            let raw = buf.as_raw() as usize;
            if !self.uav_synced.contains(&raw) {
                self.uav_synced.push(raw);
                out[n] = buf;
                n += 1;
            }
        }
        (n, sync_before)
    }

    /// A buffer was copied to: what was clamped of it ahead is clamped anew.
    pub(crate) fn copied(&mut self) {
        self.quiet = false;
        self.gfx_dirty = true;
        self.uav_synced.clear();
        if crate::barstat::on() {
            self.bar.other_work();
        }
        self.window = None;
        self.window_list_gen = 0;
        self.batch = None;
        self.batch_list_gen = 0;
        self.quiet_list_gen = 0;
        self.heap_buffers_ready = (0, [0; 2], 0);
        self.heap_strides_ready = (0, [0; 2], 0);
    }

    /// The title waits for earlier work (a barrier or a pipeline sync).
    pub(crate) fn synced(&mut self) {
        self.targets_synced = false;
        self.last_depth_state = 0;
        if self.batch.as_ref().is_some_and(|b| b.wrote && (batches() != 3 || b.anywhere)) {
            self.batch = None;
        }
    }

    /// Where the clamped record of `kind` at `arguments` (`len` bytes) of the copy `args`
    /// is, from the open batch or a new one ([`batches`]): the scratch
    /// buffer, the offset, the step between records there (a slot), and
    /// whether the pass of a new batch was recorded for it. `None` if it
    /// cannot be clamped in one.
    fn batched(
        &mut self,
        list: &HostList,
        args: &std::sync::Arc<crate::shadow::Shadow>,
        (arguments, len): (u64, u64),
        kind: u32,
    ) -> Option<(ID3D12Resource, u64, u32, bool)> {
        const SLOT: u32 = crate::indirect::batch::SLOT;
        const BATCH_USE: usize = usize::MAX - 0x78;
        const DISPATCH: u32 = 2;
        // Another host list, or this one after its reset ([`windows`]).
        let rgen = list.reset_gen();
        if self.batch_list_gen != rgen {
            self.batch_list_gen = rgen;
            if list.first_use(BATCH_USE) {
                self.batch = None;
            }
        }
        // A draw after dispatches waits for them.
        if kind != DISPATCH {
            self.synced();
        }
        if batches() == 3 && self.batch.is_some() && list.batch_written(arguments, len) {
            self.batch = None;
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::BatchArgsWritten, 1);
        }
        let (id, offset) = (args.id(), args.offset(arguments));
        if let Some(b) = &mut self.batch
            && let Some(at) = b.table.place(id, offset, kind)
        {
            return Some((b.scratch.clone(), at, SLOT, false));
        }
        self.batch = None;
        let (mut table, scratch) = if list.enhanced_list7().is_some() {
            crate::indirect::open_batch_synced(
                list,
                (id, &args.buffer),
                &argument_copies(args),
                true,
                |bufs, out| self.unsynced_for_clamp(list, bufs, out),
            )?
        } else {
            let wait = self.wait_needed(list);
            crate::indirect::open_batch(list, (id, &args.buffer), &argument_copies(args), wait)?
        };
        self.host_pipeline = 0;
        self.clear_host_roots(true);
        let at = table.place(id, offset, kind)?;
        self.batch = Some(Batch { table, scratch: scratch.clone(), wrote: false, anywhere: false });
        if batches() == 3 {
            list.batch_opened();
        }
        Some((scratch, at, SLOT, true))
    }

    /// Indirect execution of a one-argument signature of `kind` (PC
    /// numbering: 0 draw, 1 indexed draw, 2 dispatch, 10 mesh dispatch) with
    /// records `stride` bytes apart at title address `arguments`, and the
    /// record count at `count` if the title gives one: the GPU reads them
    /// from the buffer's host copy, where earlier dispatches may have
    /// written them. False if it cannot run on the host.
    pub(crate) fn execute_indirect(
        &mut self,
        list: &HostList,
        (kind, stride, max): (u32, u32, u32),
        arguments: u64,
        count: Option<u64>,
    ) -> bool {
        #[cfg(feature = "diagnostics")]
        let mut mark = crate::copystat::stage_mark();
        let prof = crate::asked_for!("VICTORY_PROF_TABLES");
        let mut ei_t = prof.then(std::time::Instant::now);
        let mut ei_lookup_ns = 0u64;
        let mut ei_batch_ns = 0u64;
        let mut ei_prep_ns = 0u64;
        // Skip before the argument clamp can mutate the indirect buffer.
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            crate::pipeline::note_drop(self.pipeline as This);
            return false;
        }
        if crate::pipeline::is_builder(self.pipeline as This) && !crate::pipeline::builder_runs() {
            return false;
        }
        const DRAW: u32 = 0;
        const INDEXED: u32 = 1;
        const DISPATCH: u32 = 2;
        const MESH: u32 = 10;
        #[cfg(feature = "diagnostics")]
        let why = |what: &str| crate::pipeline::note_why(format!("indirect kind {kind}: {what}"));
        #[cfg(not(feature = "diagnostics"))]
        let why = |_: &str| {};
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            #[cfg(feature = "diagnostics")]
            crate::pipeline::note_drop(self.pipeline as This);
            return false;
        };
        if kind == DISPATCH && self.sky_miss_left_out(p) {
            once!("reflections' miss program left out for opaque and transparent surfaces (VICTORY_RAYMISS_KEEP=1 runs it)");
            return false;
        }
        // Indirect rectangles (the title's tiled lighting, 256
        // indirect draws a frame, makes their corners from the vertex
        // number) are completed by the pipeline's geometry stage: the
        // arguments stay the title's, three vertices a rectangle. They
        // cannot be expanded on the CPU, which does not know their count.
        // shortcut: in a pipeline without that stage, a rectangle with no
        // per-vertex inputs is drawn as its first triangle (three vertices,
        // half of it), and one with vertex buffers is not drawn.
        let made_rects = !p.rects
            && kind == DRAW
            && self.topology == RECTANGLES
            && !p.inputs.iter().any(|e| !e.per_instance);
        if made_rects {
            once!("indirect rectangles without vertex inputs drawn as their first triangle");
        }
        let matches_kind = match kind {
            DRAW | INDEXED => {
                (self.topology != RECTANGLES || made_rects || p.rects) && !p.compute && !p.mesh
            }
            MESH => !p.compute && p.mesh,
            DISPATCH => p.compute,
            _ => false,
        };
        if !matches_kind {
            why(&format!(
                "pipeline mismatch (compute {}, mesh {}, topology {})",
                p.compute, p.mesh, self.topology
            ));
            return false;
        }
        // The copies and clamp passes below are recorded past no mesh
        // pipeline (`crate::mesh_rest`; an execution's own one is bound
        // again by its bind).
        list.leave_mesh();
        let len = u64::from(stride) * u64::from(max.max(1));
        let Some(args) = crate::shadow::find_any(arguments, len) else {
            why("arguments outside title buffers");
            return false;
        };
        let counter = match count {
            Some(at) => match crate::shadow::find_any(at, 4) {
                Some(s) => Some((s, at)),
                None => {
                    why("count outside title buffers");
                    return false;
                }
            },
            None => None,
        };
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("ei.lookup", &mut mark);
        if let Some(t) = ei_t.as_mut() {
            ei_lookup_ns = t.elapsed().as_nanos() as u64;
            DRAW_PROF[0].fetch_add(ei_lookup_ns, Ordering::Relaxed);
            *t = std::time::Instant::now();
        }
        let Some(signature) = matches!(kind, DRAW | INDEXED | DISPATCH | MESH)
            .then(|| host_signature(kind, stride))
            .flatten()
        else {
            why("no host signature");
            return false;
        };
        // One record without a count: clamped in a batch (`batches`).
        let batch = if batches() > 0 && max == 1 && count.is_none() {
            args.refresh(list, arguments, len);
            self.batched(list, &args, (arguments, len), kind)
        } else {
            None
        };
        if batch.is_some() {
            self.window = None;
        }
        // A window of records clamped in one pass (`windows`): for single
        // records without a count buffer, drawn by shaders that store to no
        // buffer. Anything else ends the window: it uses the scratch buffer
        // or may write the arguments.
        const WINDOW_USE: usize = usize::MAX - 0x77;
        let offset = args.offset(arguments);
        let windowed = windows()
            && kind != DISPATCH
            && max == 1
            && count.is_none()
            && !p.stages.iter().any(|stage| stage.translated().stores);
        // Another host list (a new one after a cut, or this one after its
        // reset) has another scratch buffer, or this one's with old bytes.
        let win_gen = list.reset_gen();
        let new_win_list = if self.window_list_gen != win_gen {
            self.window_list_gen = win_gen;
            list.first_use(WINDOW_USE)
        } else {
            false
        };
        if !windowed || new_win_list {
            self.window = None;
        }
        let same = |w: &Window| w.copy == args.id() && w.kind == kind && w.stride == stride;
        let hit = self
            .window
            .as_ref()
            .filter(|w| same(w) && offset >= w.base)
            .filter(|w| (offset - w.base) % u64::from(w.step) == 0 && (offset - w.base) / u64::from(w.step) < u64::from(w.records))
            .map(|w| (w.scratch.clone(), offset - w.base, w.step, false));
        // The scratch buffer, the record's offset there, the step to the
        // next record there, and whether a clamp pass was recorded for it.
        let (bounded, at, _step, _clamped) = match batch.or(hit) {
            Some(hit) => hit,
            None => {
                // A record a short step after the last window's last one
                // (the same step as that window's, if it had one): the
                // title walks the buffer, so the ones that step apart
                // after it are clamped with it.
                let (step, records) = match &self.window {
                    Some(w) if windowed && same(w) => {
                        let last = w.base + u64::from(w.records - 1) * u64::from(w.step);
                        let step = offset.saturating_sub(last);
                        let walks = step >= u64::from(stride)
                            && step <= 256
                            && step % 4 == 0
                            && (w.records == 1 || step == u64::from(w.step));
                        if walks {
                            let fit = (args.left(arguments) / step).min(WINDOW_MOST) as u32;
                            (step as u32, (if w.records == 1 { 16 } else { w.records * 2 }).min(fit).max(1))
                        } else {
                            (stride, max)
                        }
                    }
                    _ => (stride, max),
                };
                args.refresh(list, arguments, len.max(u64::from(step) * u64::from(records)));
                if let Some((s, at)) = &counter {
                    s.refresh(list, *at, 4);
                }
                // Bounded first: the clamp binds a compute pipeline of its
                // own and copies clamped active records into a scratch
                // buffer at offset 0.
                let count_arg = counter.as_ref().map(|(s, at)| (&s.buffer, s.offset(*at)));
                // More than the record asked for: a window clamped ahead,
                // whose unfilled slots must not spend the list's budget.
                let bounded = if list.enhanced_list7().is_some() {
                    let candidates: [&ID3D12Resource; 2] = [
                        &args.buffer,
                        count_arg.map_or(&args.buffer, |(b, _)| b),
                    ];
                    let cand_len = if count_arg.is_some() { 2 } else { 1 };
                    let mut unsynced: [&ID3D12Resource; 2] = [&args.buffer; 2];
                    let (n, sync_before) = if records > 0 {
                        self.unsynced_for_clamp(list, &candidates[..cand_len], &mut unsynced)
                    } else {
                        (0, D3D12_BARRIER_SYNC_ALL_SHADING | D3D12_BARRIER_SYNC_COPY)
                    };
                    if windowed && records > 1 {
                        crate::indirect::bound_ahead_synced(
                            list,
                            (&args.buffer, offset),
                            (kind, step, records),
                            &unsynced[..n],
                            sync_before,
                        )
                    } else {
                        crate::indirect::bound_synced(
                            list,
                            (&args.buffer, offset),
                            count_arg,
                            (kind, step, records),
                            &unsynced[..n],
                            sync_before,
                        )
                    }
                } else {
                    let wait = self.wait_needed(list);
                    if windowed && records > 1 {
                        crate::indirect::bound_ahead(list, (&args.buffer, offset), (kind, step, records), wait)
                    } else {
                        crate::indirect::bound(list, (&args.buffer, offset), count_arg, (kind, step, records), wait)
                    }
                };
                let Some(bounded) = bounded else {
                    self.window = None;
                    self.quiet = false;
                    self.uav_synced.clear();
                    why("not bounded (no clamp, or arguments not 4-byte aligned)");
                    return false;
                };
                self.host_pipeline = 0;
                self.clear_host_roots(true);
                self.window = windowed.then(|| Window {
                    copy: args.id(),
                    kind,
                    stride,
                    step,
                    base: offset,
                    records,
                    scratch: bounded.clone(),
                });
                (bounded, 0, step, true)
            }
        };
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("ei.window_bound", &mut mark);
        if let Some(t) = ei_t.as_mut() {
            ei_batch_ns = t.elapsed().as_nanos() as u64;
            DRAW_PROF[1].fetch_add(ei_batch_ns, Ordering::Relaxed);
            *t = std::time::Instant::now();
        }
        let ran = match kind {
            DRAW | INDEXED => self.prepare(list, kind == INDEXED),
            MESH => self.prepare_for(list, false, true),
            DISPATCH => {
                let bound = self.bind(list, p, true);
                if bound {
                    note_defrag(p, None);
                }
                bound
            }
            _ => false,
        };
        if !ran {
            list.discard_pending_writes();
            why("prepare failed");
            return false;
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("ei.prepare_bind", &mut mark);
        if let Some(t) = ei_t.as_mut() {
            ei_prep_ns = t.elapsed().as_nanos() as u64;
            *t = std::time::Instant::now();
        }
        #[cfg(feature = "diagnostics")]
        list.note_op(|| {
            self.op_text(format!("indirect kind {kind} max {max} at {arguments:#x}"), kind == DISPATCH)
        });
        #[cfg(feature = "diagnostics")]
        let wbi_tok = list.wbi_begin(|| format!("indirect k={kind} max={max} {}", p.name));
        // SAFETY: an open list with everything set; the scratch buffer and
        // host copies are kept alive by the list, and the signature is cached.
        unsafe {
            list.list.ExecuteIndirect(
                signature,
                max,
                &bounded,
                at,
                counter.as_ref().map(|(s, _)| &s.buffer),
                counter.as_ref().map_or(0, |(s, at)| s.offset(*at)),
            )
        };
        #[cfg(feature = "diagnostics")]
        list.wbi_end(wbi_tok);
        if let Some(t) = ei_t.as_ref() {
            let ei_exec_ns = t.elapsed().as_nanos() as u64;
            DRAW_PROF[5].fetch_add(ei_exec_ns, Ordering::Relaxed);
            let total_ns = ei_lookup_ns + ei_batch_ns + ei_prep_ns + ei_exec_ns;
            if total_ns >= 2_000_000 && crate::frame::current() >= 400 {
                static SLOW_EI_LOGS: AtomicU64 = AtomicU64::new(0);
                if SLOW_EI_LOGS.fetch_add(1, Ordering::Relaxed) < 32 {
                    tracing::info!(
                        ms = format_args!("{:.2}", total_ns as f64 / 1e6),
                        lookup_us = ei_lookup_ns / 1000,
                        batch_us = ei_batch_ns / 1000,
                        prep_us = ei_prep_ns / 1000,
                        exec_us = ei_exec_ns / 1000,
                        kind,
                        max,
                        pso = %p.name,
                        "slow execute_indirect"
                    );
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        list.ran_indirect(p.pso.as_raw() as usize, &p.name, kind, max, &self.user);
        if kind == DISPATCH {
            if crate::barstat::on() {
                let access = self.barstat_access(p, true).map(|mut a| {
                    a.range(arguments, u64::from(stride) * u64::from(max.max(1)), false);
                    if let Some(c) = count {
                        a.range(c, 4, false);
                    }
                    a
                });
                self.bar.dispatch(access, true);
            }
            self.buffers_written(list);
        } else {
            self.drew(list, Some(p));
        }
        // The stand-in for reflections after the program that gives rays
        // that found nothing the sky (`crate::ambient`, `Role::Miss`): the
        if kind == DISPATCH
            && let Some(role @ crate::ambient::Role::Miss) = p.stages.first().and_then(|s| s.shader.ambient)
            && crate::ambient::on(role)
            && self.ambient(list, p, role)
        {
            self.host_pipeline = 0;
            self.clear_host_roots(true);
        }
        self.finish_depth_writes(list);
        // The scratch buffer stays readable as arguments: the next draw of
        // the window reads it with no barrier, and the next clamp moves it
        // back (`crate::indirect`).
        if kind == DISPATCH {
            DISPATCHED.fetch_add(1, Ordering::Relaxed);
        } else {
            DRAWN.fetch_add(1, Ordering::Relaxed);
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("ei.after", &mut mark);
        true
    }
}

/// `DispatchX`: the counts are threads (the console's dispatch initiator bit
/// "use thread dimensions"; DexNom/VIctory bc3cd4b0). Taken for groups, a
/// rehydration stage of the structure builder ran up to 64 times its threads
/// and stored over the structures after its own (runs light-1 to light-9).
const THREAD_DIMENSIONS: u32 = 0x20;

/// The groups of `size` threads that hold `threads`.
fn dispatch_groups(threads: [u32; 3], size: [u32; 3]) -> [u32; 3] {
    std::array::from_fn(|i| threads[i].div_ceil(size[i]))
}

/// Where a compute pipeline's user data has a word the host computes: the
/// root parameter and the dword in it.
fn compute_word(p: &HostPipeline, kind: u32) -> Option<(u32, u32)> {
    let stage = p.stages.first().filter(|_| p.compute)?;
    let (param, _) = stage.user_data?;
    let word = stage.translated().host.user_data.iter().find(|u| u.root == RootType::Other(kind))?;
    Some((param, word.index))
}

#[cfg(test)]
mod thread_tests {
    use super::*;

    #[test]
    fn threads_are_counted_in_the_programs_groups() {
        assert_eq!(dispatch_groups([8847, 1, 1], [64, 1, 1]), [139, 1, 1]);
        assert_eq!(dispatch_groups([74, 1, 1], [64, 1, 1]), [2, 1, 1]);
        assert_eq!(dispatch_groups([32, 1, 1], [32, 1, 1]), [1, 1, 1]);
        assert_eq!(dispatch_groups([0, 12, 9], [64, 4, 4]), [0, 3, 3]);
    }
}

/// The host command signature for one argument of `kind` with records
/// `stride` bytes apart (no root arguments, so no root signature), made
/// once and cached per thread as a `'static` reference (zero COM refcount
/// traffic per indirect execution and zero COM calls during thread teardown).
fn host_signature(kind: u32, stride: u32) -> Option<&'static ID3D12CommandSignature> {
    type Entry = ((u32, u32), &'static ID3D12CommandSignature);
    static MADE: std::sync::Mutex<Vec<Entry>> = std::sync::Mutex::new(Vec::new());
    thread_local! {
        static CACHE: std::cell::RefCell<Vec<Entry>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let key = (kind, stride);
    if let Ok(Some(sig)) = CACHE.try_with(|cache| {
        cache
            .borrow()
            .iter()
            .find_map(|&(k, s)| (k == key).then_some(s))
    }) {
        return Some(sig);
    }
    let sig = {
        let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&(_, s)) = made.iter().find(|&&(k, _)| k == key) {
            s
        } else {
            let argument = D3D12_INDIRECT_ARGUMENT_DESC {
                Type: D3D12_INDIRECT_ARGUMENT_TYPE(kind as i32),
                ..Default::default()
            };
            let desc = D3D12_COMMAND_SIGNATURE_DESC {
                ByteStride: stride,
                NumArgumentDescs: 1,
                pArgumentDescs: &argument,
                NodeMask: 0,
            };
            let mut signature: Option<ID3D12CommandSignature> = None;
            // SAFETY: a description of one argument; no root arguments.
            let result = unsafe {
                crate::host::host()?.device.CreateCommandSignature(
                    &desc,
                    None::<&ID3D12RootSignature>,
                    &mut signature,
                )
            };
            if let Err(e) = result {
                once!(error = %e, kind, stride, "host command signature refused");
                return None;
            }
            let sig: &'static ID3D12CommandSignature = Box::leak(Box::new(signature?));
            made.push((key, sig));
            sig
        }
    };
    let _ = CACHE.try_with(|cache| {
        let mut cache = cache.borrow_mut();
        if !cache.iter().any(|&(k, _)| k == key) {
            cache.push((key, sig));
        }
    });
    Some(sig)
}

/// Gets what a shader reads or writes through a view ready: buffer data
/// copied, textures moved to the state they need.
pub(crate) fn view_kind(view: &View) -> Option<ResourceType> {
    match view {
        View::Shader(..) | View::Placed(false, ..) => Some(ResourceType::Srv),
        View::Unordered(..) | View::Placed(true, ..) => Some(ResourceType::Uav),
        _ => None,
    }
}

/// The host state a depth view needs of its texture: the read state if the
/// view writes no plane the format has (the title's read-only flags), else
/// the write state.
/// shortcut: whole textures have one state, so a view that writes one of
/// two planes counts as writing.
fn depth_state(texture: &ID3D12Resource, desc: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>) -> u32 {
    // D16_UNORM and D32_FLOAT: depth formats without a stencil plane.
    const ONE_PLANE: [i32; 2] = [55, 40];
    let Some(desc) = desc else {
        return DEPTH_WRITE;
    };
    let format = if desc.Format.0 == 0 {
        // SAFETY: a live texture; a view without a format has its own.
        unsafe { texture.GetDesc() }.Format.0
    } else {
        desc.Format.0
    };
    let mut needed = D3D12_DSV_FLAG_READ_ONLY_DEPTH.0;
    if !ONE_PLANE.contains(&format) {
        needed |= D3D12_DSV_FLAG_READ_ONLY_STENCIL.0;
    }
    if desc.Flags.0 & needed == needed {
        DEPTH_READ
    } else {
        DEPTH_WRITE
    }
}

/// A few things, up to `N` of them without memory of the heap: what a draw's
/// tables are gone through with, some six lists a stage.
pub(crate) struct Few<T, const N: usize> {
    few: [T; N],
    len: usize,
    /// All of them, if they are more.
    many: Vec<T>,
}

impl<T: Copy + Default, const N: usize> Default for Few<T, N> {
    fn default() -> Self {
        Few { few: [T::default(); N], len: 0, many: Vec::new() }
    }
}

impl<T: Copy, const N: usize> Few<T, N> {
    fn push(&mut self, what: T) {
        if self.many.is_empty() && self.len < N {
            self.few[self.len] = what;
            self.len += 1;
        } else {
            if self.many.is_empty() {
                self.many.extend_from_slice(&self.few);
            }
            self.many.push(what);
        }
    }

    fn dedup(&mut self)
    where
        T: PartialEq,
    {
        if self.many.is_empty() {
            if self.len <= 1 {
                return;
            }
            let mut write = 1;
            for read in 1..self.len {
                if self.few[read] != self.few[write - 1] {
                    self.few[write] = self.few[read];
                    write += 1;
                }
            }
            self.len = write;
        } else {
            self.many.dedup();
            if self.many.len() <= N {
                let n = self.many.len();
                self.few[..n].copy_from_slice(&self.many);
                self.len = n;
                self.many.clear();
            }
        }
    }
}

impl<T: PartialEq, const N: usize> PartialEq for Few<T, N> {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl<T: Eq, const N: usize> Eq for Few<T, N> {}

impl<T: std::fmt::Debug, const N: usize> std::fmt::Debug for Few<T, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<T, const N: usize> std::ops::Deref for Few<T, N> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        if self.many.is_empty() { &self.few[..self.len] } else { &self.many }
    }
}

impl<T, const N: usize> std::ops::DerefMut for Few<T, N> {
    fn deref_mut(&mut self) -> &mut [T] {
        if self.many.is_empty() { &mut self.few[..self.len] } else { &mut self.many }
    }
}

/// A reader whose entries of a [`FreshTable`] were brought up to date at the
/// table's epoch, plus whether those entries read the tested depth target.
#[derive(Clone, Copy, Default)]
struct ReadyReader {
    plan: usize,
    tested_depth: usize,
    direct_len: u32,
    stores: bool,
    image_stores: bool,
    depth: bool,
}

impl ReadyReader {
    #[inline]
    fn same_reader(&self, other: &Self) -> bool {
        self.plan == other.plan
            && self.direct_len == other.direct_len
            && self.stores == other.stores
            && self.image_stores == other.image_stores
            && self.tested_depth == other.tested_depth
    }
}

/// Inline-1 / spilled-Vec storage for [`FreshTable`]'s ready readers in
/// exactly 24 bytes so `((u64, u32, u64), FreshTable)` stays inside one
/// 64-byte cache line while avoiding heap allocations for the 99% 0- and
/// 1-reader tables.
union ReadyStorage {
    empty: (),
    one: ReadyReader,
    many: std::mem::ManuallyDrop<Vec<ReadyReader>>,
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadyMode {
    Empty = 0,
    One = 1,
    Many = 2,
}

/// A table made afresh in dynamic slots, in a list ([`State::tables`]).
struct FreshTable {
    first: u32,
    mode: ReadyMode,
    /// True when every non-CBV slot in this table is a read-only buffer SRV
    /// (`listed.is_buffer_srv`), allowing `find_ready` to validate against
    /// `list.write_epoch() + watch::changes()` across texture state barriers,
    /// indirect batch opens, and `tested_depth` changes.
    buf_only: bool,
    /// True once `HostHeap::strides` has been populated for this table's
    /// dynamic slots (`first..first+n`). Stages without `SLOT_STRIDES` /
    /// `SLOT_TABLE_STRIDES` skip WC stride writes; if a later stride-reading
    /// stage reuses this table, its strides are backfilled on demand.
    strides_written: bool,
    /// The list's epoch ([`HostList::epoch`], or [`HostList::write_epoch`] when
    /// `buf_only`) at which all its entries that these readers read were brought
    /// up to date, and whether that read the tested depth target.
    epoch: u64,
    ready: ReadyStorage,
}

impl Drop for FreshTable {
    fn drop(&mut self) {
        if self.mode == ReadyMode::Many {
            // SAFETY: `self.mode == ReadyMode::Many` guarantees `self.ready.many`
            // is the active union variant and has not been dropped yet.
            unsafe { std::mem::ManuallyDrop::drop(&mut self.ready.many) };
        }
    }
}

impl FreshTable {
    fn new(first: u32, buf_only: bool, strides_written: bool) -> Self {
        Self {
            first,
            mode: ReadyMode::Empty,
            buf_only,
            strides_written,
            epoch: 0,
            ready: ReadyStorage { empty: () },
        }
    }

    fn ready_slice(&self) -> &[ReadyReader] {
        match self.mode {
            ReadyMode::Empty => &[],
            // SAFETY: `self.mode == ReadyMode::One` guarantees `self.ready.one` is initialized.
            ReadyMode::One => std::slice::from_ref(unsafe { &self.ready.one }),
            // SAFETY: `self.mode == ReadyMode::Many` guarantees `self.ready.many` is initialized.
            ReadyMode::Many => unsafe { self.ready.many.as_slice() },
        }
    }

    #[cfg(test)]
    fn ready_capacity(&self) -> usize {
        match self.mode {
            ReadyMode::Empty | ReadyMode::One => 0,
            // SAFETY: `self.mode == ReadyMode::Many` guarantees `self.ready.many` is initialized.
            ReadyMode::Many => unsafe { self.ready.many.capacity() },
        }
    }

    fn find_ready(&self, epoch: u64, reader: &ReadyReader) -> Option<bool> {
        (self.epoch == epoch)
            .then(|| self.ready_slice().iter().find(|r| r.same_reader(reader)).map(|r| r.depth))
            .flatten()
    }

    fn note_ready(&mut self, epoch: u64, mut reader: ReadyReader, depth: bool) {
        reader.depth = depth;
        if self.epoch != epoch {
            self.epoch = epoch;
            match self.mode {
                ReadyMode::Empty | ReadyMode::One => {
                    self.ready = ReadyStorage { one: reader };
                    self.mode = ReadyMode::One;
                }
                ReadyMode::Many => {
                    // Preserve existing heap Vec capacity across epoch resets.
                    // SAFETY: `self.mode == ReadyMode::Many` guarantees `self.ready.many` is active.
                    let vec = unsafe { &mut *self.ready.many };
                    vec.clear();
                    vec.push(reader);
                }
            }
            return;
        }
        match self.mode {
            ReadyMode::Empty => {
                self.ready = ReadyStorage { one: reader };
                self.mode = ReadyMode::One;
            }
            ReadyMode::One => {
                // SAFETY: `self.mode == ReadyMode::One` guarantees `self.ready.one` is active.
                let first = unsafe { self.ready.one };
                let mut vec = Vec::with_capacity(4);
                vec.push(first);
                vec.push(reader);
                self.ready = ReadyStorage { many: std::mem::ManuallyDrop::new(vec) };
                self.mode = ReadyMode::Many;
            }
            ReadyMode::Many => {
                // SAFETY: `self.mode == ReadyMode::Many` guarantees `self.ready.many` is active.
                let vec = unsafe { &mut *self.ready.many };
                if vec.len() < 16 {
                    vec.push(reader);
                }
            }
        }
    }
}

/// Whether an entry of a table not made afresh, read again in a list for the
/// same reader with nothing changed in the list since, is left as it is
/// (`VICTORY_TABLE_SAME`, default on; `0` re-walks every entry on every draw).
/// Uses separate `SAME_BUF_ENTRIES` (`write_epoch`) and `SAME_ENTRIES` (`epoch`,
/// `tested_depth`, and write flags) caches for non-UAV entries and skips
/// caching whenever residency staging deferred.
fn table_same() -> bool {
    crate::toggled!("VICTORY_TABLE_SAME")
}

/// Fast 64-bit hash of descriptor record words (`~200K` slots/frame).
#[derive(Default)]
struct RecordHash(u64);

impl RecordHash {
    #[inline]
    fn add(&mut self, [a, b, c]: [u32; 3]) {
        const K1: u64 = 0x9e37_79b9_7f4a_7c15;
        const K2: u64 = 0x517c_c1b7_2722_0a95;
        let lo = (u64::from(a) << 32) | u64::from(b);
        let h = (self.0 ^ lo.wrapping_add(K1)).wrapping_mul(K2);
        let h = h ^ (h >> 32);
        let h = (h ^ u64::from(c).wrapping_add(K2)).wrapping_mul(K1);
        self.0 = h ^ (h >> 29);
    }
}

#[allow(dead_code)]
fn readable(list: &HostList, kind: ResourceType, view: &View) {
    readable_uav(list, kind, view, STORES.get(), IMAGE_STORES.get());
}

/// Fast-path `readable_uav` for entries cached in `ListViews`: non-texture
/// buffer views with a pre-resolved `buf_copy` refresh/declare writes directly
/// without `placed_texture`, `buffer_copy`, `shadow::find`, `Arc::clone`, or
/// texture state/alias/seed checks. Any texture view (including `View::Unordered`
/// texture UAVs, where `is_texture_view` is false!) has `buf_copy == None` and
/// falls through to full `readable_uav`.
fn readable_listed_uav(
    list: &HostList,
    kind: ResourceType,
    view: Option<&View>,
    buf_copy: Option<&(std::sync::Arc<crate::shadow::Shadow>, u64, u64)>,
    buf_stores: bool,
    img_stores: bool,
) {
    if let Some((shadow, address, len)) = buf_copy {
        shadow.refresh(list, *address, *len);
        if kind == ResourceType::Uav {
            if buf_stores {
                shadow.shader_writes(list, *address, *len, 0);
            } else {
                #[cfg(feature = "diagnostics")]
                {
                    crate::copystat::add(crate::copystat::C::GpuWritesLeftOut, 1);
                    crate::copystat::add(crate::copystat::C::GpuWritesLeftOutBytes, *len);
                }
            }
        }
        return;
    }
    if let Some(view) = view {
        readable_uav(list, kind, view, buf_stores, img_stores);
    }
}

fn readable_uav(list: &HostList, kind: ResourceType, view: &View, buf_stores: bool, img_stores: bool) {
    #[cfg(feature = "diagnostics")]
    let mut mark = crate::copystat::stage_mark();
    const UNORDERED_ACCESS: u32 = 0x8;
    let placed = crate::descriptor::host::placed_texture(view);
    let view = placed.as_ref().unwrap_or(view);
    // Buffer views read title memory: their range is copied at submission;
    // what shaders write through unordered access goes back to it after.
    if placed.is_none()
        && let Some((shadow, address, len)) = crate::descriptor::host::buffer_copy(view)
    {
        shadow.refresh(list, address, len);
        if kind == ResourceType::Uav {
            // A shader that cannot store to this buffer leaves the range as
            // the title has it: nothing to find afterwards.
            if buf_stores {
                shadow.shader_writes(list, address, len, 0);
            } else {
                #[cfg(feature = "diagnostics")]
                {
                    crate::copystat::add(crate::copystat::C::GpuWritesLeftOut, 1);
                    crate::copystat::add(crate::copystat::C::GpuWritesLeftOutBytes, len);
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("rd.buffer", &mut mark);
        return;
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::stage("rd.buffer", &mut mark);
    match (view, kind) {
        (View::Shader(resource, _), ResourceType::Srv) => {
            // A view the title placed, in another format, in the memory of
            // a texture the host writes: that texture's texels, copied on
            // the host (title memory does not have them).
            crate::texture::seed_pending(list, *resource as This);
            let aliased = crate::resource::alias_of(*resource as This)
                .is_some_and(|source| crate::texture::alias(list, *resource as This, source.get()));
            if !aliased
                && let Some(t) = crate::resource::host_copy(*resource as This)
                && t.flags() & 0x7 == 0
            {
                // (A texture the title writes: no target, depth or unordered
                // access, `crate::texture::title_written`.)
                // Of a texture the title placed, the levels the view shows.
                let first = match (&placed, view) {
                    (Some(_), View::Shader(_, Some(desc))) => crate::resource::first_mip(desc),
                    _ => 0,
                };
                crate::texture::upload_from(list, *resource as This, first);
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("rd.texture", &mut mark);
            // A depth texture shaders also write: what they wrote, first.
            list.twin_use(*resource as This, false, false);
            // The depth target the draw only tests is read in both ways at
            // once: both read states, which its preparation asks for too.
            let (tested, _) = TESTED_DEPTH.get();
            let state = if tested != 0 && tested == *resource {
                TESTED_DEPTH.set((tested, true));
                DEPTH_READ | SHADER_RESOURCE
            } else {
                SHADER_RESOURCE
            };
            crate::list::queue_state(list, *resource as This, state);
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("rd.state", &mut mark);
            // `VICTORY_DUMP_READS=1`: textures shaders read are dumped with the targets too
            // (a pass's input written in an earlier frame, which no pass of the frame writes).
            #[cfg(feature = "diagnostics")]
            {
                static READS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                // Only textures the card writes (targets, depth, unordered access), not materials.
                if *READS.get_or_init(|| crate::switch::on("VICTORY_DUMP_READS"))
                    && crate::resource::host_copy(*resource as This).is_some_and(|t| t.flags() & 0x7 != 0)
                {
                    crate::capture::note_target(*resource as This);
                }
            }
            #[cfg(feature = "diagnostics")]
            if tracing::enabled!(tracing::Level::DEBUG)
                && let Some(t) = crate::resource::host_resource(*resource as This)
            {
                // SAFETY: a live resource.
                let d = unsafe { t.GetDesc() };
                if d.Flags.0 & 7 == 0 {
                    tracing::debug!(
                        resource = format_args!("{resource:#x}"),
                        ?d,
                        "a shader reads a texture the title fills"
                    );
                }
            }
        }
        (View::Unordered(resource, _, _), ResourceType::Uav) => {
            let img_writes = img_stores;
            #[cfg(feature = "diagnostics")]
            if img_writes {
                crate::capture::note_target(*resource as This);
            }
            if img_writes {
                // Some compute-written textures are also read by the title CPU.
                list.texture_written(*resource as This);
            }
            // Unordered access to a depth texture is its colour twin's.
            if !list.twin_use(*resource as This, true, img_writes) {
                crate::list::queue_state(list, *resource as This, UNORDERED_ACCESS);
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("rd.uav", &mut mark);
        }
        _ => {}
    }
}

/// The pixel shaders whose draws get their slots listed
/// ([`State::slots_text`]): `VICTORY_LIST_SLOTS`, hash prefixes separated
/// by commas. None by default.
#[cfg(feature = "diagnostics")]
fn list_slots() -> &'static [String] {
    static LIST: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    LIST.get_or_init(|| {
        std::env::var("VICTORY_LIST_SLOTS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    })
}

/// A fingerprint of the 4 KiB of title memory at `at` (FNV-1a, 64 bits; of
/// 4 KiB of zeros it is always the same value, which `slots.py` knows), or
/// "unreadable".
#[cfg(feature = "diagnostics")]
fn print_4k(at: u64) -> String {
    let mut bytes = [0u8; 4096];
    if at == 0 || !crate::host::read_into(at as *const u8, &mut bytes) {
        return "unreadable".into();
    }
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for b in bytes {
        hash = (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The `bytes` of title memory at `at`: how many are mapped, and the
/// fingerprints of the first and the last 4 KiB (a texture's smallest
/// levels lie first, its largest last).
#[cfg(feature = "diagnostics")]
fn memory_state(at: u64, bytes: u64) -> String {
    let mapped = crate::texture::mapped_bytes(at as *const u8, bytes as usize);
    let last = at + bytes.saturating_sub(4096);
    format!("memory={at:#x} mapped={mapped}/{bytes} first4k={} last4k={}", print_4k(at), print_4k(last))
}

/// Title texture `this` for the frame listing: its size, whether it has a
/// host copy (not made here), its staging buffer's state, whether the host
/// copied into it, and its memory ([`memory_state`]).
#[cfg(feature = "diagnostics")]
fn texture_state(this: This) -> String {
    let Some((at, desc)) = crate::resource::texture_memory(this) else {
        return "not a texture".into();
    };
    // SAFETY: 56 bytes in the description's layout.
    let words = unsafe { std::ptr::from_ref(&desc).cast::<[u32; 14]>().read_unaligned() };
    let bytes = crate::resource::placed_bytes(&words).unwrap_or(0);
    let staged = match crate::texture::staged_state(this) {
        Some((uploaded, dirty)) => format!("staged=yes uploaded={uploaded} dirty={dirty}"),
        None => "staged=no".into(),
    };
    format!(
        "{}x{} f{} levels={} host_copy={} {staged} host_written={} title_fills={} {}",
        u64::from(words[4]) | u64::from(words[5]) << 32,
        words[6],
        words[8],
        words[7] >> 16,
        crate::resource::host_made(this).is_some(),
        crate::texture::host_wrote(this as usize),
        crate::resource::title_fills(this),
        memory_state(at as u64, bytes)
    )
}

/// A view of the title's heap for the frame listing: a texture with its
/// state ([`texture_state`]; a placed one that has no resource yet with
/// its memory alone), anything else in a few words.
#[cfg(feature = "diagnostics")]
fn view_state(view: Option<&View>) -> String {
    match view {
        None => "no view".into(),
        Some(View::Placed(false, r, d)) if r[0] != 1 => {
            let address = u64::from(d[10]) | u64::from(d[11]) << 32;
            let state = match crate::resource::texture_at_made(address, r) {
                Some(this) => texture_state(this),
                None => format!(
                    "{}x{} f{} levels={} resource=none {}",
                    u64::from(r[4]) | u64::from(r[5]) << 32,
                    r[6],
                    r[8],
                    r[7] >> 16,
                    memory_state(address, crate::resource::placed_bytes(r).unwrap_or(0))
                ),
            };
            // (Last, so that readers of the older lines still find
            // theirs: the level the view starts at, and how many it shows.)
            format!("placed texture view_format={} {state} view_levels={}+{}", d[0], d[4], d[5] as i32)
        }
        Some(View::Shader(r, d)) if crate::resource::texture_memory(*r as This).is_some() => {
            format!(
                "texture object {r:#x} view_format={} {} view_levels={}",
                d.as_ref().map_or(0, |d| d[0]),
                texture_state(*r as This),
                d.as_ref().map_or("all".to_owned(), |d| format!("{}+{}", d[4], d[5] as i32))
            )
        }
        Some(v) => format!("{v:?}").chars().take(80).collect(),
    }
}

/// A view in a few words (diagnostics builds).
#[cfg(feature = "diagnostics")]
fn describe(view: Option<&View>) -> String {
    let texture = |r: This| {
        crate::resource::host_made(r).map(|t| {
            // SAFETY: a live resource.
            let d = unsafe { t.GetDesc() };
            format!("{}x{} f{} flags {:#x} of {r:?}", d.Width, d.Height, d.Format.0, d.Flags.0)
        })
    };
    match view {
        None => "no view".into(),
        Some(v @ View::Shader(r, _)) => texture(*r as This)
            .unwrap_or_else(|| format!("buffer {:?}", crate::descriptor::host::buffer_range(v))),
        Some(v @ View::Unordered(r, ..)) => match texture(*r as This) {
            Some(t) => format!("uav texture {t}"),
            None => format!(
                "uav resource {r:#x} buffer {:?}",
                crate::descriptor::host::buffer_range(v)
            ),
        },
        Some(View::Placed(u, r, d)) => format!(
            "placed uav={u} dim {} {}x{} f{} layout {:#x} at {:#x}",
            r[0],
            u64::from(r[4]) | u64::from(r[5]) << 32,
            r[6],
            r[8],
            r[11],
            u64::from(d[10]) | u64::from(d[11]) << 32
        ),
        // The first four values, as a colour rectangle's constants are.
        Some(View::Constant(address, size))
            if *size >= 16 && crate::texture::committed(*address as *const u8, 16) =>
        {
            // SAFETY: 16 committed bytes of title memory.
            let v = unsafe { (*address as *const [f32; 4]).read_unaligned() };
            format!("Constant({address:#x}, {size}) {v:?}")
        }
        Some(v) => format!("{v:?}").chars().take(60).collect(),
    }
}

/// The console's own primitive topologies.
const TRIANGLE_FAN: u32 = 6;
const RECTANGLES: u32 = 17;
const LINE_LOOP: u32 = 18;
const QUADS: u32 = 19;
const QUAD_STRIP: u32 = 20;

/// Effective `(width, height)` of a bound render target view at its mip slice.
fn rtv_bounds(texture: &ID3D12Resource, desc: Option<&D3D12_RENDER_TARGET_VIEW_DESC>) -> Option<(i32, i32)> {
    // SAFETY: a live resource.
    let r = unsafe { texture.GetDesc() };
    if r.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        return None;
    }
    let mip = match desc {
        // SAFETY: each arm reads the union variant matching `d.ViewDimension`.
        Some(d) => unsafe {
            match d.ViewDimension {
                D3D12_RTV_DIMENSION_TEXTURE1D => d.Anonymous.Texture1D.MipSlice,
                D3D12_RTV_DIMENSION_TEXTURE1DARRAY => d.Anonymous.Texture1DArray.MipSlice,
                D3D12_RTV_DIMENSION_TEXTURE2D => d.Anonymous.Texture2D.MipSlice,
                D3D12_RTV_DIMENSION_TEXTURE2DARRAY => d.Anonymous.Texture2DArray.MipSlice,
                D3D12_RTV_DIMENSION_TEXTURE3D => d.Anonymous.Texture3D.MipSlice,
                _ => 0,
            }
        },
        None => 0,
    };
    let w = (r.Width >> mip).max(1).min(i32::MAX as u64) as i32;
    let h = if r.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE1D {
        1
    } else {
        (r.Height >> mip).max(1).min(i32::MAX as u32) as i32
    };
    Some((w, h))
}

/// Effective `(width, height)` of a bound depth-stencil view at its mip slice.
fn dsv_bounds(texture: &ID3D12Resource, desc: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>) -> (i32, i32) {
    // SAFETY: a live resource.
    let r = unsafe { texture.GetDesc() };
    let mip = match desc {
        // SAFETY: each arm reads the union variant matching `d.ViewDimension`.
        Some(d) => unsafe {
            match d.ViewDimension {
                D3D12_DSV_DIMENSION_TEXTURE1D => d.Anonymous.Texture1D.MipSlice,
                D3D12_DSV_DIMENSION_TEXTURE1DARRAY => d.Anonymous.Texture1DArray.MipSlice,
                D3D12_DSV_DIMENSION_TEXTURE2D => d.Anonymous.Texture2D.MipSlice,
                D3D12_DSV_DIMENSION_TEXTURE2DARRAY => d.Anonymous.Texture2DArray.MipSlice,
                _ => 0,
            }
        },
        None => 0,
    };
    let w = (r.Width >> mip).max(1).min(i32::MAX as u64) as i32;
    let h = if r.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE1D {
        1
    } else {
        (r.Height >> mip).max(1).min(i32::MAX as u32) as i32
    };
    (w, h)
}

/// Clamps `rect` to `[0..width, 0..height]` when target bounds are present so
/// the viewport/scissor render area never exceeds the smallest bound target.
fn clamp_scissor(rect: RECT, bounds: Option<(i32, i32)>) -> RECT {
    match bounds {
        Some((w, h)) => {
            let left = rect.left.clamp(0, w);
            let top = rect.top.clamp(0, h);
            RECT {
                left,
                top,
                right: rect.right.clamp(left, w),
                bottom: rect.bottom.clamp(top, h),
            }
        }
        None => rect,
    }
}

/// Fixed-function state, straight onto the host list.
pub(crate) fn viewports(list: &HostList, viewports: &[D3D12_VIEWPORT]) {
    // SAFETY: an open list.
    unsafe { list.list.RSSetViewports(viewports) };
}

pub(crate) fn scissors(list: &HostList, rects: &[RECT]) {
    // SAFETY: an open list.
    unsafe { list.list.RSSetScissorRects(rects) };
}

pub(crate) fn blend_factor(list: &HostList, factor: Option<&[f32; 4]>) {
    // SAFETY: an open list.
    unsafe { list.list.OMSetBlendFactor(factor) };
}

pub(crate) fn stencil_ref(list: &HostList, reference: u32) {
    #[cfg(feature = "diagnostics")]
    crate::capture::op(std::ptr::from_ref(list) as usize, || format!("STENCIL REF {reference:#x}"));
    // SAFETY: an open list.
    unsafe { list.list.OMSetStencilRef(reference) };
}

pub(crate) fn depth_bounds(list: &HostList, min: f32, max: f32) {
    #[cfg(feature = "diagnostics")]
    crate::capture::op(std::ptr::from_ref(list) as usize, || {
        format!("DEPTH BOUNDS {min}..{max}")
    });
    if crate::host::host().is_some_and(|h| h.depth_bounds())
        && let Ok(l1) = list.list.cast::<ID3D12GraphicsCommandList1>()
    {
        // SAFETY: an open list on a device that supports depth bounds.
        unsafe { l1.OMSetDepthBounds(min, max) };
    }
}

/// The frame [`PASS_FRAME_NANOS`] counts for, and the nanoseconds its runs
/// of the pass over textures picked by index took ([`texspk_pass_ms`]).
static PASS_FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
static PASS_FRAME_NANOS: AtomicU64 = AtomicU64::new(0);

/// The milliseconds a frame's runs of the pass over textures picked by index
/// take together at most (`VICTORY_TEXSPK_PASS_MS=<n>`, 1 to 1000; unset or
/// 0: each run within `VICTORY_TEXTURE_STAGE_MS` alone, as before). The
/// slots left wait for the next frame's runs, as those past a run's time do
/// now; runs before a bake keep their own budget.
///
/// The pass runs several times a frame (its own, the early one at the
/// frame's first draw, 16 ms each in the launcher): walking through the
/// world it took 2.2-2.7 s of each 5 seconds in the stretches with frames
/// over 50 ms (3,000 uploads a second, every one through a staging buffer
/// made for it and detiled whole), 0.6-0.9 s in calm ones. With 8 ms (RTX
/// 4090, Ryzen 9 7950X3D, DLSS Quality, no frame cap, the walking route
/// through the first boat mission) the mean went from 39.4 to 47.0 fps.
/// What changes for the picture: a texture picked by index may show a frame
/// or more later in such a burst (its slot shows what it showed until then,
/// `VICTORY_SHOW_NEW_LATER`).
fn texspk_pass_ms() -> Option<u64> {
    static MS: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("VICTORY_TEXSPK_PASS_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&ms| ms > 0)
            .map(|ms| ms.min(1000))
    })
}

/// A run's time within the frame's cap of `cap_ms` milliseconds when the
/// frame's runs took `spent_ns` nanoseconds already: no more than `span`.
fn pass_span_left(span: std::time::Duration, cap_ms: u64, spent_ns: u64) -> std::time::Duration {
    let cap = std::time::Duration::from_millis(cap_ms);
    span.min(cap.saturating_sub(std::time::Duration::from_nanos(spent_ns)))
}

/// Effective per-frame texture pass cap in milliseconds from the configured
/// `VICTORY_TEXSPK_PASS_MS` baseline.
///
/// Cards with > 12 GiB VRAM and free room get twice the baseline cap (capped
/// at 1000 ms) so larger staging budgets can drain, and an active catch-up
/// burst (`fresh_due >= 512`, `room`, not critically low on commit) scales up
/// the time ceiling (3x on `<= 12 GiB`, 12x on `> 12 GiB`, e.g. 96 ms for an
/// 8 ms baseline) so a 38,000-slot scene-load backlog clears white/untextured
/// models in ~2 seconds instead of stretching across ~225 frames, while
/// returning immediately to the calm cap as soon as the fresh backlog clears.
/// Cards at `<= 12 GiB`, full cards (`!room`), or critical commit pressure keep
/// the baseline cap.
fn texspk_cap_ms(
    base_cap_ms: u64,
    vram_budget: Option<u64>,
    room: bool,
    pressured: bool,
    catchup_active: bool,
) -> u64 {
    const GIB: u64 = 1 << 30;
    if !room || pressured {
        return base_cap_ms;
    }
    let large_vram = vram_budget.is_some_and(|b| b > 12 * GIB);
    let scaled = match (large_vram, catchup_active) {
        (true, true) => base_cap_ms.saturating_mul(12),
        (false, true) => base_cap_ms.saturating_mul(3),
        (true, false) => base_cap_ms.saturating_mul(2),
        (false, false) => base_cap_ms,
    };
    scaled.min(1000)
}

/// Preserve the existing per-axis clamp and check the grid before submitting it.
fn direct_mesh_grid(groups: [u32; 3]) -> Option<([u32; 3], u32)> {
    // DirectX-Headers d3d12.h. The pinned windows bindings omit this constant.
    const D3D12_MS_DISPATCH_MAX_THREAD_GROUPS_PER_GRID: u64 = 0x3f_ffff;
    let dims = groups.map(|n| n.min(D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION));
    let [x, y, z] = dims.map(u64::from);
    let total = x * y * z;
    (total <= D3D12_MS_DISPATCH_MAX_THREAD_GROUPS_PER_GRID).then_some((dims, total as u32))
}

/// Per-frame texture staging byte budget scaled from the adapter's local VRAM
/// budget (`None` keeps the 192 MiB 12 GiB baseline).
fn staging_budget_per_frame(vram_budget: Option<u64>) -> u64 {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    match vram_budget {
        Some(budget) if budget <= 6 * GIB => 96 * MIB,
        Some(budget) if budget >= 20 * GIB => 384 * MIB,
        Some(budget) if budget > 12 * GIB => 256 * MIB,
        _ => 192 * MIB,
    }
}

#[cfg(test)]
mod tests {
    use super::staging_budget_per_frame;

    #[test]
    fn direct_mesh_grid_limits() {
        use super::direct_mesh_grid;
        assert_eq!(direct_mesh_grid([2047, 2049, 1]), Some(([2047, 2049, 1], 4_194_303)));
        assert_eq!(direct_mesh_grid([2048, 2048, 1]), None);
        assert_eq!(direct_mesh_grid([u32::MAX; 3]), None);
        assert_eq!(direct_mesh_grid([65_536, 1, 1]), Some(([65_535, 1, 1], 65_535)));
        assert_eq!(direct_mesh_grid([4, 0, 2]), Some(([4, 0, 2], 0)));
        assert_eq!(direct_mesh_grid([4, 3, 0]), Some(([4, 3, 0], 0)));
    }

    #[test]
    fn a_frames_pass_runs_share_the_texspk_cap() {
        use super::pass_span_left;
        use std::time::Duration;
        let ms = Duration::from_millis;
        // The first run of a frame: the run's own time, or the cap if less.
        assert_eq!(pass_span_left(ms(16), 8, 0), ms(8));
        assert_eq!(pass_span_left(ms(4), 8, 0), ms(4));
        // Later runs: what the frame has left.
        assert_eq!(pass_span_left(ms(16), 8, 5_000_000), ms(3));
        // Spent: nothing (the run stops at its first slot).
        assert_eq!(pass_span_left(ms(16), 8, 9_000_000), Duration::ZERO);
    }

    #[test]
    fn texspk_cap_scales_with_vram_and_catchup() {
        use super::texspk_cap_ms;
        const GIB: u64 = 1 << 30;
        // 12 GiB baseline keeps 8 ms when calm and scales to 24 ms on catchup.
        assert_eq!(texspk_cap_ms(8, Some(12 * GIB), true, false, false), 8);
        assert_eq!(texspk_cap_ms(8, Some(12 * GIB), true, false, true), 24);
        // >12 GiB (e.g. 16 GiB RTX 5080 / 24 GiB RTX 4090) with room doubles calm cap to 16 ms, 96 ms on catchup.
        assert_eq!(texspk_cap_ms(8, Some(16 * GIB), true, false, false), 16);
        assert_eq!(texspk_cap_ms(8, Some(16 * GIB), true, false, true), 96);
        // Full card or host-RAM pressure never expands the cap.
        assert_eq!(texspk_cap_ms(8, Some(16 * GIB), false, false, true), 8);
        assert_eq!(texspk_cap_ms(8, Some(16 * GIB), true, true, true), 8);
        // Clamped at 1000 ms.
        assert_eq!(texspk_cap_ms(600, Some(16 * GIB), true, false, true), 1000);
    }

    #[test]
    fn staging_budget_scales_with_vram_budget() {
        const GIB: u64 = 1 << 30;
        const MIB: u64 = 1 << 20;
        assert_eq!(staging_budget_per_frame(None), 192 * MIB);
        assert_eq!(staging_budget_per_frame(Some(4 * GIB)), 96 * MIB);
        assert_eq!(staging_budget_per_frame(Some(6 * GIB)), 96 * MIB);
        assert_eq!(staging_budget_per_frame(Some(8 * GIB)), 192 * MIB);
        assert_eq!(staging_budget_per_frame(Some(12 * GIB)), 192 * MIB);
        assert_eq!(staging_budget_per_frame(Some(13 * GIB)), 256 * MIB);
        assert_eq!(staging_budget_per_frame(Some(14 * GIB)), 256 * MIB);
        assert_eq!(staging_budget_per_frame(Some(16 * GIB)), 256 * MIB);
        assert_eq!(staging_budget_per_frame(Some(20 * GIB)), 384 * MIB);
        assert_eq!(staging_budget_per_frame(Some(24 * GIB)), 384 * MIB);
        assert_eq!(staging_budget_per_frame(Some(32 * GIB)), 384 * MIB);
    }

    /// The bake's decoration records: the range at byte 0x78 of its
    /// constants, only a plausible one.
    #[test]
    fn a_bakes_record_range_is_read_at_0x78() {
        use super::bake_record_range;
        let mut constants = vec![0u32; 0x80 / 4];
        assert_eq!(bake_record_range(&constants), None);
        constants[0x78 / 4] = 3;
        constants[0x7c / 4] = 7;
        assert_eq!(bake_record_range(&constants), Some((3, 7)));
        // Empty, reversed, implausibly long, or not there.
        constants[0x7c / 4] = 3;
        assert_eq!(bake_record_range(&constants), None);
        constants[0x7c / 4] = 2;
        assert_eq!(bake_record_range(&constants), None);
        constants[0x7c / 4] = 3 + 257;
        assert_eq!(bake_record_range(&constants), None);
        constants[0x7c / 4] = 3 + 256;
        assert_eq!(bake_record_range(&constants), Some((3, 259)));
        assert_eq!(bake_record_range(&constants[..0x78 / 4 + 1]), None);
    }

    /// Slot numbers among a bake's words: each once in the order they come,
    /// not 0, only those that hold a texture view, at most 1,024.
    #[test]
    fn bake_candidates_are_texture_slots_once() {
        use super::bake_candidates;
        let words = vec![12, 0, 9, 12, 0x3f80_0000, 5, 9, 7];
        assert_eq!(bake_candidates(words, |w| w < 1000 && w != 7), vec![12, 9, 5]);
        let many: Vec<u32> = (1..3000).rev().collect();
        let got = bake_candidates(many, |_| true);
        assert_eq!(got.len(), 1024);
        assert_eq!(got.first(), Some(&2999));
        assert!(bake_candidates(vec![0, 0], |_| true).is_empty());
    }
}

#[cfg(test)]
mod scissor_clamp_tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_12_0, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
    use windows::core::s;

    #[test]
    fn scissors_clamp_to_smallest_target_and_preserve_unbounded_draws() {
        let full_1440p = RECT { left: 0, top: 0, right: 2560, bottom: 1440 };
        assert_eq!(clamp_scissor(full_1440p, None), full_1440p);
        assert_eq!(
            clamp_scissor(full_1440p, Some((1706, 960))),
            RECT { left: 0, top: 0, right: 1706, bottom: 960 }
        );
        let inside = RECT { left: 531, top: 0, right: 1200, bottom: 800 };
        assert_eq!(clamp_scissor(inside, Some((1706, 960))), inside);
        let straddling = RECT { left: 531, top: 0, right: 1789, bottom: 1337 };
        assert_eq!(
            clamp_scissor(straddling, Some((1706, 960))),
            RECT { left: 531, top: 0, right: 1706, bottom: 960 }
        );
        let negative = RECT { left: -16, top: -8, right: 2560, bottom: 1440 };
        assert_eq!(
            clamp_scissor(negative, Some((1706, 960))),
            RECT { left: 0, top: 0, right: 1706, bottom: 960 }
        );
        let outside = RECT { left: 1800, top: 1000, right: 2560, bottom: 1440 };
        assert_eq!(
            clamp_scissor(outside, Some((1706, 960))),
            RECT { left: 1706, top: 960, right: 1706, bottom: 960 }
        );
    }

    /// Reproduces the `#726` DLSS Quality scenario (`2560x1440` viewport and
    /// scissor over a `1706x960` render target, switching targets in both
    /// orders, mip-sliced RTVs, and `State::replay`) on the hardware GPU with
    /// the D3D12 debug layer enabled when installed, asserting zero `id=1378`
    /// (`DRAW_POTENTIALLY_OUTSIDE_OF_VALID_RENDER_AREA`) warnings or errors.
    #[test]
    fn oversized_2560x1440_viewport_and_scissor_on_1706x960_target_runs_cleanly() {
        // SAFETY: optional debug-layer enablement before creating devices.
        unsafe {
            let mut dbg: Option<ID3D12Debug> = None;
            // Only when asked: the layer turned on after the host device was made (an
            // earlier test in this process) removes that device, and every later GPU
            // test fails (VICTORY_TEST_DEBUG_LAYER=1, the test alone).
            if std::env::var_os("VICTORY_TEST_DEBUG_LAYER").is_some_and(|v| v == "1")
                && D3D12GetDebugInterface(&mut dbg).is_ok()
                && let Some(d) = &dbg
            {
                d.EnableDebugLayer();
            }
        }
        let Some(host) = crate::host::host() else {
            return;
        };

        // 1. Verify `State` target/scissor tracking across all bind orders, mip slices, and `replay`.
        let make_title_rt = |width: u64, height: u32, mips: u16| -> This {
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                CreationNodeMask: 1,
                VisibleNodeMask: 1,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Alignment: 0,
                Width: width,
                Height: height,
                DepthOrArraySize: 1,
                MipLevels: mips,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            };
            let mut out: This = std::ptr::null();
            let hr = crate::resource::create_committed(
                std::ptr::null(),
                (&raw const heap).cast(),
                0,
                (&raw const desc).cast(),
                0x4,
                std::ptr::null(),
                &crate::resource::PAGEABLE_IIDS[0],
                &mut out,
            );
            assert_eq!(hr, crate::object::S_OK);
            out
        };
        let rt_960 = make_title_rt(1706, 960, 1);
        let rt_1440 = make_title_rt(2560, 1440, 1);
        let rt_mipped = make_title_rt(2048, 2048, 4);
        let mut rtv_slots = vec![[0u64; 16]; 3];
        let h_960 = rtv_slots[0].as_mut_ptr() as u64;
        let h_1440 = rtv_slots[1].as_mut_ptr() as u64;
        let h_mip2 = rtv_slots[2].as_mut_ptr() as u64;
        crate::descriptor::create_rtv(std::ptr::null(), rt_960, std::ptr::null(), h_960);
        crate::descriptor::create_rtv(std::ptr::null(), rt_1440, std::ptr::null(), h_1440);
        // R8G8B8A8_UNORM (28), TEXTURE2D (4), MipSlice = 2 (512x512), PlaneSlice = 0
        let mip2_desc = [28u32, 4, 2, 0, 0, 0];
        crate::descriptor::create_rtv(std::ptr::null(), rt_mipped, &mip2_desc, h_mip2);

        let vp_1440 = D3D12_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: 2560.0,
            Height: 1440.0,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let sc_1440 = RECT { left: 0, top: 0, right: 2560, bottom: 1440 };
        let sc_960 = RECT { left: 0, top: 0, right: 1706, bottom: 960 };

        let list1 = host.new_list().expect("host list");
        let mut state = State::default();
        // Order A: viewport & scissor set BEFORE binding the 1706x960 target.
        state.set_viewports(&list1, &[vp_1440]);
        state.set_scissors(&list1, &[sc_1440]);
        assert_eq!(state.host_scissors, vec![sc_1440]);
        state.set_targets(&list1, &[h_960], 0);
        assert_eq!(state.scissors, vec![sc_1440], "title scissor must remain untouched");
        assert_eq!(state.target_bounds, Some((1706, 960)));
        assert_eq!(state.host_scissors, vec![sc_960], "host scissor must clamp to 1706x960 target");

        // Switching to a 2560x1440 target without re-setting scissors widens back to 2560x1440.
        state.set_targets(&list1, &[h_1440], 0);
        assert_eq!(state.target_bounds, Some((2560, 1440)));
        assert_eq!(state.host_scissors, vec![sc_1440]);

        // Multiple targets (2560x1440 + 1706x960): clamps to the smallest (1706x960).
        state.set_targets(&list1, &[h_1440, h_960], 0);
        assert_eq!(state.target_bounds, Some((1706, 960)));
        assert_eq!(state.host_scissors, vec![sc_960]);

        // Mip-sliced RTV (MipSlice = 2 of 2048x2048 => 512x512).
        state.set_targets(&list1, &[h_mip2], 0);
        assert_eq!(state.target_bounds, Some((512, 512)));
        assert_eq!(state.host_scissors, vec![RECT { left: 0, top: 0, right: 512, bottom: 512 }]);

        // Order B + replay onto a second host list: 1706x960 target bound first, then 2560x1440 scissor.
        state.set_targets(&list1, &[h_960], 0);
        state.set_scissors(&list1, &[sc_1440]);
        assert_eq!(state.host_scissors, vec![sc_960]);
        list1.close();

        let list2 = host.new_list().expect("second host list");
        state.replay(&list2);
        assert_eq!(state.target_bounds, Some((1706, 960)));
        assert_eq!(state.host_scissors, vec![sc_960]);
        list2.close();

        // Command-list reuse via `State::reset` must clear `target_bounds` and `host_scissors`.
        state.reset(std::ptr::null());
        assert_eq!(state.target_bounds, None);
        assert!(state.host_scissors.is_empty());
        let list3 = host.new_list().expect("third host list");
        state.set_scissors(&list3, &[sc_1440]);
        assert_eq!(state.host_scissors, vec![sc_1440], "after reset, unbounded scissors must not stay clamped");
        list3.close();

        // 2. Execute the actual draw on a standalone hardware device + InfoQueue and read back corner texels.
        let Some((adapter, _, _)) = victory_shader::emit::host::hardware_adapter() else {
            return;
        };
        let mut device: Option<ID3D12Device> = None;
        // SAFETY: plain hardware device creation.
        if unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device) }.is_err() {
            return;
        }
        let Some(device) = device else { return };
        let info = device.cast::<ID3D12InfoQueue>().ok();
        if let Some(q) = &info {
            // SAFETY: clears startup messages before recording.
            unsafe { q.ClearStoredMessages() };
        }

        const SHADER: &[u8] = br#"
#define RS "RootFlags(0)"
[RootSignature(RS)]
float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}
[RootSignature(RS)]
float4 ps() : SV_Target { return float4(0, 1, 0, 1); }
"#;
        // SAFETY: compiles a minimal fullscreen triangle PSO, draws with a 2560x1440 viewport
        // and clamped scissor onto 1706x960, and verifies InfoQueue + pixel readback.
        unsafe {
            let compile = |entry, target| -> ID3DBlob {
                let mut blob = None;
                D3DCompile(SHADER.as_ptr().cast(), SHADER.len(), s!("sc"), None, None, entry, target, 0, 0, &mut blob, None).unwrap();
                blob.unwrap()
            };
            let (vs, ps) = (compile(s!("vs"), s!("vs_5_1")), compile(s!("ps"), s!("ps_5_1")));
            let vs_bytes = std::slice::from_raw_parts(vs.GetBufferPointer().cast::<u8>(), vs.GetBufferSize());
            let root: ID3D12RootSignature = device.CreateRootSignature(0, vs_bytes).unwrap();
            let mut pso_desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                VS: D3D12_SHADER_BYTECODE { pShaderBytecode: vs.GetBufferPointer(), BytecodeLength: vs.GetBufferSize() },
                PS: D3D12_SHADER_BYTECODE { pShaderBytecode: ps.GetBufferPointer(), BytecodeLength: ps.GetBufferSize() },
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            pso_desc.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
            pso_desc.BlendState.RenderTarget[0].RenderTargetWriteMask = 0xf;
            let pso: ID3D12PipelineState = device.CreateGraphicsPipelineState(&pso_desc).unwrap();

            let clear = D3D12_CLEAR_VALUE {
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                Anonymous: D3D12_CLEAR_VALUE_0 { Color: [0.0; 4] },
            };
            let mut target: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                        Width: 1706,
                        Height: 960,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    Some(&clear),
                    &mut target,
                )
                .unwrap();
            let target = target.unwrap();
            let rtv_heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                    NumDescriptors: 1,
                    ..Default::default()
                })
                .unwrap();
            let rtv = rtv_heap.GetCPUDescriptorHandleForHeapStart();
            device.CreateRenderTargetView(&target, None, rtv);

            let mut readback: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: 256,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut readback,
                )
                .unwrap();
            let readback = readback.unwrap();

            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .unwrap();
            let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &pso).unwrap();

            let bounds = rtv_bounds(&target, None);
            assert_eq!(bounds, Some((1706, 960)));
            let clamped = clamp_scissor(sc_1440, bounds);
            assert_eq!(clamped, sc_960);

            list.ClearRenderTargetView(rtv, &[0.0; 4], None);
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            list.SetGraphicsRootSignature(&root);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.RSSetViewports(&[vp_1440]);
            list.RSSetScissorRects(&[clamped]);
            list.DrawInstanced(3, 1, 0, 0);

            if let Some(q) = &info {
                let mut bad = Vec::new();
                for i in 0..q.GetNumStoredMessages() {
                    let mut size = 0;
                    if q.GetMessage(i, None, &mut size).is_err() || size == 0 {
                        continue;
                    }
                    let mut buf = vec![0u64; size.div_ceil(8)];
                    let m = buf.as_mut_ptr().cast::<D3D12_MESSAGE>();
                    if q.GetMessage(i, Some(m), &mut size).is_ok()
                        && ((*m).Severity.0 <= D3D12_MESSAGE_SEVERITY_ERROR.0
                            || (*m).ID == D3D12_MESSAGE_ID_DRAW_POTENTIALLY_OUTSIDE_OF_VALID_RENDER_AREA)
                    {
                        let text = std::slice::from_raw_parts((*m).pDescription, (*m).DescriptionByteLength);
                        bad.push(format!("id={} sev={}: {}", (*m).ID.0, (*m).Severity.0, String::from_utf8_lossy(text).trim_end_matches('\0')));
                    }
                }
                q.ClearStoredMessages();
                assert!(bad.is_empty(), "unexpected D3D12 draw validation messages: {bad:?}");
            }

            // Copy bottom-right pixel (1705, 959) to verify rasterization reached the target edge.
            list.ResourceBarrier(&[crate::host::transition(
                &target,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            let src = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&target),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let dst = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&readback),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                            Width: 1,
                            Height: 1,
                            Depth: 1,
                            RowPitch: 256,
                        },
                    },
                },
            };
            let box_ = D3D12_BOX { left: 1705, top: 959, front: 0, right: 1706, bottom: 960, back: 1 };
            list.CopyTextureRegion(&dst, 0, 0, 0, &src, Some(&box_));
            list.Close().unwrap();

            let cmd: ID3D12CommandList = list.cast().unwrap();
            queue.ExecuteCommandLists(&[Some(cmd)]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let event = CreateEventW(None, false, false, None).unwrap();
            queue.Signal(&fence, 1).unwrap();
            fence.SetEventOnCompletion(1, event).unwrap();
            WaitForSingleObject(event, INFINITE);

            assert!(device.GetDeviceRemovedReason().is_ok());
            let mut ptr = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut ptr)).unwrap();
            let pixel = ptr.cast::<[u8; 4]>().read();
            readback.Unmap(0, None);
            assert_eq!(pixel, [0, 255, 0, 255]);

            for r in [rt_960, rt_1440, rt_mipped] {
                crate::object::slot::<extern "system" fn(This) -> u32>(r, 0x10)(r);
            }
        }
    }
}

#[cfg(test)]
mod record_hash_tests {
    use super::{Few, RecordHash};

    #[test]
    fn a_few_things_are_kept_in_order_however_many() {
        for n in 0..10u32 {
            let mut few: Few<u32, 4> = Few::default();
            (0..n).for_each(|i| few.push(n - i));
            assert_eq!(few.to_vec(), (0..n).map(|i| n - i).collect::<Vec<_>>());
            few.sort_unstable();
            assert_eq!(few.to_vec(), (1..=n).collect::<Vec<_>>());
        }
    }

    #[test]
    fn records_that_differ_hash_apart() {
        let of = |records: &[[u32; 3]]| {
            let mut h = RecordHash::default();
            records.iter().for_each(|r| h.add(*r));
            h.0
        };
        let mut seen = std::collections::HashSet::new();
        // One record, one word or two of it different; runs of zeros; order.
        for a in 0..64u32 {
            for b in 0..64u32 {
                for c in [0, 1, 0x8000_0000, u32::MAX] {
                    assert!(seen.insert(of(&[[a, b, c]])));
                    assert!(seen.insert(of(&[[1, 2, 3], [a, b, c]])));
                    assert!(seen.insert(of(&[[a, b, c], [1, 2, 3], [0, 0, 0]])));
                }
            }
        }
        assert!(seen.insert(of(&[])));
        // (One record of zeros is among the above.)
        let zeros: Vec<u64> = (2..100).map(|n| of(&vec![[0; 3]; n])).collect();
        assert!(zeros.iter().all(|h| seen.insert(*h)));
    }

    #[test]
    fn bake_pass_budget_skips_full_heap_when_sources_on() {
        assert_eq!(super::resolve_bake_ms(None, true), 0);
        assert_eq!(super::resolve_bake_ms(None, false), 1500);
        assert_eq!(super::resolve_bake_ms(Some(250), true), 250);
        assert_eq!(super::resolve_bake_ms(Some(0), false), 0);
    }
}

#[cfg(test)]
mod zero_alloc_tests {
    use super::{Few, FreshTable, ReadyReader, host_signature};

    #[test]
    fn fresh_table_fits_single_cache_line_bucket() {
        const { assert!(std::mem::size_of::<ReadyReader>() <= 24); }
        const { assert!(std::mem::size_of::<FreshTable>() <= 48); }
        const { assert!(std::mem::size_of::<((u64, u32, u64), FreshTable)>() <= 64); }
    }

    #[test]
    fn ready_reader_layout_and_fresh_table_matching_and_clearing() {
        const { assert!(std::mem::size_of::<ReadyReader>() <= 24); }

        let mut table = FreshTable::new(10, false, true);
        assert_eq!(table.ready_capacity(), 0);
        let r = |plan: usize, direct_len: u32, stores: bool, tested_depth: usize| ReadyReader {
            plan,
            tested_depth,
            direct_len,
            stores,
            image_stores: false,
            depth: false,
        };

        let r0 = r(0x1000, 4, false, 0);
        let r1 = r(0x1000, 4, true, 0);
        let r2 = r(0x1000, 5, false, 0);
        let r3 = r(0x1000, 4, false, 0xdead);

        assert_eq!(table.find_ready(1, &r0), None);
        table.note_ready(1, r0, false);
        assert_eq!(table.ready_capacity(), 0);
        assert_eq!(table.find_ready(1, &r0), Some(false));
        assert_eq!(table.find_ready(1, &ReadyReader { depth: true, ..r0 }), Some(false));
        assert_eq!(table.find_ready(1, &r1), None);
        assert_eq!(table.find_ready(1, &r2), None);
        assert_eq!(table.find_ready(1, &r3), None);

        table.note_ready(1, r1, false);
        table.note_ready(1, r2, true);
        table.note_ready(1, r3, true);
        assert_eq!(table.ready_slice().len(), 4);
        assert_eq!(table.find_ready(1, &r2), Some(true));
        assert_eq!(table.find_ready(1, &r3), Some(true));

        // 5th through 16th are retained; 17th+ are capped at 16.
        for i in 4..20usize {
            table.note_ready(1, r(0x2000 + i, 1, false, 0), i % 2 == 0);
        }
        assert_eq!(table.ready_slice().len(), 16);
        assert_eq!(table.find_ready(1, &r(0x2000 + 15, 1, false, 0)), Some(false));
        assert_eq!(table.find_ready(1, &r(0x2000 + 16, 1, false, 0)), None);

        // Advancing epoch clears previous readers while preserving Vec capacity.
        let cap = table.ready_capacity();
        assert_eq!(table.find_ready(2, &r0), None);
        table.note_ready(2, r3, true);
        assert_eq!(table.epoch, 2);
        assert_eq!(table.ready_slice().len(), 1);
        assert_eq!(table.ready_capacity(), cap);
        assert_eq!(table.find_ready(2, &r3), Some(true));
        assert_eq!(table.find_ready(2, &r0), None);
        assert_eq!(table.find_ready(1, &r3), None);
    }

    #[test]
    fn few_dedup_and_eq_preserve_inline_invariant() {
        // Empty and single-element inline dedup.
        let mut a: Few<u32, 4> = Few::default();
        a.dedup();
        assert!(a.is_empty() && a.many.is_empty());
        a.push(9);
        a.dedup();
        assert_eq!(&*a, &[9]);
        assert!(a.many.is_empty());

        // Inline duplicates and exact-boundary inline dedup.
        let mut b: Few<u32, 4> = Few::default();
        for x in [1, 1, 2, 2] {
            b.push(x);
        }
        assert!(b.many.is_empty());
        b.dedup();
        assert_eq!(&*b, &[1, 2]);
        assert!(b.many.is_empty());
        assert_eq!(format!("{b:?}"), "[1, 2]");

        let mut exact: Few<u32, 4> = Few::default();
        for x in [1, 2, 3, 4] {
            exact.push(x);
        }
        assert!(exact.many.is_empty());
        exact.dedup();
        assert_eq!(&*exact, &[1, 2, 3, 4]);
        assert!(exact.many.is_empty());

        // Spilled staying spilled.
        let mut spilled: Few<u32, 4> = Few::default();
        for x in [1, 1, 2, 3, 4, 4, 5] {
            spilled.push(x);
        }
        assert!(!spilled.many.is_empty());
        spilled.dedup();
        assert_eq!(&*spilled, &[1, 2, 3, 4, 5]);
        assert!(!spilled.many.is_empty());

        // Spilled shrinking to exact inline boundary (`len == N`) moves back inline.
        let mut shrink_exact: Few<u32, 4> = Few::default();
        for x in [1, 1, 2, 3, 4] {
            shrink_exact.push(x);
        }
        assert!(!shrink_exact.many.is_empty());
        shrink_exact.dedup();
        assert_eq!(&*shrink_exact, &[1, 2, 3, 4]);
        assert!(shrink_exact.many.is_empty());
        assert_eq!(shrink_exact, exact);
        assert_ne!(shrink_exact, b);
        shrink_exact.push(5);
        assert_eq!(&*shrink_exact, &[1, 2, 3, 4, 5]);
        assert!(!shrink_exact.many.is_empty());
        assert_eq!(shrink_exact, spilled);

        // Spilled all-equal shrinks back inline and stays inline on next push.
        let mut all_eq: Few<u32, 4> = Few::default();
        for _ in 0..7 {
            all_eq.push(7);
        }
        assert!(!all_eq.many.is_empty());
        all_eq.dedup();
        assert_eq!(&*all_eq, &[7]);
        assert!(all_eq.many.is_empty());
        all_eq.push(8);
        assert_eq!(&*all_eq, &[7, 8]);
        assert!(all_eq.many.is_empty());
        assert_ne!(all_eq, b);
    }

    #[test]
    fn host_signature_shares_static_com_pointer_across_threads() {
        use windows::core::Interface;

        if crate::host::host().is_none() {
            return; // no host GPU
        }
        const THREADS: usize = 4;
        const DRAW: u32 = 0;
        const DISPATCH: u32 = 2;

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(THREADS));
        let handles: Vec<_> = (0..THREADS)
            .map(|_| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    let draw_first = host_signature(DRAW, 16).expect("draw signature");
                    let disp_first = host_signature(DISPATCH, 12).expect("dispatch signature");
                    let draw_raw = draw_first.as_raw() as usize;
                    let disp_raw = disp_first.as_raw() as usize;
                    for _ in 0..32 {
                        let d = host_signature(DRAW, 16).expect("cached draw signature");
                        let c = host_signature(DISPATCH, 12).expect("cached dispatch signature");
                        assert_eq!(d.as_raw() as usize, draw_raw);
                        assert_eq!(c.as_raw() as usize, disp_raw);
                    }
                    (draw_raw, disp_raw)
                })
            })
            .collect();

        let results: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().expect("worker thread should exit cleanly"))
            .collect();
        let expected = results[0];
        assert_ne!(expected.0, 0);
        assert_ne!(expected.1, 0);
        assert_ne!(expected.0, expected.1);
        for &r in &results[1..] {
            assert_eq!(r, expected);
        }

        // Verify zero COM refcount churn on repeated TLS cache hits.
        let sig = host_signature(DRAW, 16).expect("main thread draw signature");
        assert_eq!(sig.as_raw() as usize, expected.0);
        let refs_before = crate::host::references(sig);
        for _ in 0..64 {
            let hit = host_signature(DRAW, 16).expect("hot draw signature");
            assert_eq!(hit.as_raw() as usize, expected.0);
        }
        assert_eq!(crate::host::references(sig), refs_before);
    }

    /// Opt-in release microbenchmark comparing per-draw state paths:
    /// baseline (`Vec<u32>` + SipHash + `Arc::clone` + 40-byte tuple) vs
    /// optimized (`Few<u32, 16>` + `AddressHash` + borrowed `&Arc` + 24-byte `ReadyReader`).
    #[test]
    #[ignore]
    fn draw_zero_alloc_bench() {
        use std::collections::HashMap;
        use std::hash::BuildHasherDefault;
        use std::hint::black_box;
        use std::sync::Arc;
        use std::time::Instant;

        const DRAWS: usize = 250_000;
        let keys: [(usize, u64); 16] =
            std::array::from_fn(|i| (0x7fff_0000usize, 0x1_0000_0000u64 + (i as u64) * 0x1000));
        let shadows: [Arc<u64>; 16] = std::array::from_fn(|i| Arc::new(i as u64 + 1));

        let mut base_map: HashMap<(usize, u64), (u32, Option<Arc<u64>>)> = HashMap::new();
        let mut fast_map: HashMap<
            (usize, u64),
            (u32, Option<Arc<u64>>),
            BuildHasherDefault<crate::host::AddressHash>,
        > = HashMap::default();
        for (i, (&key, shadow)) in keys.iter().zip(&shadows).enumerate() {
            base_map.insert(key, (i as u32, Some(shadow.clone())));
            fast_map.insert(key, (i as u32, Some(shadow.clone())));
        }

        // Baseline loop
        let mut base_ready: Vec<((usize, usize, bool, usize), bool)> = Vec::new();
        let mut base_acc = 0u64;
        let t_base = Instant::now();
        for i in 0..DRAWS {
            // selected indices in tables
            let mut sel: Vec<u32> = vec![3, 1, 3];
            sel.sort_unstable();
            sel.dedup();
            base_acc = base_acc.wrapping_add(u64::from(*sel.last().unwrap_or(&0)));
            // FreshTable::ready epoch refresh (40-byte tuple)
            let reader = (0x8000usize + (i & 3), 6usize, false, 0x5000usize);
            if i & 7 == 0 {
                base_ready.clear();
            }
            if let Some((_, depth)) = base_ready.iter().find(|(r, _)| *r == reader) {
                base_acc = base_acc.wrapping_add(u64::from(*depth));
            } else if base_ready.len() < 16 {
                base_ready.push((reader, false));
            }
            // root_srv_slots SipHash + Arc::clone hit
            let lookup = black_box(keys[i & 15]);
            if let Some((slot, shadow)) = base_map.get(&lookup) {
                let cloned = shadow.clone();
                base_acc = base_acc
                    .wrapping_add(u64::from(*slot))
                    .wrapping_add(cloned.as_deref().copied().unwrap_or(0));
            }
        }
        black_box(base_acc);
        let base_ns = t_base.elapsed().as_nanos() as f64;

        // Optimized loop
        let mut fast_table = FreshTable::new(0, false, true);
        let mut fast_acc = 0u64;
        let t_fast = Instant::now();
        for i in 0..DRAWS {
            // selected indices in tables (zero heap alloc)
            let mut sel: Few<u32, 16> = Few::default();
            sel.push(3);
            sel.push(1);
            sel.push(3);
            if sel.len() > 1 {
                sel.sort_unstable();
                sel.dedup();
            }
            fast_acc = fast_acc.wrapping_add(u64::from(*sel.last().unwrap_or(&0)));
            // FreshTable::ready packed 24-byte ReadyReader in Vec<ReadyReader>
            let epoch = (i >> 3) as u64 + 1;
            let reader = ReadyReader {
                plan: 0x8000usize + (i & 3),
                tested_depth: 0x5000usize,
                direct_len: 6,
                stores: false,
                image_stores: false,
                depth: false,
            };
            if let Some(depth) = fast_table.find_ready(epoch, &reader) {
                fast_acc = fast_acc.wrapping_add(u64::from(depth));
            } else {
                fast_table.note_ready(epoch, reader, false);
            }
            // root_srv_slots AddressHash + borrowed Arc hit (zero atomic)
            let lookup = black_box(keys[i & 15]);
            if let Some(&(slot, ref shadow)) = fast_map.get(&lookup) {
                fast_acc = fast_acc
                    .wrapping_add(u64::from(slot))
                    .wrapping_add(shadow.as_deref().copied().unwrap_or(0));
            }
        }
        black_box(fast_acc);
        assert_eq!(base_acc, fast_acc);
        let fast_ns = t_fast.elapsed().as_nanos() as f64;

        println!(
            "Per-draw state ({DRAWS} draws): baseline(Vec+SipHash+Arc::clone+40B)={:.1} ns/draw | zero_alloc(Few+AddressHash+borrow+24B)={:.1} ns/draw | speedup={:.2}x",
            base_ns / DRAWS as f64,
            fast_ns / DRAWS as f64,
            base_ns / fast_ns
        );
    }
}
