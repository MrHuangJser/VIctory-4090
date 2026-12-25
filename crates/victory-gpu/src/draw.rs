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


/// Small stack-backed sequence (inline up to `N` items, spilling to `Vec` only
/// when `> N`), eliminating heap allocations on `State::set_targets` cache hits
/// (D3D12 allows at most 8 simultaneous render targets).
enum StackFew<T, const N: usize> {
    Inline { buf: [Option<T>; N], len: usize },
    Heap(Vec<T>),
}

impl<T, const N: usize> StackFew<T, N> {
    fn new() -> Self {
        Self::Inline { buf: [const { None }; N], len: 0 }
    }

    fn push(&mut self, value: T) {
        match self {
            Self::Inline { buf, len } if *len < N => {
                buf[*len] = Some(value);
                *len += 1;
            }
            Self::Inline { buf, len } => {
                let mut v = Vec::with_capacity(*len + 1);
                for slot in &mut buf[..*len] {
                    if let Some(item) = slot.take() {
                        v.push(item);
                    }
                }
                v.push(value);
                *self = Self::Heap(v);
            }
            Self::Heap(v) => v.push(value),
        }
    }

    fn for_each_ref(&self, mut f: impl FnMut(&T)) {
        match self {
            Self::Inline { buf, len } => {
                for slot in &buf[..*len] {
                    if let Some(item) = slot.as_ref() {
                        f(item);
                    }
                }
            }
            Self::Heap(v) => {
                for item in v {
                    f(item);
                }
            }
        }
    }

    fn into_vec(self) -> Vec<T> {
        match self {
            Self::Inline { mut buf, len } => {
                let mut v = Vec::with_capacity(len);
                for slot in &mut buf[..len] {
                    if let Some(item) = slot.take() {
                        v.push(item);
                    }
                }
                v
            }
            Self::Heap(v) => v,
        }
    }
}

impl<T: PartialEq, const N: usize> StackFew<T, N> {
    fn eq_slice(&self, other: &[T]) -> bool {
        match self {
            Self::Inline { buf, len } => {
                *len == other.len()
                    && buf[..*len]
                        .iter()
                        .zip(other.iter())
                        .all(|(a, b)| a.as_ref() == Some(b))
            }
            Self::Heap(v) => v.as_slice() == other,
        }
    }
}

/// Whether multi-stage graphics pipelines run one pipeline-level unified
/// descriptor-table collection pass (`HostPipeline::unified_tables`) instead
/// of repeating `tables_with_written` per stage (`VICTORY_BIND_UNIFIED`, on
/// by default; `=0` reverts to per-stage table collection).
#[inline]
pub(crate) fn bind_unified() -> bool {
    crate::toggled!("VICTORY_BIND_UNIFIED")
}

/// Per-stage inputs for [`UnifiedTables::from_stages`].
pub(crate) struct StageTableInput<'a> {
    pub(crate) used: &'a [UsedResource],
    pub(crate) indexed: &'a [RootIndexedView],
    pub(crate) written_uavs: &'a victory_shader::WrittenUavs,
    pub(crate) stores: bool,
    pub(crate) image_stores: bool,
    pub(crate) needs_table_strides: bool,
}

/// Pipeline-level descriptor-table plan merging all stages of a multi-stage
/// graphics pipeline (`VICTORY_BIND_UNIFIED`) so shared descriptor tables are
/// resolved, hashed, and mirrored once per draw instead of once per stage.
pub(crate) struct UnifiedTables {
    pub(crate) plan: TablePlan,
    pub(crate) written_uavs: victory_shader::WrittenUavs,
    pub(crate) stores: bool,
    pub(crate) image_stores: bool,
    pub(crate) needs_table_strides: bool,
}

impl UnifiedTables {
    /// Merges table declarations, indexed views, and per-stage UAV write masks
    /// across `stages` (`None` for single-stage pipelines).
    pub(crate) fn from_stages(stages: &[StageTableInput<'_>]) -> Option<Self> {
        if stages.len() <= 1 {
            return None;
        }
        let mut merged_used: Vec<UsedResource> = Vec::new();
        let mut merged_indexed: Vec<RootIndexedView> = Vec::new();
        let mut seen_table: std::collections::HashMap<
            (u8, u32, ResourceType, u32, u32, u8),
            usize,
        > = Default::default();
        let mut written = victory_shader::WrittenUavs::none();
        let mut stores = false;
        let mut image_stores = false;
        let mut needs_table_strides = false;

        for stage in stages {
            stores |= stage.stores;
            image_stores |= stage.image_stores;
            needs_table_strides |= stage.needs_table_strides;
            if stage.stores && stage.written_uavs.all_buffer_uavs {
                written.all_buffer_uavs = true;
            }
            if stage.image_stores && stage.written_uavs.all_image_uavs {
                written.all_image_uavs = true;
            }
            if stage.stores {
                written
                    .root_buffer_uav_slots
                    .extend_from_slice(&stage.written_uavs.root_buffer_uav_slots);
            }
            for (orig_idx, &u) in stage.used.iter().enumerate() {
                if u.root != RootType::Table {
                    continue;
                }
                let key = (
                    u.slot,
                    u.table_offset_dwords,
                    u.kind,
                    u.lower_bound,
                    u.stride,
                    u.dwords,
                );
                let merged_idx = *seen_table.entry(key).or_insert_with(|| {
                    let idx = merged_used.len();
                    merged_used.push(u);
                    idx
                });
                if stage.stores
                    && !written.all_buffer_uavs
                    && stage.written_uavs.writes_used_buffer(orig_idx)
                {
                    written.buffer_uavs.push(merged_idx);
                }
                if stage.image_stores
                    && !written.all_image_uavs
                    && stage.written_uavs.writes_used_image(orig_idx)
                {
                    written.image_uavs.push(merged_idx);
                }
            }
            for &iv in stage.indexed {
                if !merged_indexed.contains(&iv) {
                    merged_indexed.push(iv);
                }
            }
        }
        written.buffer_uavs.sort_unstable();
        written.buffer_uavs.dedup();
        written.image_uavs.sort_unstable();
        written.image_uavs.dedup();
        written.root_buffer_uav_slots.sort_unstable();
        written.root_buffer_uav_slots.dedup();

        Some(Self {
            plan: TablePlan::new(&merged_used, &merged_indexed),
            written_uavs: written,
            stores,
            image_stores,
            needs_table_strides,
        })
    }
}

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
    /// Direct-mapped 512-entry L1d-resident front cache in front of
    /// [`SAME_BUF_ENTRIES`] (`(epoch, handle, dkey)`): catches ~90%+ of repeated
    /// direct buffer SRV checks in 2 ns without `HashSet` hashing, `heap.index`,
    /// `written` bitmaps, or `TESTED_DEPTH` TLS reads.
    static SAME_BUF_L1: std::cell::RefCell<[(u64, u64, u64); 512]> =
        const { std::cell::RefCell::new([(0, 0, 0); 512]) };
    /// Direct-mapped L1 cache `(cur_epoch, handle, dkey, tested_depth, depth_hit)`
    /// for repeated direct non-buffer SRV (texture) checks (`2.91x` faster than
    /// `bseen` + `seen` HashMap probing on direct texture slots).
    static SAME_TEX_L1: std::cell::RefCell<[(u64, u64, u64, usize, u8); 1024]> =
        const { std::cell::RefCell::new([(0, 0, 0, 0, 0); 1024]) };
}

#[inline]
fn direct_l1_on() -> bool {
    crate::toggled!("VICTORY_DIRECT_L1")
}

#[inline]
fn direct_l1_idx(handle: u64) -> usize {
    (((handle >> 5) ^ (handle >> 14)) as usize) & 511
}

#[inline]
fn direct_tex_l1_idx(handle: u64) -> usize {
    (((handle >> 5) ^ (handle >> 15)) as usize) & 1023
}

/// A `VIEW_TAG` table entry as [`SAME_ENTRIES`] knows it: its handle,
/// `(generation << 32) | index`, resource kind, tested depth target, and write flags.
type SameEntry = (u64, u64, ResourceType, usize, u8);

/// Whether decoration bakes scope `flush_for_bake` to the draw's own source
/// slots and inline already-shown `other_bytes` refreshes onto the bake's
/// current command list without draining the entire host GPU queue
/// (`VICTORY_BAKE_SCOPED_FLUSH`, default on via `toggled!`).
fn bake_scoped_flush() -> bool {
    crate::toggled!("VICTORY_BAKE_SCOPED_FLUSH")
}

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
/// Frame index when the draw path (`heap_pass` / `early_textures`) last woke
/// `victory-heap-textures` (`u64::MAX` = never woken yet). Used by
/// [`predrain_async_heap_textures`] so active gameplay frames skip the
/// Present-time pre-drain check in a single relaxed atomic load.
static LAST_DRAW_WAKE_FRAME: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);

/// Whether [`predrain_async_heap_textures`] should inspect live view heaps at
/// Present time (true during loading/splash/menu frames when the draw path has
/// not woken `victory-heap-textures` for at least 2 frames).
fn should_check_predrain(last_draw_wake_frame: u64, frame: u64) -> bool {
    last_draw_wake_frame == u64::MAX || frame.saturating_sub(last_draw_wake_frame) >= 2
}

/// Whether Present-time pre-drain should wake `victory-heap-textures` for the
/// largest live view heap `(heap_at, gpu, writes)` given page-remap/write
/// activity `noted` and current due-queue depth `pending_due`.
fn should_predrain_wake(
    last_seen: (usize, u64, u64),
    now_seen: (usize, u64, u64),
    noted: bool,
    pending_due: u64,
    frame: u64,
    last_predrain_frame: u64,
) -> bool {
    if now_seen.0 == 0 || now_seen.1 == 0 {
        return false;
    }
    if now_seen.2 == 0 && !noted && pending_due == 0 {
        return false;
    }
    if now_seen != last_seen || noted {
        return true;
    }
    pending_due > 0 && (last_predrain_frame == u64::MAX || frame.saturating_sub(last_predrain_frame) >= 4)
}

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
    wake_async_heap_textures_inner(heap, gpu, true);
}

fn wake_async_heap_textures_inner(heap: usize, gpu: u64, from_draw: bool) {
    if from_draw {
        LAST_DRAW_WAKE_FRAME.store(crate::frame::current(), Ordering::Relaxed);
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let spawned = std::thread::Builder::new().name("victory-heap-textures".to_owned()).spawn(|| {
            crate::cores::keep_streaming_worker(
                "victory-heap-textures",
                windows_sys::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL,
            );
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

/// Present-driven pre-drain hook (`VICTORY_TEX_PREDRAIN`, on unless `0`):
/// during loading screens, splash screens, or menus where shaders do not hit
/// the bindless draw path, the title still populates tens of thousands of
/// texture descriptors into its main view heap and maps pages via DirectStorage.
/// Waking `victory-heap-textures` here drains those textures continuously
/// throughout the loading screen instead of accumulating a 38k+ backlog that
/// causes white/untextured world geometry on gameplay frame 1.
/// During active gameplay frames where `draw.rs` already woke the worker, this
/// returns immediately after a single relaxed atomic load.
pub(crate) fn predrain_async_heap_textures() {
    if !async_heap_textures() || !crate::toggled!("VICTORY_TEX_PREDRAIN") {
        return;
    }
    let frame = crate::frame::current();
    if !should_check_predrain(LAST_DRAW_WAKE_FRAME.load(Ordering::Relaxed), frame) {
        return;
    }
    let Some(heap_at) = crate::descriptor::lent_heap() else {
        return;
    };
    static PREDRAIN_STATE: std::sync::Mutex<((usize, u64, u64), u64)> =
        std::sync::Mutex::new(((0, 0, 0), u64::MAX));
    let pending_due = HEAP_TEXTURES_QUEUE[1].load(Ordering::Relaxed);
    let wake = crate::descriptor::with_heap(heap_at, |heap| {
        let host = heap.host()?;
        let gpu = host.strides_gpu()?;
        let (writes, noted) = host.texture_news();
        let now_seen = (heap_at, gpu, writes);
        let mut st = PREDRAIN_STATE.lock().unwrap_or_else(|e| e.into_inner());
        if !should_predrain_wake(st.0, now_seen, noted, pending_due, frame, st.1) {
            return None;
        }
        st.0 = now_seen;
        st.1 = frame;
        drop(st);
        host.texture_views_remade();
        host.texture_slots_flip();
        Some((heap_at, gpu, writes, noted))
    })
    .flatten();
    if let Some((at, gpu, writes, noted)) = wake {
        static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            tracing::info!(
                frame,
                writes,
                noted,
                pending_due,
                "loading/present bindless texture pre-drain active (VICTORY_TEX_PREDRAIN=1)"
            );
        }
        wake_async_heap_textures_inner(at, gpu, false);
    }
}

/// Only boost `victory-heap-textures` from `BELOW_NORMAL` to `NORMAL` during
/// initial world-entry loading (`frame < 60 && burst_more`). Once gameplay is
/// active (`frame >= 60`), keeping the background texture worker at
/// `BELOW_NORMAL` prevents warp/streaming bursts from preempting `victory-list-*`
/// and title threads.
pub(super) fn should_boost_async_tex_priority(burst_more: bool, frame: u64) -> bool {
    burst_more && frame < 60
}

fn async_heap_textures_loop() {
    let mut last_seq = 0u64;
    let mut tex_list: Option<HostList> = None;
    let mut burst_more = false;
    let mut priority_boosted = false;
    loop {
        let want_boost = should_boost_async_tex_priority(burst_more, crate::frame::current());
        if want_boost != priority_boosted {
            priority_boosted = want_boost;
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
        // During loading/splash screens when no bindless 3D draws are feeding
        // `Host::execute_parts`, flush fallback texture lists directly from this
        // background worker (never from `victory-send`) so pre-drained fallback
        // uploads land on the GPU before gameplay frame 1 instead of sitting in
        // `PENDING_TEX_LISTS`. Active gameplay leaves draining to `execute_parts`.
        if PENDING_TEX_LIST_COUNT.load(Ordering::Acquire) > 0
            && should_check_predrain(LAST_DRAW_WAKE_FRAME.load(Ordering::Relaxed), crate::frame::current())
            && let Some(host) = crate::host::host()
        {
            let extra = take_pending_texture_lists();
            if !extra.is_empty() {
                let order: Vec<usize> = (0..extra.len()).collect();
                host.execute_late(extra, order);
            }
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
    crate::prod_default!("VICTORY_INDIRECT_WINDOW")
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
        Ok("1") => 1,
        Ok("2") => 2,
        Ok("3") => 3,
        _ if cfg!(test) => 1,
        _ if crate::host::place::narrow_mask() != 0 => 3,
        _ => 2,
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
    crate::prod_default!("VICTORY_QUIET_WAITS")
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
/// Cross-list & cross-frame reuse probe for `fresh_tables` misses (active ONLY when `VICTORY_PROF_TABLES=1`):
/// 0=no_cbv_miss, 1=no_cbv_slots, 2=no_cbv_same_f, 3=no_cbv_prev_f, 4=no_cbv_reuse_slots,
/// 5=all_same_f, 6=all_prev_f, 7=all_reuse_slots.
static FRESH_REUSE_N: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

struct FreshReuseTracker {
    frame: u64,
    prev: std::collections::HashSet<(u32, u64), std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    curr: std::collections::HashSet<(u32, u64), std::hash::BuildHasherDefault<crate::host::AddressHash>>,
}

static FRESH_REUSE_TRACKER: std::sync::OnceLock<std::sync::Mutex<FreshReuseTracker>> = std::sync::OnceLock::new();

pub(super) fn note_fresh_miss_reuse(frame: u64, n: u32, hash: u64, has_cbv: bool) {
    let lock = FRESH_REUSE_TRACKER.get_or_init(|| {
        std::sync::Mutex::new(FreshReuseTracker {
            frame: 0,
            prev: Default::default(),
            curr: Default::default(),
        })
    });
    let mut tr = lock.lock().unwrap_or_else(|e| e.into_inner());
    if tr.frame != frame {
        let old_curr = std::mem::take(&mut tr.curr);
        tr.prev = old_curr;
        tr.frame = frame;
    }
    let key = (n, hash);
    let in_curr = !tr.curr.insert(key);
    let in_prev = !in_curr && tr.prev.contains(&key);
    if !has_cbv {
        FRESH_REUSE_N[0].fetch_add(1, Ordering::Relaxed);
        FRESH_REUSE_N[1].fetch_add(u64::from(n), Ordering::Relaxed);
        if in_curr {
            FRESH_REUSE_N[2].fetch_add(1, Ordering::Relaxed);
            FRESH_REUSE_N[4].fetch_add(u64::from(n), Ordering::Relaxed);
        } else if in_prev {
            FRESH_REUSE_N[3].fetch_add(1, Ordering::Relaxed);
            FRESH_REUSE_N[4].fetch_add(u64::from(n), Ordering::Relaxed);
        }
    }
    if in_curr {
        FRESH_REUSE_N[5].fetch_add(1, Ordering::Relaxed);
        FRESH_REUSE_N[7].fetch_add(u64::from(n), Ordering::Relaxed);
    } else if in_prev {
        FRESH_REUSE_N[6].fetch_add(1, Ordering::Relaxed);
        FRESH_REUSE_N[7].fetch_add(u64::from(n), Ordering::Relaxed);
    }
}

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
        let fr: Vec<f64> = FRESH_REUSE_N
            .iter()
            .map(|a| a.swap(0, Ordering::Relaxed) as f64 / frames)
            .collect();
        tracing::info!(
            "fresh_reuse/f: no_cbv={:.0}(slots={:.0}) no_cbv_same_f={:.0} no_cbv_prev_f={:.0}(reuse_slots={:.0}) | all_same_f={:.0} all_prev_f={:.0}(reuse_slots={:.0})",
            fr[0], fr[1], fr[2], fr[3], fr[4], fr[5], fr[6], fr[7]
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

/// Per-side last-bound root-32bit-constant payloads (up to 2 distinct root
/// parameters per side, covering VS+PS / MS+PS graphics pipelines and compute
/// pipelines without clobbering across stages), avoiding redundant
/// `Set*Root32BitConstants` COM calls when consecutive draws emit identical
/// `user_data` words.
#[derive(Clone, Copy)]
struct RootConstSlot {
    param: u32,
    len: u32,
    vals: [u32; 64],
}

impl Default for RootConstSlot {
    fn default() -> Self {
        Self {
            param: 0,
            len: 0,
            vals: [0; 64],
        }
    }
}

#[derive(Default)]
struct RootConstCache([[RootConstSlot; 2]; 2]);

const INDIRECT_ARGS_CACHE_LEN: usize = 4;

enum CachedShadowSlot {
    Slot(usize),
    Owned(std::sync::Arc<crate::shadow::Shadow>),
}

enum BorrowedShadow<'a> {
    Borrowed(&'a std::sync::Arc<crate::shadow::Shadow>),
    Owned(std::sync::Arc<crate::shadow::Shadow>),
}

impl std::ops::Deref for BorrowedShadow<'_> {
    type Target = std::sync::Arc<crate::shadow::Shadow>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(s) => s,
            Self::Owned(s) => s,
        }
    }
}

/// 4-entry per-list MRU cache for `shadow::find_any` lookups (`execute_indirect`
/// arguments/count + VB/IB bindings). Borrows `&Arc<Shadow>` on hit with zero
/// `Weak::upgrade`, `SeqCst` fence, or cross-core `Arc` atomic refcount traffic
/// while `shadow_generations()` stays unchanged.
#[derive(Default)]
struct IndirectArgsCache {
    gens: (u64, u64),
    slots: [Option<(u64, u64, u64, std::sync::Arc<crate::shadow::Shadow>)>; INDIRECT_ARGS_CACHE_LEN],
}

impl IndirectArgsCache {
    #[inline]
    fn clear(&mut self) {
        self.slots = Default::default();
        self.gens = (0, 0);
    }

    #[inline]
    fn sync_gens(&mut self, gens: (u64, u64)) {
        if self.gens != gens {
            self.slots = Default::default();
            self.gens = gens;
        }
    }

    #[inline]
    fn resolve_slot(&mut self, address: u64, len: u64) -> Option<CachedShadowSlot> {
        let end = address.checked_add(len.max(1))?;
        let gens = crate::shadow::shadow_generations();
        self.sync_gens(gens);
        if len > 1 {
            for i in 0..INDIRECT_ARGS_CACHE_LEN {
                if let Some((lo, hi, buf_end, _)) = &self.slots[i]
                    && address >= *lo
                    && address < *hi
                    && end <= *buf_end
                {
                    if i != 0 {
                        self.slots[..=i].rotate_right(1);
                    }
                    if let Some((_, _, _, shadow)) = &self.slots[0] {
                        crate::shadow::note_loose_hit(shadow, address, end);
                    }
                    return Some(CachedShadowSlot::Slot(0));
                }
            }
        }
        let (shadow, span) = crate::shadow::find_any_with_span(address, len)?;
        if len > 1
            && let Some((lo, hi, buf_end, span_gens)) = span
            && span_gens == self.gens
        {
            let sid = shadow.id();
            if let Some(pos) = self.slots.iter().position(|e| {
                e.as_ref()
                    .is_some_and(|(elo, ehi, eend, es)| es.id() == sid && *elo == lo && *ehi == hi && *eend == buf_end)
            }) {
                if pos != 0 {
                    self.slots[..=pos].rotate_right(1);
                }
            } else {
                self.slots.rotate_right(1);
                self.slots[0] = Some((lo, hi, buf_end, shadow));
            }
            return Some(CachedShadowSlot::Slot(0));
        }
        Some(CachedShadowSlot::Owned(shadow))
    }

    #[inline]
    fn borrow_slot(&self, slot: CachedShadowSlot) -> BorrowedShadow<'_> {
        match slot {
            CachedShadowSlot::Slot(i) => BorrowedShadow::Borrowed(&self.slots[i].as_ref().unwrap().3),
            CachedShadowSlot::Owned(s) => BorrowedShadow::Owned(s),
        }
    }

    #[inline]
    fn find_any_ref(&mut self, address: u64, len: u64) -> Option<BorrowedShadow<'_>> {
        let slot = self.resolve_slot(address, len)?;
        Some(self.borrow_slot(slot))
    }

    /// Resolves `(a_addr, a_len)` and an optional `(b_addr, b_len)` while
    /// returning both as zero-atomic borrows against `&self`.
    #[inline]
    fn find_any_pair(
        &mut self,
        a: (u64, u64),
        b: Option<(u64, u64)>,
    ) -> Option<(BorrowedShadow<'_>, Option<Result<BorrowedShadow<'_>, ()>>)> {
        let mut a_slot = self.resolve_slot(a.0, a.1)?;
        let gens_a = self.gens;
        let a_id = match &a_slot {
            CachedShadowSlot::Slot(i) => Some(self.slots[*i].as_ref().unwrap().3.id()),
            CachedShadowSlot::Owned(_) => None,
        };
        let b_res = match b {
            None => None,
            Some((b_addr, b_len)) => match self.resolve_slot(b_addr, b_len) {
                Some(b_slot) => Some(Ok(b_slot)),
                None => Some(Err(())),
            },
        };
        if let Some(sid) = a_id {
            if self.gens == gens_a
                && let Some(pos) = self
                    .slots
                    .iter()
                    .position(|e| e.as_ref().is_some_and(|(_, _, _, s)| s.id() == sid))
            {
                a_slot = CachedShadowSlot::Slot(pos);
            } else {
                // Concurrent `shadow_generations()` bump invalidated `gens_a`
                // between `a` and `b`; unconditionally re-resolve `a` without
                // disturbing `b`.
                a_slot = CachedShadowSlot::Owned(crate::shadow::find_any(a.0, a.1)?);
            }
        }
        let a_ref = self.borrow_slot(a_slot);
        let b_ref = b_res.map(|r| r.map(|slot| self.borrow_slot(slot)));
        Some((a_ref, b_ref))
    }
}

#[inline]
fn refresh_already_covered(
    entries: &[(u64, u64, u64, u64, u64); INDIRECT_ARGS_CACHE_LEN],
    shadow_id: u64,
    reset_gen: u64,
    write_epoch: u64,
    from: u64,
    to: u64,
) -> bool {
    entries.iter().any(|&(sid, rg, we, lo, hi)| {
        sid == shadow_id && rg == reset_gen && we == write_epoch && from >= lo && to <= hi
    })
}

#[inline]
fn record_refresh_entry(
    entries: &mut [(u64, u64, u64, u64, u64); INDIRECT_ARGS_CACHE_LEN],
    shadow_id: u64,
    reset_gen: u64,
    write_epoch: u64,
    from: u64,
    to: u64,
) {
    if let Some(pos) = entries
        .iter()
        .position(|&(esid, erg, ewe, _, _)| esid == shadow_id && erg == reset_gen && ewe == write_epoch)
    {
        let (_, _, _, lo, hi) = entries[pos];
        let (new_lo, new_hi) = if from <= hi && to >= lo {
            (lo.min(from), hi.max(to))
        } else {
            (from, to)
        };
        entries[pos] = (shadow_id, reset_gen, write_epoch, new_lo, new_hi);
        if pos != 0 {
            entries[..=pos].rotate_right(1);
        }
    } else {
        entries.rotate_right(1);
        entries[0] = (shadow_id, reset_gen, write_epoch, from, to);
    }
}

#[inline]
fn refresh_cached_in(
    entries: &mut [(u64, u64, u64, u64, u64); INDIRECT_ARGS_CACHE_LEN],
    list: &HostList,
    shadow: &std::sync::Arc<crate::shadow::Shadow>,
    address: u64,
    len: u64,
) {
    let eff_len = len.min(shadow.left(address));
    if eff_len == 0 {
        return;
    }
    let from = address;
    let to = address + eff_len;
    let sid = shadow.id();
    let rg = list.reset_gen();
    let we = list.write_epoch();
    if refresh_already_covered(entries, sid, rg, we, from, to) {
        return;
    }
    shadow.refresh(list, address, eff_len);
    record_refresh_entry(entries, sid, rg, we, from, to);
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
    /// True after [`Self::soft_reset_between_lists`] dropped a previous merged
    /// list's `host_targets` without unbinding them on `list.list` yet; cleared
    /// on the next `set_targets` or before a graphics draw with no targets bound.
    stale_host_targets: bool,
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
    /// Whether `ClearUnorderedAccessView*` ran (or this is the first sync on a
    /// fresh list) since the last full wait, forcing conservative `UAV_BARRIER`
    /// fallback because `CLEAR_UAV` is incompatible with `ACCESS_COMMON`.
    uav_cleared: bool,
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
    /// Last observed 4-tuple recording epoch
    /// `(reset_gen, write_epoch, tex_write_epoch, tlas_epoch)` per side
    /// (`[graphics, compute]`) for selective root descriptor invalidation.
    host_root_epochs: [(u64, u64, u32, u32); 2],
    /// Per-side bitmask of root descriptor parameters dirtied by epoch changes
    /// (`write_epoch`/`tex_write_epoch` -> `static_data_params`;
    /// `tlas_epoch` -> `rtas_params`) that must re-bind on next set.
    host_root_dirty: [u64; 2],
    host_root_table: RootCache,
    host_root_table_mask: [u64; 2],
    host_root_consts: RootConstCache,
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
    /// Per-list cache of steady promoted descriptor tables (`draw/promoted.rs`,
    /// `VICTORY_PROMOTE_BINDINGS`) with `b3fd7221` anti-poisoning.
    promoted_cache: promoted::PromotedStageCache,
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
    /// Direct-mapped inline L1 fast cache for shared root SRVs by root slot
    /// (`(heap_ptr, addr_biased, write_epoch, gpu_handle_ptr)`), avoiding
    /// HashMap probes on hot repeat binds in the same command list.
    shared_root_fast_gfx: [(usize, u64, u64, u64); 32],
    shared_root_fast_cmp: [(usize, u64, u64, u64); 32],
    /// Per-list cache for `SLOT_TLAS_BASE..=SLOT_TLAS_MAX`:
    /// `(console_va, tlas_map_epoch, host_gpu_va)` avoiding repeat `tlas_map`
    /// locks across HWRT draws in the same command list.
    last_tlas: [(u64, u64, u64); 8],
    /// Per-list lock-free cache of shared CBV scratch `(src_addr, size) -> (gpu, res_raw)`
    /// already entered into `HostList::deferred.filled_held`, keyed by
    /// `list_cbv_gen == list.refresh_gen()`.
    list_cbv_cache: std::collections::HashMap<
        (u64, u32),
        (u64, usize, crate::descriptor::host::CachedCbvHandle),
        std::hash::BuildHasherDefault<crate::host::AddressHash>,
    >,
    list_cbv_gen: u64,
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
    /// 4-entry per-list MRU cache for `shadow::find_any` (`execute_indirect`
    /// arguments/count + VB/IB bindings) and same-epoch `Shadow::refresh` dedup.
    indirect_args_cache: IndirectArgsCache,
    indirect_refresh_cache: [(u64, u64, u64, u64, u64); INDIRECT_ARGS_CACHE_LEN],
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
            const TLS_SLAB: u32 = 4096;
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
                    if let Some(base) = host.dynamic_quiet(TLS_SLAB) {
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
            if let Some(base) = host.dynamic_quiet(SLAB) {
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
        self.promoted_cache.clear();
        self.recording = 0;
        self.root_srv_slots.clear();
        self.shared_root_ready.clear();
        self.shared_root_fast_gfx = [(0, 0, 0, 0); 32];
        self.shared_root_fast_cmp = [(0, 0, 0, 0); 32];
        self.last_tlas = [(0, 0, 0); 8];
        self.root_uav_slots.clear();
        self.root_view_cache.clear();
        self.indirect_args_cache.clear();
        self.indirect_refresh_cache = [(0, 0, 0, 0, 0); INDIRECT_ARGS_CACHE_LEN];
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
#[path = "../tests/unit/draw/heap_range_tests.rs"]
mod heap_range_tests;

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
const RECHECK_FRAMES: [u64; 4] = [4, 16, 64, 256];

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

static FIRST_UPLOAD_WINDOW: std::sync::Mutex<(u64, u64, u32)> = std::sync::Mutex::new((0, 0, 0));

/// Window-level spending outcome for [`first_upload_spend_outcome`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FirstUploadWindowOutcome {
    Admitted,
    OversizedWaiting,
    RefusedBytes,
    RefusedCount,
}

/// Per-slot first-upload admission decision recorded by [`FirstUploadStats`]
/// without altering any existing gating condition or short-circuit order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FirstUploadDecision {
    /// Passed visibility, room, and window reservation (before `admit_texture_pass`).
    WindowReserved,
    /// Passed `admit_texture_pass` as well: genuinely admitted for upload.
    Admitted,
    NotVisible,
    RoomRefused(crate::resource::FirstUpload),
    WindowRefusedBytes,
    WindowRefusedCount,
    OversizedWaiting,
    HostPressureRefused,
}

/// Atomic breakdown of over-the-line first-upload decisions plus a monotonic
/// mutex-serialized wall-clock admission gap tracker (`max_gap_ms`).
pub(super) struct FirstUploadStats {
    first_visible: AtomicU64,
    first_not_visible: AtomicU64,
    first_room_allowed: AtomicU64,
    first_room_refused_filled: AtomicU64,
    first_room_refused_whole: AtomicU64,
    first_room_refused_other: AtomicU64,
    first_window_reserved: AtomicU64,
    first_upload_admitted: AtomicU64,
    first_window_refused_bytes: AtomicU64,
    first_window_refused_count: AtomicU64,
    first_oversized_waiting: AtomicU64,
    first_host_pressure_refused: AtomicU64,
    /// `(last_admitted_ms, max_gap_ms)` updated monotonically under a short
    /// lock so out-of-order timestamps across threads never regress
    /// `last_admitted_ms` or inflate `max_gap_ms`.
    admitted_gap: std::sync::Mutex<(u64, u64)>,
}

impl FirstUploadStats {
    const fn new() -> Self {
        Self {
            first_visible: AtomicU64::new(0),
            first_not_visible: AtomicU64::new(0),
            first_room_allowed: AtomicU64::new(0),
            first_room_refused_filled: AtomicU64::new(0),
            first_room_refused_whole: AtomicU64::new(0),
            first_room_refused_other: AtomicU64::new(0),
            first_window_reserved: AtomicU64::new(0),
            first_upload_admitted: AtomicU64::new(0),
            first_window_refused_bytes: AtomicU64::new(0),
            first_window_refused_count: AtomicU64::new(0),
            first_oversized_waiting: AtomicU64::new(0),
            first_host_pressure_refused: AtomicU64::new(0),
            admitted_gap: std::sync::Mutex::new((0, 0)),
        }
    }

    #[inline]
    pub(super) fn note_visibility(&self, visible: bool) {
        if visible {
            self.first_visible.fetch_add(1, Ordering::Relaxed);
        } else {
            self.first_not_visible.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(super) fn note_room_allowed(&self) {
        self.first_room_allowed.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn record(&self, decision: FirstUploadDecision, now_ms: u64) {
        match decision {
            FirstUploadDecision::WindowReserved => {
                self.first_window_reserved.fetch_add(1, Ordering::Relaxed);
            }
            FirstUploadDecision::Admitted => {
                self.first_upload_admitted.fetch_add(1, Ordering::Relaxed);
                let stamp = now_ms.max(1);
                let mut g = self.admitted_gap.lock().unwrap_or_else(|e| e.into_inner());
                if g.0 != 0 && stamp > g.0 {
                    let gap = stamp - g.0;
                    if gap > g.1 {
                        g.1 = gap;
                    }
                }
                if stamp > g.0 {
                    g.0 = stamp;
                }
            }
            FirstUploadDecision::NotVisible => {}
            FirstUploadDecision::RoomRefused(why) => match why {
                crate::resource::FirstUpload::FilledCeiling => {
                    self.first_room_refused_filled.fetch_add(1, Ordering::Relaxed);
                }
                crate::resource::FirstUpload::WholeCard => {
                    self.first_room_refused_whole.fetch_add(1, Ordering::Relaxed);
                }
                crate::resource::FirstUpload::Allow
                | crate::resource::FirstUpload::ExplicitBudget
                | crate::resource::FirstUpload::NoMemory
                | crate::resource::FirstUpload::AllowanceOff => {
                    self.first_room_refused_other.fetch_add(1, Ordering::Relaxed);
                }
            },
            FirstUploadDecision::WindowRefusedBytes => {
                self.first_window_refused_bytes.fetch_add(1, Ordering::Relaxed);
            }
            FirstUploadDecision::WindowRefusedCount => {
                self.first_window_refused_count.fetch_add(1, Ordering::Relaxed);
            }
            FirstUploadDecision::OversizedWaiting => {
                self.first_oversized_waiting.fetch_add(1, Ordering::Relaxed);
            }
            FirstUploadDecision::HostPressureRefused => {
                self.first_host_pressure_refused.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub(super) fn take_line(&self) -> String {
        let vis = self.first_visible.swap(0, Ordering::Relaxed);
        let nvis = self.first_not_visible.swap(0, Ordering::Relaxed);
        let room_ok = self.first_room_allowed.swap(0, Ordering::Relaxed);
        let ref_ceil = self.first_room_refused_filled.swap(0, Ordering::Relaxed);
        let ref_card = self.first_room_refused_whole.swap(0, Ordering::Relaxed);
        let ref_oth = self.first_room_refused_other.swap(0, Ordering::Relaxed);
        let win_res = self.first_window_reserved.swap(0, Ordering::Relaxed);
        let admitted = self.first_upload_admitted.swap(0, Ordering::Relaxed);
        let ref_bytes = self.first_window_refused_bytes.swap(0, Ordering::Relaxed);
        let ref_cnt = self.first_window_refused_count.swap(0, Ordering::Relaxed);
        let ref_big = self.first_oversized_waiting.swap(0, Ordering::Relaxed);
        let host_p = self.first_host_pressure_refused.swap(0, Ordering::Relaxed);
        let max_gap_ms = {
            let mut g = self.admitted_gap.lock().unwrap_or_else(|e| e.into_inner());
            let gap = g.1;
            g.1 = 0;
            gap
        };
        format!(
            "first_upload: vis={vis} not_vis={nvis} room_ok={room_ok} room_ref(ceil={ref_ceil} card={ref_card} oth={ref_oth}) win_res={win_res} admitted={admitted} win_ref(bytes={ref_bytes} cnt={ref_cnt} oversized={ref_big}) host_p={host_p} max_gap_ms={max_gap_ms}"
        )
    }
}

pub(super) static FIRST_UPLOAD_STATS: FirstUploadStats = FirstUploadStats::new();

/// Atomically swaps period first-upload refusal counters and returns one
/// compact telemetry line (including `max_gap_ms` between consecutive
/// successful admissions).
pub(crate) fn first_upload_refusal_line() -> String {
    FIRST_UPLOAD_STATS.take_line()
}

/// Host physical RAM pressure zone (`P0-B5`, Wave 2A swamp fix):
/// - `Green`: `>= 4 GiB` physical free, no `critical_commit`, no `upload_refused`
///   -> full bounded zero-VRAM-growth reuse lane (`64 MiB/s`, `1024/s`).
/// - `Yellow`: OS file-cache soft dip (`768 MiB <= avail_phys < 4 GiB`),
///   `!critical_commit`, `!upload_refused`, AND `available_commit >= 8 GiB`
///   -> conservative bounded zero-VRAM-growth reuse lane (`16 MiB/s`, `256/s`)
///   so already-resident pool free blocks can still serve new visible terrain
///   textures without growing VRAM or causing black/blurry swamp grass.
/// - `Red`: hard memory crisis (`critical_commit`, `upload_refused`,
///   `avail_phys < 768 MiB`, `available_commit < 8 GiB`, or unknown `None`)
///   -> reuse lane 100% closed (fail-closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HostRamZone {
    Green,
    Yellow,
    Red,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReuseLaneMode {
    Off,
    Conservative,
    Full,
}

pub(super) fn host_ram_zone_for(
    headroom_bytes: Option<u64>,
    available_commit_bytes: Option<u64>,
    critical_commit: bool,
    upload_refused: bool,
) -> HostRamZone {
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    if critical_commit || upload_refused {
        return HostRamZone::Red;
    }
    match headroom_bytes {
        // Fail closed (`P1-11`): before a valid physical-RAM sample exists,
        // never claim `Green`/`Yellow` or open the bounded reuse lane.
        None => HostRamZone::Red,
        Some(h) if h < 768 * MIB => HostRamZone::Red,
        Some(h) if h < 4 * GIB => {
            if available_commit_bytes.is_some_and(|c| c >= 8 * GIB) {
                HostRamZone::Yellow
            } else {
                HostRamZone::Red
            }
        }
        Some(_) => HostRamZone::Green,
    }
}

/// Cached 1 Hz snapshot of Windows available commit bytes (zero hot-path syscalls).
fn cached_available_commit() -> Option<u64> {
    static LAST_MS: AtomicU64 = AtomicU64::new(0);
    static COMMIT: AtomicU64 = AtomicU64::new(u64::MAX);
    let now = crate::host::coarse_ms();
    let prev = LAST_MS.load(Ordering::Relaxed);
    let cached = COMMIT.load(Ordering::Relaxed);
    if cached != u64::MAX && now.saturating_sub(prev) < 1000 {
        return Some(cached);
    }
    if LAST_MS.compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        if let Some(status) = crate::residency::memory_status() {
            let bytes = crate::residency::available_commit(&status);
            COMMIT.store(bytes, Ordering::Relaxed);
            return Some(bytes);
        }
        return None;
    }
    (cached != u64::MAX).then_some(cached)
}

pub(super) fn current_host_ram_zone() -> HostRamZone {
    host_ram_zone_for(
        crate::residency::headroom(),
        cached_available_commit(),
        crate::residency::critical_commit(),
        crate::residency::upload_refused(),
    )
}

/// Proportional WDDM shared-memory spill line (`P0-B6`): `1800 MiB` on
/// `< 10 GiB` shared budgets (16 GB hosts), scaling smoothly to
/// `(shared_budget / 4).clamp(2560 MiB, 4096 MiB)` on 32–64 GB hosts.
pub(super) fn shared_spill_line(shared_budget: u64) -> u64 {
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    if shared_budget == 0 || shared_budget < 10 * GIB {
        1800 * MIB
    } else {
        (shared_budget / 4).clamp(2560 * MIB, 4096 * MIB)
    }
}

/// Whether and at what rate the bounded zero-VRAM-growth pool-reuse lane is
/// eligible for a first-upload slot (`P0-B5` + `P0-B6` + `P0-B2` + Wave 2A).
pub(super) fn reuse_lane_mode_for(
    host_zone: HostRamZone,
    memory: Option<[u64; 4]>,
) -> ReuseLaneMode {
    if host_zone == HostRamZone::Red {
        return ReuseLaneMode::Off;
    }
    if let Some([_, _, shared_budget, shared_used]) = memory
        && shared_used >= shared_spill_line(shared_budget)
    {
        return ReuseLaneMode::Off;
    }
    match host_zone {
        HostRamZone::Green => ReuseLaneMode::Full,
        HostRamZone::Yellow => ReuseLaneMode::Conservative,
        HostRamZone::Red => ReuseLaneMode::Off,
    }
}

/// Continuous-refill bounded token bucket for implicit first-upload pacing
/// (`P1-B9` + `P0-B7` + `P1-B8`).
///
/// - Refills smoothly at 1 ms granularity from a monotonic lock-internal clock
///   (eliminating 4.7–5.14 s hard-wall blackouts and cross-thread bucket resets).
/// - Uses a signed byte balance (`bytes_bal`) so a single oversized texture
///   (`burst_bytes < bytes <= max_single_bytes`, up to `32 MiB`) can borrow
///   credit once the bucket reaches full burst (`bytes_bal >= burst_bytes`)
///   and repay at the exact bounded average rate, while refusing without
///   spending when below full burst so smaller visible textures are never
///   blocked (`P0-B7`).
#[derive(Debug, Clone, Copy)]
pub(super) struct FirstUploadBucket {
    last_ms: u64,
    bytes_bal: i64,
    bytes_rem: u64,
    count_milli: u64,
    count_rem: u64,
    /// Dedicated small-texture guarantee reserve (`<= 64 KiB` visible faces)
    /// carved out of the total byte rate (`75% main + 25% small`, with `small`
    /// overflow flowing back to `main` so total byte rate stays strictly
    /// `<= 100%`, `P1-13`).
    small_reserve: u64,
    small_rem: u64,
    /// Monotonic expiry timestamp (`ms`, 0 = inactive) for `oversized_pending`
    /// so a vanished oversized texture cannot permanently block `> 64 KiB`
    /// ordinary uploads (`P1-13`).
    oversized_pending_until_ms: u64,
    initialized: bool,
}

impl FirstUploadBucket {
    const SMALL_TEX_MAX: u64 = 64 << 10;
    const SMALL_RESERVE_CAP: u64 = 256 << 10;
    const OVERSIZED_PENDING_TTL_MS: u64 = 2_000;

    const fn new() -> Self {
        Self {
            last_ms: 0,
            bytes_bal: 0,
            bytes_rem: 0,
            count_milli: 0,
            count_rem: 0,
            small_reserve: 0,
            small_rem: 0,
            oversized_pending_until_ms: 0,
            initialized: false,
        }
    }

    /// Spends `(bytes, 1)` against a smooth token bucket with exact remainder
    /// accumulation (`P1-13`), uncapped debt-repayment refill (`bytes_bal < 0`),
    /// strict `<= 100%` total byte-rate split (`75% main + 25% small` with
    /// overflow back to `main`), and TTL-bounded oversized-vs-small arbitration.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn spend(
        &mut self,
        now_ms: u64,
        bytes: u64,
        rate_bytes_per_s: u64,
        burst_bytes: u64,
        rate_count_milli_per_s: u64,
        burst_count: u32,
        max_single_bytes: u64,
    ) -> FirstUploadWindowOutcome {
        let burst_bytes_i = burst_bytes.min(i64::MAX as u64) as i64;
        let burst_count_milli = u64::from(burst_count).saturating_mul(1000);
        let small_cap = Self::SMALL_RESERVE_CAP.min(burst_bytes);
        if !self.initialized {
            self.initialized = true;
            self.last_ms = now_ms;
            self.bytes_bal = burst_bytes_i;
            self.count_milli = burst_count_milli;
            self.small_reserve = small_cap;
        } else if now_ms > self.last_ms {
            let raw_dt = now_ms - self.last_ms;
            self.last_ms = now_ms;
            // When repaying negative debt (`bytes_bal < 0`), do NOT truncate `dt_ms`
            // to 5 s so a 32 MiB debt clears completely after 10 s idle (`P1-13`).
            let dt_bytes = if self.bytes_bal < 0 { raw_dt.min(60_000) } else { raw_dt.min(5_000) };
            let dt_other = raw_dt.min(5_000);

            // Split `rate_bytes_per_s` strictly into `main_rate (75%) + small_rate (25%)`
            // (`main_rate + small_rate == rate_bytes_per_s`), with any `small_reserve`
            // overflow flowing back to `main`, keeping total byte rate `<= 100%`.
            let small_rate = rate_bytes_per_s / 4;
            let main_rate = rate_bytes_per_s - small_rate;

            let num_s = u128::from(small_rate) * u128::from(dt_bytes) + u128::from(self.small_rem);
            let add_small = (num_s / 1000).min(u64::MAX as u128) as u64;
            self.small_rem = (num_s % 1000) as u64;
            let room_small = small_cap.saturating_sub(self.small_reserve);
            let to_small = add_small.min(room_small);
            let overflow_to_main = add_small - to_small;
            self.small_reserve += to_small;

            let num_b = u128::from(main_rate) * u128::from(dt_bytes) + u128::from(self.bytes_rem);
            let add_main = (num_b / 1000).min(i64::MAX as u128) as i64;
            self.bytes_rem = (num_b % 1000) as u64;
            let add_total_main = add_main.saturating_add(overflow_to_main.min(i64::MAX as u64) as i64);
            self.bytes_bal = self.bytes_bal.saturating_add(add_total_main).min(burst_bytes_i);

            let num_c = u128::from(rate_count_milli_per_s) * u128::from(dt_other) + u128::from(self.count_rem);
            let add_count = (num_c / 1000).min(u64::MAX as u128) as u64;
            self.count_rem = (num_c % 1000) as u64;
            self.count_milli = self.count_milli.saturating_add(add_count).min(burst_count_milli);
        }

        if self.oversized_pending_until_ms != 0 && self.last_ms >= self.oversized_pending_until_ms {
            self.oversized_pending_until_ms = 0;
        }
        let oversized_pending = self.oversized_pending_until_ms != 0;

        if bytes > max_single_bytes {
            return FirstUploadWindowOutcome::OversizedWaiting;
        }
        if burst_count == 0 || self.count_milli < 1000 {
            return FirstUploadWindowOutcome::RefusedCount;
        }
        let need_i = bytes.min(i64::MAX as u64) as i64;
        if bytes > burst_bytes {
            // Oversized single texture (`burst_bytes < bytes <= max_single_bytes`):
            // admit by borrowing once main `bytes_bal` reaches full `burst_bytes_i`;
            // otherwise arm a TTL-bounded `oversized_pending` window so main
            // `bytes_bal` is protected from being drained by small trickles (`P1-13`).
            if self.bytes_bal >= burst_bytes_i {
                self.bytes_bal = self.bytes_bal.saturating_sub(need_i);
                self.count_milli -= 1000;
                self.oversized_pending_until_ms = 0;
                return FirstUploadWindowOutcome::Admitted;
            }
            self.oversized_pending_until_ms = self.last_ms.saturating_add(Self::OVERSIZED_PENDING_TTL_MS);
            return FirstUploadWindowOutcome::OversizedWaiting;
        }

        // Small visible texture (`<= 64 KiB`) while an oversized texture is waiting
        // OR while main bucket is repaying debt (`bytes_bal < need_i`): draw from
        // the bounded `small_reserve` so small faces are never completely locked out
        // AND main `bytes_bal` still refills cleanly for the waiting oversized texture!
        if bytes <= Self::SMALL_TEX_MAX && (oversized_pending || self.bytes_bal < need_i) {
            if self.small_reserve >= bytes {
                self.small_reserve -= bytes;
                self.count_milli -= 1000;
                return FirstUploadWindowOutcome::Admitted;
            }
            return FirstUploadWindowOutcome::RefusedBytes;
        }

        if !oversized_pending && self.bytes_bal >= need_i {
            self.bytes_bal -= need_i;
            self.count_milli -= 1000;
            FirstUploadWindowOutcome::Admitted
        } else {
            FirstUploadWindowOutcome::RefusedBytes
        }
    }
}

/// Smooth implicit token bucket for heap-growth first uploads (`P1-B9` + `P0-B7`).
static FIRST_UPLOAD_BUCKET: std::sync::Mutex<FirstUploadBucket> = std::sync::Mutex::new(FirstUploadBucket::new());

/// Independent bounded token bucket for verified zero-growth pool-reuse first
/// uploads (`P0-B2` + `P0-B5`): strictly separated from `FIRST_UPLOAD_BUCKET`
/// so reuse traffic never pollutes heap-growth accounting.
static REUSE_UPLOAD_BUCKET: std::sync::Mutex<FirstUploadBucket> = std::sync::Mutex::new(FirstUploadBucket::new());

/// Parameters for the smooth `500 ms` implicit pacing bucket (exact average
/// rate parity with the prior `5,000 ms` windows: `acute` = `6.4 MiB/s` &
/// `102.4/s`; `vram/shared` = `4.8 MiB/s` & `102.4/s`; healthy = full headroom).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SmoothBucketParams {
    rate_bytes_per_s: u64,
    burst_bytes: u64,
    rate_count_milli_per_s: u64,
    burst_count: u32,
    max_single_bytes: u64,
    acute_capped: bool,
}

fn smooth_bucket_params(
    memory: Option<[u64; 4]>,
    reserve: u64,
    acute_pressure: bool,
) -> SmoothBucketParams {
    const MIB: u64 = 1 << 20;
    const SHARED_SPILL_BYTES: u64 = 1800 * MIB;
    const MAX_SINGLE_TEX: u64 = 32 * MIB;
    let head = crate::resource::first_upload_headroom(memory, reserve);
    if acute_pressure {
        // 32 MiB / 5s = 6.4 MiB/s; 512 / 5s = 102.4/s; 500 ms burst = 3.2 MiB / 51.
        let rate_b = (32 * MIB) / 5;
        let burst_b = head.min(rate_b / 2);
        SmoothBucketParams {
            rate_bytes_per_s: rate_b,
            burst_bytes: burst_b,
            rate_count_milli_per_s: 102_400,
            burst_count: 51,
            max_single_bytes: head.min(MAX_SINGLE_TEX),
            acute_capped: true,
        }
    } else if let Some([budget, used, _, shared_used]) = memory
        && ((budget > 0 && used >= budget / 100 * 86) || shared_used >= SHARED_SPILL_BYTES)
    {
        // 24 MiB / 5s = 4.8 MiB/s; 512 / 5s = 102.4/s; 500 ms burst = 2.4 MiB / 51.
        let rate_b = (24 * MIB) / 5;
        let burst_b = head.min(rate_b / 2);
        SmoothBucketParams {
            rate_bytes_per_s: rate_b,
            burst_bytes: burst_b,
            rate_count_milli_per_s: 102_400,
            burst_count: 51,
            max_single_bytes: head.min(MAX_SINGLE_TEX),
            acute_capped: false,
        }
    } else {
        // Healthy memory: full headroom, unlimited count.
        SmoothBucketParams {
            rate_bytes_per_s: head,
            burst_bytes: head,
            rate_count_milli_per_s: u64::from(u32::MAX),
            burst_count: u32::MAX,
            max_single_bytes: head,
            acute_capped: false,
        }
    }
}

/// Attempts admission via the independent bounded pool-reuse lane (`P0-B2` +
/// `P0-B5` + `P1-12`): returns `Some(TextureReuseReservation)` ONLY when:
/// 1. Neither `VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MB` nor `_MS` is explicitly
///    set (explicit overrides like `WINDOW_MB=0` are 100% honored);
/// 2. `HostRamZone::Green` (`>= 4 GiB` physical free, no acute/critical/OOM)
///    and no true WDDM shared-memory spill (note: the reuse lane guarantees
///    zero destination-VRAM heap growth, while upload staging remains bounded
///    by `allow_staging_growth` + `HostRamZone::Green`);
/// 3. An actual aligned slice is atomically reserved from an already-resident
///    texture pool block (`pool::reserve_texture_reuse`);
/// 4. The independent bounded `REUSE_UPLOAD_BUCKET` (`64 MiB/s`, `1024 tex/s`,
///    `500 ms` burst `32 MiB / 512`) admits the upload.
///
/// If the bucket refuses, the reservation is dropped immediately (returning
/// the slice to the pool with zero VRAM growth).
pub(super) fn try_reserve_first_upload_reuse(
    bytes: u64,
    memory: Option<[u64; 4]>,
) -> Option<crate::pool::TextureReuseReservation> {
    const MIB: u64 = 1 << 20;
    if has_explicit_first_upload_window() {
        return None;
    }
    let (rate_b, burst_b, rate_c, burst_c) = match reuse_lane_mode_for(current_host_ram_zone(), memory) {
        ReuseLaneMode::Off => return None,
        ReuseLaneMode::Conservative => (16 * MIB, 8 * MIB, 256_000, 128),
        ReuseLaneMode::Full => (64 * MIB, 32 * MIB, 1_024_000, 512),
    };
    let align = if bytes <= (64 << 10) { 4 << 10 } else { 64 << 10 };
    let reservation = crate::pool::reserve_texture_reuse(bytes, align)?;
    let admitted = {
        let mut bucket = REUSE_UPLOAD_BUCKET.lock().unwrap_or_else(|e| e.into_inner());
        let now_ms = crate::host::now_ms();
        bucket.spend(now_ms, bytes, rate_b, burst_b, rate_c, burst_c, 32 * MIB)
            == FirstUploadWindowOutcome::Admitted
    };
    admitted.then_some(reservation)
}

fn has_explicit_first_upload_window() -> bool {
    static EXPLICIT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *EXPLICIT.get_or_init(|| {
        std::env::var_os("VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MB").is_some()
            || std::env::var_os("VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MS").is_some()
    })
}

fn first_upload_reserve_outcome(bytes: u64, memory: Option<[u64; 4]>, reserve: u64) -> (FirstUploadWindowOutcome, bool) {
    let acute = crate::residency::acute_physical_pressure();
    if has_explicit_first_upload_window() {
        let (cap_bytes, cap_count, acute_capped) = first_upload_window_limits_with_acute(memory, reserve, acute);
        let mut window = FIRST_UPLOAD_WINDOW.lock().unwrap_or_else(|e| e.into_inner());
        // Sample monotonic clock INSIDE lock (`P1-B9`) so concurrent threads
        // can never roll `window.0` backwards and reset the window.
        let now = (crate::host::now_ms() / first_upload_window_ms()).max(window.0);
        return (first_upload_spend_outcome(&mut window, now, bytes, cap_bytes, cap_count), acute_capped);
    }
    let params = smooth_bucket_params(memory, reserve, acute);
    let mut bucket = FIRST_UPLOAD_BUCKET.lock().unwrap_or_else(|e| e.into_inner());
    let now_ms = crate::host::now_ms();
    let out = bucket.spend(
        now_ms,
        bytes,
        params.rate_bytes_per_s,
        params.burst_bytes,
        params.rate_count_milli_per_s,
        params.burst_count,
        params.max_single_bytes,
    );
    (out, params.acute_capped)
}

/// Without an explicit `VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MB`, the window
/// spends the real headroom under the hard guards, not a flat 128 MiB. Each
/// upload is still checked against `room_for_first_upload`, so the 72% line
/// and 80% ceiling remain the binding limits as the window drains.
///
/// Pure limits calculation `(cap_bytes, cap_count, acute_capped)` for
/// [`first_upload_window_limits_with_acute`]:
/// - Explicit `VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MB`: `(cap, u32::MAX, false)`.
/// - Acute host physical RAM pressure (`< 1.5 GiB` free): `(head.min(32 MiB), 512, true)`.
/// - VRAM / shared-spill pressure (`local_used >= 86%` of `local_budget` OR
///   `shared_used >= 1800 MiB`): `(head.min(24 MiB), 512, false)`.
/// - Healthy memory: `(head, u32::MAX, false)`.
fn first_upload_window_limits_detail(
    explicit: Option<u64>,
    memory: Option<[u64; 4]>,
    reserve: u64,
    acute_pressure: bool,
) -> (u64, u32, bool) {
    const PRESSURE_COUNT_CAP: u32 = 512;
    const SHARED_SPILL_BYTES: u64 = 1800u64 << 20;
    if let Some(cap) = explicit {
        (cap, u32::MAX, false)
    } else {
        let head = crate::resource::first_upload_headroom(memory, reserve);
        if acute_pressure {
            (head.min(32 << 20), PRESSURE_COUNT_CAP, true)
        } else if let Some([budget, used, _, shared_used]) = memory
            && ((budget > 0 && used >= budget / 100 * 86) || shared_used >= SHARED_SPILL_BYTES)
        {
            (head.min(24 << 20), PRESSURE_COUNT_CAP, false)
        } else {
            (head, u32::MAX, false)
        }
    }
}

#[cfg(test)]
fn first_upload_window_limits_with(
    explicit: Option<u64>,
    memory: Option<[u64; 4]>,
    reserve: u64,
    acute_pressure: bool,
) -> (u64, u32) {
    let (cap_bytes, cap_count, _) = first_upload_window_limits_detail(explicit, memory, reserve, acute_pressure);
    (cap_bytes, cap_count)
}

fn first_upload_window_limits_with_acute(
    memory: Option<[u64; 4]>,
    reserve: u64,
    acute_pressure: bool,
) -> (u64, u32, bool) {
    static EXPLICIT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let explicit = EXPLICIT
        .get_or_init(|| std::env::var_os("VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MB").is_some())
        .then(first_upload_window_bytes);
    first_upload_window_limits_detail(explicit, memory, reserve, acute_pressure)
}

/// Detailed accounting for [`first_upload_spend`], distinguishing oversized
/// single-request refusals (`bytes > cap_bytes`), count-cap refusals, and
/// cumulative byte-cap refusals without changing any admission predicate.
fn first_upload_spend_outcome(
    window: &mut (u64, u64, u32),
    now: u64,
    bytes: u64,
    cap_bytes: u64,
    cap_count: u32,
) -> FirstUploadWindowOutcome {
    if window.0 != now || now.wrapping_sub(window.0) > 1 {
        // A request past the cap is refused and spends nothing: the window
        // starts empty, so the smaller faces of the same window still go.
        // It was set to the cap whole here, and the rest of the window was
        // starved (a defect named on issue #1496).
        let fits = bytes <= cap_bytes && cap_count > 0;
        *window = (now, if fits { bytes } else { 0 }, u32::from(fits));
        return if fits {
            FirstUploadWindowOutcome::Admitted
        } else if cap_count == 0 {
            FirstUploadWindowOutcome::RefusedCount
        } else {
            FirstUploadWindowOutcome::OversizedWaiting
        };
    }
    let spent_bytes = window.1.saturating_add(bytes);
    let spent_count = window.2.saturating_add(1);
    if spent_bytes <= cap_bytes && spent_count <= cap_count {
        window.1 = spent_bytes;
        window.2 = spent_count;
        FirstUploadWindowOutcome::Admitted
    } else if bytes > cap_bytes {
        FirstUploadWindowOutcome::OversizedWaiting
    } else if spent_count > cap_count {
        FirstUploadWindowOutcome::RefusedCount
    } else {
        FirstUploadWindowOutcome::RefusedBytes
    }
}

/// The accounting in [`first_upload_reserve_outcome`], kept separate so a test
/// can prove that small faces do not use a 64 MiB room-check floor as their cost.
#[cfg(test)]
fn first_upload_spend(
    window: &mut (u64, u64, u32),
    now: u64,
    bytes: u64,
    cap_bytes: u64,
    cap_count: u32,
) -> bool {
    first_upload_spend_outcome(window, now, bytes, cap_bytes, cap_count) == FirstUploadWindowOutcome::Admitted
}

#[cfg(test)]
#[path = "../tests/unit/draw/first_upload_window_tests.rs"]
mod first_upload_window_tests;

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

mod bind;
mod heap_textures;
mod promoted;
mod table_cache;

use heap_textures::*;
pub(crate) use table_cache::{Few, view_kind};
use table_cache::*;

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
        self.stale_host_targets = false;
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
        self.promoted_cache.clear();
        self.root_srv_slots.clear();
        self.shared_root_ready.clear();
        self.shared_root_fast_gfx = [(0, 0, 0, 0); 32];
        self.shared_root_fast_cmp = [(0, 0, 0, 0); 32];
        self.last_tlas = [(0, 0, 0); 8];
        self.bound_psos.clear();
        self.bound_psos_gen = 0;
        self.list_cbv_cache.clear();
        self.list_cbv_gen = 0;
        self.root_uav_slots.clear();
        self.root_view_cache.clear();
        self.indirect_args_cache.clear();
        self.indirect_refresh_cache = [(0, 0, 0, 0, 0); INDIRECT_ARGS_CACHE_LEN];
        self.bound_view_heap = None;
        self.tables_gone = false;
        self.recording = 0;
    }

    /// Lightweight D3D12 guest-binding reset between consecutive small Direct
    /// guest command lists coalesced onto one open [`HostList`]
    /// (`VICTORY_THIN_COALESCE_LISTS`).
    ///
    /// Resets every logical D3D12 guest binding (pipeline, heaps, roots, VB/IB,
    /// render targets, viewports, scissors, blend/stencil/depth-bounds, topology,
    /// sample mask, indirect batch/window) while preserving per-HostList
    /// translation caches (`dynamic`, `fresh_tables`, `list_cbv_cache`,
    /// `bound_psos`, `shared_root_ready`, `root_view_cache`, `bound_view_heap`,
    /// `heap_buffers_ready`, `heap_strides_ready`) and still-valid host command-list
    /// state caches (`host_pipeline`, `host_roots`, `host_heaps`, `host_topology`,
    /// `host_vertex_mask`, `host_index`) when `clobbered` is `false`.
    pub(crate) fn soft_reset_between_lists(
        &mut self,
        list: &HostList,
        pipeline: This,
        clobbered: bool,
    ) {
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
        if self.host_targets.take().is_some() && !clobbered {
            self.stale_host_targets = true;
        } else if clobbered {
            self.stale_host_targets = false;
        }
        self.target_bounds = None;
        self.viewports.clear();
        self.scissors.clear();
        self.host_scissors.clear();
        self.host_viewports_set = false;
        self.host_scissors_set = false;
        if self.blend.take().is_some_and(|b| b != [0.0; 4]) && !list.is_compute {
            crate::draw::blend_factor(list, Some(&[0.0; 4]));
        }
        self.host_blend_set = false;
        if self.stencil.take().is_some_and(|s| s != 0) && !list.is_compute {
            crate::draw::stencil_ref(list, 0);
        }
        self.host_stencil_set = false;
        if self.depth_bounds.take().is_some_and(|b| b != [0.0, 1.0]) && !list.is_compute {
            crate::draw::depth_bounds(list, 0.0, 1.0);
        }
        self.host_depth_bounds_set = false;
        self.window = None;
        self.batch = None;
        if clobbered {
            self.host_pipeline = 0;
            self.clear_all_host_roots();
            self.host_heaps = [0; 2];
            self.host_heaps_set = false;
            self.host_topology = None;
            self.host_vertex_mask = 0;
            self.host_index = None;
            self.root_view_cache.clear();
        }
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
    pub(super) fn invalidate_compute_root_consts(&mut self) {
        self.host_root_consts.0[1][0].len = 0;
        self.host_root_consts.0[1][1].len = 0;
    }

    #[inline]
    fn clear_host_roots(&mut self, compute: bool) {
        let i = usize::from(compute);
        self.host_roots[i] = 0;
        self.host_root_va_mask[i] = 0;
        self.host_root_dirty[i] = 0;
        self.host_root_table_mask[i] = 0;
        self.host_root_consts.0[i][0].len = 0;
        self.host_root_consts.0[i][1].len = 0;
    }

    #[inline]
    fn clear_all_host_roots(&mut self) {
        self.host_roots = [0; 2];
        self.host_root_va_mask = [0; 2];
        self.host_root_dirty = [0; 2];
        self.host_root_table_mask = [0; 2];
        for side in &mut self.host_root_consts.0 {
            side[0].len = 0;
            side[1].len = 0;
        }
    }

    #[inline]
    fn set_root_srv(&mut self, l: &ID3D12GraphicsCommandList, compute: bool, param: u32, gpu: u64) {
        let side = usize::from(compute);
        let p = param as usize;
        if p < 64 {
            let bit = 1u64 << p;
            if self.host_root_va_mask[side] & bit != 0
                && self.host_root_dirty[side] & bit == 0
                && self.host_root_va.0[side][p] == gpu
            {
                return;
            }
            self.host_root_va.0[side][p] = gpu;
            self.host_root_va_mask[side] |= bit;
            self.host_root_dirty[side] &= !bit;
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
            if self.host_root_va_mask[side] & bit != 0
                && self.host_root_dirty[side] & bit == 0
                && self.host_root_va.0[side][p] == gpu
            {
                return;
            }
            self.host_root_va.0[side][p] = gpu;
            self.host_root_va_mask[side] |= bit;
            self.host_root_dirty[side] &= !bit;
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
            if self.host_root_va_mask[side] & bit != 0
                && self.host_root_dirty[side] & bit == 0
                && self.host_root_va.0[side][p] == gpu
            {
                return;
            }
            self.host_root_va.0[side][p] = gpu;
            self.host_root_va_mask[side] |= bit;
            self.host_root_dirty[side] &= !bit;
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
        self.stale_host_targets = false;
        self.last_depth_state = 0;
        self.targets.clear();
        // D3D12 allows at most 8 simultaneous render targets: keep `views` and
        // `keys` inline on the stack so `set_targets` cache hits perform zero
        // heap allocations.
        let mut views: StackFew<_, 8> = StackFew::new();
        let mut keys: StackFew<_, 8> = StackFew::new();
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
        let dsv_key = dsv.as_ref().map(|&(texture, key, _)| (texture.as_raw() as usize, key));
        self.targets_square_mrt4 = self.depth == 0
            && self.targets.len() >= 4
            && self
                .targets
                .first()
                .and_then(|&t| crate::resource::texture_kind(t as This))
                .is_some_and(|(w, h, _)| w >= 512 && w == u64::from(h));
        static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *CACHE.get_or_init(|| std::env::var("VICTORY_BIND_CACHE").map_or(true, |v| v != "0"))
            && self
                .host_targets
                .as_ref()
                .is_some_and(|bound| bound.keys.1 == dsv_key && keys.eq_slice(&bound.keys.0))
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
        views.for_each_ref(|&(texture, ref desc)| {
            if let Some(t) = texture
                && let Some(b) = rtv_bounds(t, desc.as_ref())
            {
                fold_bounds(b);
            }
        });
        if let Some((texture, _, desc)) = &dsv {
            fold_bounds(dsv_bounds(texture, desc.as_ref()));
        }
        let bounds_changed = self.target_bounds != bounds;
        self.target_bounds = bounds;
        let bound = BoundTargets {
            keys: (keys.into_vec(), dsv_key),
            colour: views.into_vec().into_iter().map(|(texture, desc)| (texture.cloned(), desc)).collect(),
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
        self.stale_host_targets = false;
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
    /// (`victory_shader::emit::USER_MEMORY_BASE`, `USER_VIEW_ADDRESS`,
    /// `USER_ZERO`, `USER_GROUP_BASE`, `USER_PROMOTED_SRV_SHIFTS`).
    fn host_word(
        &self,
        compute: bool,
        kind: u32,
        slot: u8,
        dword: u32,
        memory: Option<&crate::memory::Ready>,
        promoted_shifts: u32,
    ) -> u32 {
        use victory_shader::emit::{
            USER_GROUP_BASE, USER_MEMORY_BASE, USER_PROMOTED_SRV_SHIFTS, USER_ROOT_ADDRESS,
            USER_VIEW_ADDRESS, USER_VIEW_BIAS, USER_ZERO,
        };
        if kind == USER_ZERO {
            return 0;
        }
        if kind == USER_GROUP_BASE {
            return 0;
        }
        if kind == USER_PROMOTED_SRV_SHIFTS {
            return promoted_shifts;
        }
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
            Some(&Root::Table(table)) => {
                crate::descriptor::view_address_at(table + u64::from(dword) * 4).unwrap_or(0)
            }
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

    /// Records the two colour table textures bound in root slot 0 by
    /// `hair_resolve_cs` so subsequent `CopyTextureRegion` uploads into them
    /// snapshot their source rows during recording.
    pub(super) fn note_hair_tables(&self) {
        if let Some(&Root::Table(first)) = self.compute.first() {
            crate::hairtables::note_with(|| {
                crate::hairtables::VIEWS_AT.map(|at| {
                    let handle = first.checked_add(at)?;
                    self.heap_of(handle)?;
                    crate::descriptor::view(handle)
                })
            });
        }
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
                    && let Some(shadow) = self.indirect_args_cache.find_any_ref(v.address, u64::from(v.size))
                {
                    refresh_cached_in(&mut self.indirect_refresh_cache, list, &shadow, v.address, u64::from(v.size));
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
            let Some(shadow) = self.indirect_args_cache.find_any_ref(v.address, u64::from(v.size)) else {
                return false;
            };
            refresh_cached_in(&mut self.indirect_refresh_cache, list, &shadow, v.address, u64::from(v.size));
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
            if self.stale_host_targets {
                self.stale_host_targets = false;
                // SAFETY: an open list; the next coalesced guest list drew without
                // calling `OMSetRenderTargets` after an earlier list bound targets.
                unsafe { l.OMSetRenderTargets(0, None, false, None) };
            }
            for &t in &self.targets {
                if !crate::barriers::title_enhanced() || !list.keep_enhanced_title(t as This) {
                    crate::list::queue_state(list, t as This, RENDER_TARGET);
                }
                list.linear_texture_written(t as This);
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
                if !crate::barriers::title_enhanced()
                    || !list.keep_enhanced_title(self.depth as This)
                {
                    crate::list::queue_state(list, self.depth as This, state);
                }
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
        // `#2095` (`P0-1`): an internal `HostList::pass_plane` triggered by
        // `BarrierX` / `title_transition` clobbers graphics heaps/roots/PSO/OM/RS;
        // replay all guest bindings before checking cached host state.
        if list.take_pass_state() {
            self.replay(list);
        }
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
            && p.stages.iter().any(|s| {
                !s.root_uavs.is_empty()
                    || !s.root_srvs.is_empty()
                    || !s.promoted_table_srvs.is_empty()
                    || s.promoted_srv_bundle.is_some()
                    || s.promoted_table_uavs.is_some()
            })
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
        if !p.mesh && !list.is_compute && list.is_mesh_bound() {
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
            self.host_root_dirty[side] = 0;
            self.host_root_epochs[side] = (
                list.reset_gen(),
                list.write_epoch().wrapping_add(list.root_bind_epoch()),
                list.tex_write_epoch(),
                list.tlas_epoch(),
            );
            self.host_root_table_mask[side] = 0;
            self.host_root_consts.0[side][0].len = 0;
            self.host_root_consts.0[side][1].len = 0;
        } else {
            let side = usize::from(compute);
            let cur = (
                list.reset_gen(),
                list.write_epoch().wrapping_add(list.root_bind_epoch()),
                list.tex_write_epoch(),
                list.tlas_epoch(),
            );
            reconcile_root_epochs(
                &mut self.host_root_epochs[side],
                cur,
                p.static_data_params,
                p.rtas_params,
                &mut self.host_root_va_mask[side],
                &mut self.host_root_table_mask[side],
                &mut self.host_root_dirty[side],
                &mut self.host_root_consts.0[side],
            );
        }
        // By host object: a title pipeline released and another made at its
        // address is another host pipeline (the list keeps the old one).
        // Lock-free fast path (`25048` X-Ray): when this exact COM pointer is
        // already bound on `l` AND already recorded into `list.deferred.kept`
        // for this `reset_gen`, skip `HostPipeline::pso()`'s `RwLock::read()`,
        // timestamp query, and COM drop across all 8 `victory-list-*` threads.
        let pso_hint = p.pso_raw_hint();
        let rgen = list.reset_gen();
        if pso_hint == 0 || self.host_pipeline != pso_hint || self.bound_psos_gen != rgen {
            let Some(pso) = p.pso() else {
                return false;
            };
            let pso_raw = pso.as_raw() as usize;
            if self.host_pipeline != pso_raw {
                list.set_pipeline_state(p, &pso);
                self.host_pipeline = pso_raw;
                if p.mesh {
                    list.mesh_bound();
                }
                // The title may release the pipeline before it submits the list.
                if self.bound_psos_gen != rgen {
                    self.bound_psos.clear();
                    self.bound_psos_gen = rgen;
                }
                if self.bound_psos.insert(pso_raw)
                    || crate::cardmeter::pipelines()
                    || crate::host::markers::enabled()
                {
                    list.bind_pipeline(&p.name, &pso, &p.root);
                }
            } else if self.bound_psos_gen != rgen {
                self.bound_psos.clear();
                self.bound_psos_gen = rgen;
                self.bound_psos.insert(pso_raw);
                list.bind_pipeline(&p.name, &pso, &p.root);
            }
            drop(pso);
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("bind.heaps_root_pso", &mut mark);
        if let Some(t) = prof_t.as_mut() {
            DRAW_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            *t = std::time::Instant::now();
        }
        let mut bind_batch_ctx: Option<crate::descriptor::host::TableBatchContext> = None;
        let unified_made = if !compute && bind_unified() && let Some(unified) = &p.unified_tables {
            STORES.set(unified.stores);
            IMAGE_STORES.set(unified.image_stores);
            let made = self.tables_with_written(
                list,
                &unified.plan,
                &unified.written_uavs,
                false,
                unified.needs_table_strides,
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
            Some(made)
        } else {
            None
        };
        for stage in &p.stages {
            let t = stage.translated();
            if t.stores && crate::picked::on() && crate::picked::picks(&stage.shader, &t.picks) {
                crate::picked::runs_in(list);
            }
            let stage_made;
            let made: &[(u8, u32)] = match &unified_made {
                Some(shared) => shared,
                None => {
                    STORES.set(t.stores);
                    IMAGE_STORES.set(t.image_stores);
                    stage_made = self.tables_with_written(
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
                    if stage_made.iter().any(|m| m.1 == u32::MAX) {
                        TABLE_SLOT_DROPS.fetch_add(1, Ordering::Relaxed);
                        once!("a draw whose descriptor table found no free slots is dropped");
                        return false;
                    }
                    &stage_made
                }
            };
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
            // Resolve promoted static descriptor-table bindings BEFORE setting
            // `stage.user_data` so `USER_PROMOTED_SRV_SHIFTS` carries the exact
            // packed 2-bit alignment shifts in one `Set*Root32BitConstants` call.
            let promoted_shifts = if stage.has_promoted {
                let Some(shifts) = self.bind_promoted_stage(list, stage, t, compute, writes) else {
                    return false;
                };
                shifts
            } else {
                0
            };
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
                        values[u.index as usize] = self.host_word(
                            compute,
                            kind,
                            u.slot,
                            u.dword,
                            memory.as_ref(),
                            promoted_shifts,
                        );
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
                let side = usize::from(compute);
                let len = dwords as usize;
                let slots = &mut self.host_root_consts.0[side];
                let hit = len <= 64
                    && slots.iter().any(|s| {
                        s.len == dwords && s.param == param && s.vals[..len] == *values
                    });
                if !hit {
                    if len <= 64 {
                        let dst = if slots[0].len == 0 || slots[0].param == param {
                            &mut slots[0]
                        } else if slots[1].len == 0 || slots[1].param == param {
                            &mut slots[1]
                        } else {
                            &mut slots[0]
                        };
                        dst.param = param;
                        dst.len = dwords;
                        dst.vals[..len].copy_from_slice(values);
                    } else {
                        for s in slots.iter_mut() {
                            if s.param == param {
                                s.len = 0;
                            }
                        }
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
            }
            if let Some(rt) = r_t.as_mut() {
                ROOTS_PROF[1].fetch_add(rt.elapsed().as_nanos() as u64, Ordering::Relaxed);
                *rt = std::time::Instant::now();
            }
            let mut hb_ns = 0u64;
            let bounded_rsrv = crate::pipeline::host::bounded_root_srvs();
            let cached_view_heap = (bounded_rsrv && !stage.root_srvs.is_empty())
                .then(|| self.current_view_heap())
                .flatten();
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
                        // TLAS GPU VA. `hwrt::tlas_gpu_va` is pure lookup + keep
                        // (no GPU commands), so texture barrier batching stays
                        // intact and repeat binds hit `self.last_tlas`.
                        let console_va = t
                            .host
                            .tlas_srvs
                            .iter()
                            .find(|&&(s, _, _)| s == slot)
                            .map(|&(_, table_slot, table_dword)| {
                                self.view_address(compute, table_slot, table_dword)
                            })
                            .unwrap_or(0);
                        let tlas_idx = usize::from(slot - victory_shader::emit::SLOT_TLAS_BASE);
                        let tlas_epoch = crate::hwrt::tlas_map_epoch();
                        let gpu = if let Some(&(cva, ep, cached_gpu)) = self.last_tlas.get(tlas_idx)
                            && ep == tlas_epoch
                            && cva == console_va
                            && cached_gpu != 0
                        {
                            cached_gpu
                        } else {
                            let gpu = crate::hwrt::tlas_gpu_va(list, console_va);
                            if let Some(entry) = self.last_tlas.get_mut(tlas_idx) {
                                *entry = (console_va, tlas_epoch, gpu);
                            }
                            gpu
                        };
                        if gpu != 0 {
                            self.set_root_srv(l, compute, param, gpu);
                        } else {
                            once!(slot, "a hardware-RT shader requested a TLAS without an active DXR manager");
                        }
                        continue;
                    }
                    let tabled = srv && bounded_rsrv;
                    let Some(&Root::View(address)) = self.roots_ref(compute).get(usize::from(slot))
                    else {
                        once!(slot, "a shader reads a root view the title did not set");
                        // A table left unset is undefined: a null view.
                        if tabled && !self.root_srv_table_with(list, cached_view_heap, None, slot, param, compute, false) {
                            return false;
                        }
                        continue;
                    };
                    if tabled {
                        if !self.root_srv_table_with(list, cached_view_heap, Some(address), slot, param, compute, biased) {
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
                            0,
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
                list.invalidate_card_const_range(s.gpu(a), len);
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
                    list.invalidate_card_const_range(s.gpu(a), len);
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
    #[allow(clippy::too_many_arguments)]
    fn root_srv_table_with(
        &mut self,
        list: &HostList,
        view_heap: Option<(&'static crate::descriptor::Heap, &'static crate::descriptor::host::HostHeap)>,
        address: Option<u64>,
        root_slot: u8,
        param: u32,
        compute: bool,
        biased: bool,
    ) -> bool {
        let Some((heap, host)) = view_heap.or_else(|| self.current_view_heap()) else {
            once!("a root SRV without a bound view heap: the draw is dropped");
            return false;
        };
        // A view that begins early is another view than one that does not
        // (title addresses stay below bit 63).
        let heap_ptr = std::ptr::from_ref(heap) as usize;
        let addr_key = address.unwrap_or(0) | u64::from(biased) << 63;
        let key = (heap_ptr, addr_key);
        if crate::descriptor::host::shared_root_srv_enabled() {
            let cur = list.write_epoch();
            let fast_idx = usize::from(root_slot & 31);
            let fast_table = if compute {
                &self.shared_root_fast_cmp
            } else {
                &self.shared_root_fast_gfx
            };
            let (fh, fa, fe, fgpu) = fast_table[fast_idx];
            if fh == heap_ptr && fa == addr_key && fe == cur && fgpu != 0 {
                self.set_root_table(
                    &list.list,
                    compute,
                    param,
                    D3D12_GPU_DESCRIPTOR_HANDLE { ptr: fgpu },
                );
                return true;
            }
            if let Some(&(slot, ready_epoch)) = self.shared_root_ready.get(&key)
                && ready_epoch == cur
            {
                let handle = host.gpu_handle(slot);
                let fast_mut = if compute {
                    &mut self.shared_root_fast_cmp
                } else {
                    &mut self.shared_root_fast_gfx
                };
                fast_mut[fast_idx] = (heap_ptr, addr_key, cur, handle.ptr);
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
                let fast_mut = if compute {
                    &mut self.shared_root_fast_cmp
                } else {
                    &mut self.shared_root_fast_gfx
                };
                fast_mut[fast_idx] = (heap_ptr, addr_key, cur, handle.ptr);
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
        only_slots: Option<&[u32]>,
        drain_ahead: bool,
        pending_resources: Option<&[This]>,
        mut sync: Option<&mut BakeSync>,
    ) {
        static RESCUED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
        let drained = if drain_ahead {
            if let Some(res) = pending_resources {
                crate::texture::ahead::wait_pending(res)
            } else {
                crate::texture::ahead::drain()
            }
        } else {
            0
        };
        let mut settled = false;
        let mut flipped = 0usize;
        for _ in 0..4 {
            let need_settle = host.needs_gpu_settle_for_bake_slots(only_slots);
            if need_settle {
                settled = true;
                crate::host::settle_for_fence();
            }
            flipped += host.texture_views_remade();
            flipped += host.texture_slots_flip();
            if !need_settle || !host.needs_gpu_settle_for_bake_slots(only_slots) {
                break;
            }
        }
        let pending = host.take_pending_list_flips_for_slots(only_slots);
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
    /// Checks whether every bake source slot in `sources` is already mirrored
    /// in `host` (no global descriptor rewrite needed) and absent from the
    /// background `ahead` queue, so any `other_bytes` refreshes can be recorded
    /// directly onto the bake's own command list right before the draw without
    /// acquiring `BAKE_UPLOAD` or stalling the GPU queue.
    fn bake_sources_inline_ready(
        &self,
        sources: &[u32],
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
    ) -> bool {
        if host.needs_gpu_settle_for_bake_slots(Some(sources)) {
            return false;
        }
        for &index in sources {
            let Some(handle) = heap.handle(index) else { continue };
            let Some((view, _)) = host.prepare_bake_slot(index, handle) else { continue };
            if !host.texture_slot_made_from(index, handle) {
                return false;
            }
            let placed = crate::descriptor::host::placed_texture(&view);
            if let Some(&View::Shader(resource, _)) = placed.as_ref().or(Some(&view))
                && crate::texture::ahead::pending(resource as This)
            {
                return false;
            }
        }
        true
    }

    /// Brings `sources` up to date for a decoration bake. When `sync` is
    /// `None` (inline fast path on the draw's own `list`), returns `Err(())`
    /// immediately if a concurrent rewrite changed any slot to `!shown` so the
    /// caller falls back to the synchronous `bake_list` path without races.
    fn bring_bake_sources_for(
        &self,
        list: &HostList,
        sources: &[u32],
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
        mut sync: Option<&mut BakeSync>,
    ) -> Result<[u64; BAKE_SOURCE_COUNTS], ()> {
        let mut n = [0u64; BAKE_SOURCE_COUNTS];
        n[0] = 1;
        for &index in sources {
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
            if !shown && sync.is_none() {
                return Err(());
            }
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
                if !shown
                    && let Some(sync) = sync.as_deref_mut()
                {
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
                    if let Some(sync) = sync.as_deref_mut() {
                        sync.publish.push((index, handle, key));
                    }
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
                if let Some(sync) = sync.as_deref_mut() {
                    sync.publish.push((index, handle, key));
                }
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
            if let Some(sync) = sync.as_deref_mut() {
                if let Some(copy) = crate::resource::host_copy(resource) {
                    sync.keep.push(copy);
                }
                if !shown {
                    sync.publish.push((index, handle, key));
                }
            }
        }
        Ok(n)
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
        if compute {
            return;
        }
        let (early_ms, bake_ms) = early_budgets();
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
            let scoped = bake_scoped_flush();
            let left = bake_ms.saturating_sub(BAKED_MS.load(Ordering::Relaxed));
            let run_pass = left > 0
                && (first
                    || {
                        let (writes, noted) = host.texture_news();
                        noted || BAKE_SERVED.load(Ordering::Relaxed) != writes + 1
                    });
            let sources = self.bake_sources(p, heap);
            if scoped && !run_pass {
                if sources.is_empty() {
                    return;
                }
                if self.bake_sources_inline_ready(&sources, heap, host) {
                    crate::texture::BAKING.set(true);
                    let inline_res = self.bring_bake_sources_for(list, &sources, heap, host, None);
                    crate::texture::BAKING.set(false);
                    if let Ok(n) = inline_res {
                        note_bake_sources(frame, n);
                        return;
                    }
                }
                // W4-A1 + W4-A2: Wait selectively only for `PENDING` bake sources
                // (never draining unrelated world uploads), flip landed slots, and
                // upload eligible unshown sources on the independent CopyQueue
                // (`VICTORY_BAKE_COPY_QUEUE`) without raising `BAKE_IN_FLIGHT`,
                // locking `self.submitted`, or draining the 3D queue (`WHY_SYNC`).
                let mut source_res: Vec<This> = Vec::with_capacity(sources.len());
                for &index in &sources {
                    if let Some(handle) = heap.handle(index)
                        && let Some((view, _)) = host.prepare_bake_slot(index, handle)
                        && let Some(&View::Shader(r, _)) =
                            crate::descriptor::host::placed_texture(&view).as_ref().or(Some(&view))
                    {
                        source_res.push(r as This);
                    }
                }
                if crate::texture::ahead::wait_pending(&source_res) > 0 {
                    host.texture_views_remade();
                    host.texture_slots_flip();
                }
                if !host.needs_gpu_settle_for_bake_slots(Some(&sources))
                    && !self.bake_sources_inline_ready(&sources, heap, host)
                {
                    let mut copy_meta: Vec<(u32, u64, u64)> = Vec::new();
                    let mut copy_req: Vec<(This, u32)> = Vec::new();
                    for &index in &sources {
                        let Some(handle) = heap.handle(index) else { continue };
                        let Some((view, key)) = host.prepare_bake_slot(index, handle) else { continue };
                        if host.texture_slot_made_from(index, handle) {
                            continue;
                        }
                        let placed = crate::descriptor::host::placed_texture(&view);
                        let resource = match placed.as_ref().or(Some(&view)) {
                            Some(&View::Shader(r, _)) => r as This,
                            _ => continue,
                        };
                        let mut first_mip = 0u32;
                        if let View::Placed(false, desc_words, desc) = &view {
                            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                            first_mip = crate::resource::first_mip(desc);
                            let len = crate::resource::placed_bytes_from(desc_words, first_mip).unwrap_or(1);
                            if crate::texture::mapped_bytes(address as *const u8, len as usize) == 0 {
                                continue;
                            }
                        }
                        if crate::resource::is_aliased(resource) {
                            continue;
                        }
                        let Some(texture) = crate::resource::host_resource(resource) else { continue };
                        if !crate::texture::title_written(texture) || crate::texture::host_wrote(resource as usize) {
                            continue;
                        }
                        copy_meta.push((index, handle, key));
                        copy_req.push((resource, first_mip));
                    }
                    if !copy_req.is_empty()
                        && let Some(done) = crate::texture::ahead::copy_bake_batch(&copy_req)
                    {
                        let mut published_any = false;
                        for (ok, (index, handle, key)) in done.into_iter().zip(copy_meta) {
                            if ok {
                                let _ = host.publish_uploaded_slot(index, handle, key);
                                published_any = true;
                            }
                        }
                        if published_any {
                            host.texture_views_remade();
                            host.texture_slots_flip();
                        }
                    }
                }
                if self.bake_sources_inline_ready(&sources, heap, host) {
                    crate::texture::BAKING.set(true);
                    let inline_res = self.bring_bake_sources_for(list, &sources, heap, host, None);
                    crate::texture::BAKING.set(false);
                    if let Ok(n) = inline_res {
                        note_bake_sources(frame, n);
                        return;
                    }
                }
            }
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
            let only_slots = (scoped && !run_pass).then_some(sources.as_slice());
            let mut scoped_pending_res: Vec<This> = Vec::new();
            let drain_ahead = !scoped
                || run_pass
                || {
                    let mut any = false;
                    for &index in &sources {
                        if let Some(h) = heap.handle(index)
                            && let Some((v, _)) = host.prepare_bake_slot(index, h)
                            && let Some(&View::Shader(r, _)) =
                                crate::descriptor::host::placed_texture(&v).as_ref().or(Some(&v))
                            && (crate::texture::ahead::pending(r as This) || !host.texture_slot_made_from(index, h))
                        {
                            scoped_pending_res.push(r as This);
                            any = true;
                        }
                    }
                    any
                };
            let pending_res_arg = (scoped && !run_pass).then_some(scoped_pending_res.as_slice());
            if let (Some(gpu), Some(BakeList(bake_list))) = (gpu, bake_slot.as_ref()) {
                let mut sync = BakeSync { publish: Vec::new(), keep: Vec::new() };
                crate::texture::BAKING.set(true);
                self.flush_for_bake(bake_list, host, only_slots, drain_ahead, pending_res_arg, Some(&mut sync));
                // After draining `ahead` and flipping deferred slots, most
                // driving decoration bakes (`~89%` in `10892`) now have every
                // source slot published (`showed_another_view=0`). Record any
                // remaining `other_bytes` uploads inline onto the bake draw's
                // own `list` to skip `execute_sync_internal`'s ~33 ms 3D-queue
                // drain stall.
                if scoped
                    && !run_pass
                    && !bake_list.has_recorded_work()
                    && sync.publish.is_empty()
                    && self.bake_sources_inline_ready(&sources, heap, host)
                {
                    let inline_res = self.bring_bake_sources_for(list, &sources, heap, host, None);
                    if let Ok(n) = inline_res {
                        crate::texture::BAKING.set(false);
                        note_bake_sources(frame, n);
                        BAKED_MS.fetch_add(began.elapsed().as_millis() as u64, Ordering::Relaxed);
                        return;
                    }
                }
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
                if let Ok(n) = self.bring_bake_sources_for(bake_list, &sources, heap, host, Some(&mut sync)) {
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
            self.flush_for_bake(list, host, only_slots, drain_ahead, pending_res_arg, None);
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


/// Reconciles the 4-tuple recording epoch
/// `(reset_gen, write_epoch, tex_write_epoch, tlas_epoch)` for one binding side
/// (`graphics` or `compute`):
/// - `reset_gen` change: new recording -> clears all cached root descriptors,
///   tables, dirty bits, and root constants.
/// - `write_epoch` or `tex_write_epoch` change: selectively marks only
///   `static_data_params` dirty (`DATA_STATIC_WHILE_SET_AT_EXECUTE` CBV/SRV).
/// - `tlas_epoch` change: selectively marks only `rtas_params` dirty (TLAS SRVs).
///   `DATA_VOLATILE` root descriptors stay cached without redundant re-binds.
#[allow(clippy::too_many_arguments)]
fn reconcile_root_epochs(
    prev: &mut (u64, u64, u32, u32),
    cur: (u64, u64, u32, u32),
    static_data_params: u64,
    rtas_params: u64,
    va_mask: &mut u64,
    table_mask: &mut u64,
    dirty: &mut u64,
    consts: &mut [RootConstSlot; 2],
) {
    if prev.0 != cur.0 {
        *va_mask = 0;
        *table_mask = 0;
        *dirty = 0;
        consts[0].len = 0;
        consts[1].len = 0;
    } else {
        if prev.1 != cur.1 || prev.2 != cur.2 {
            *dirty |= static_data_params;
        }
        if prev.3 != cur.3 {
            *dirty |= rtas_params;
        }
    }
    *prev = cur;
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
        // `#2095` (`P0-3`): same-shadow UAV writes (skinning/transform buffers)
        // must advance `root_bind_epoch` so `DATA_STATIC_WHILE_SET_AT_EXECUTE`
        // root CBVs re-bind cleanly on the next draw without churning `write_epoch`.
        list.bump_root_bind_epoch();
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
            list.bump_root_bind_epoch();
            self.batch = None;
        }
        if p.is_none_or(|p| p.stages.iter().any(|stage| stage.translated().image_stores)) {
            list.invalidate_all_twins();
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

    /// A `ClearUnorderedAccessView*` was recorded since the last full wait.
    pub(crate) fn cleared_uav(&mut self) {
        self.quiet = false;
        self.gfx_dirty = true;
        self.uav_cleared = true;
        self.uav_synced.clear();
    }

    /// Whether a full wait recorded now in `list` has anything to wait for,
    /// returning `Some((gfx_dirty, uav_cleared))` when a barrier is needed or
    /// `None` when quiet/skipped (`quiet_waits`).
    pub(crate) fn wait_needed_scope(&mut self, list: &HostList) -> Option<(bool, bool)> {
        const QUIET_USE: usize = usize::MAX - 0x79;
        let rgen = list.reset_gen();
        if self.quiet_list_gen != rgen {
            self.quiet_list_gen = rgen;
            if list.first_use(QUIET_USE) {
                self.quiet = false;
                self.gfx_dirty = true;
                self.uav_cleared = true;
                self.uav_synced.clear();
            }
        }
        let needed = !self.quiet;
        let scope = (self.gfx_dirty, self.uav_cleared);
        self.quiet = true;
        self.gfx_dirty = false;
        self.uav_cleared = false;
        self.uav_synced.clear();
        #[cfg(feature = "diagnostics")]
        if !needed {
            crate::copystat::add(crate::copystat::C::WaitsQuiet, 1);
        }
        (needed || !quiet_waits()).then_some(scope)
    }

    /// Whether a full wait recorded now in `list` has anything to wait for,
    /// or is kept anyway ([`quiet_waits`]).
    pub(crate) fn wait_needed(&mut self, list: &HostList) -> bool {
        self.wait_needed_scope(list).is_some()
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
        let sync_before = if !list.is_compute && self.gfx_dirty {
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
        if kind != DISPATCH && kind != crate::indirect::SPLIT_DISPATCH_KIND {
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
        let mut args_cache = std::mem::take(&mut self.indirect_args_cache);
        let ok = self.execute_indirect_inner(list, &mut args_cache, (kind, stride, max), arguments, count);
        self.indirect_args_cache = args_cache;
        ok
    }

    fn execute_indirect_inner(
        &mut self,
        list: &HostList,
        args_cache: &mut IndirectArgsCache,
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
        if kind == DISPATCH && is_hair_resolve_cs(p) {
            self.note_hair_tables();
        }
        if kind != DISPATCH
            && is_distant_window_emissive_stages(
                p.stages.iter().map(|s| (s.shader.stage, s.shader.hash.as_str())),
            )
            && distant_window_emissive_barrier_on()
        {
            emit_distant_window_emissive_barrier(list);
            self.window = None;
            self.uav_synced.clear();
        }
        // The copies and clamp passes below are recorded past no mesh
        // pipeline (`crate::mesh_rest`; an execution's own one is bound
        // again by its bind).
        if !list.is_compute {
            list.leave_mesh();
        }
        let len = u64::from(stride) * u64::from(max.max(1));
        let Some((args, counter_res)) = args_cache.find_any_pair((arguments, len), count.map(|at| (at, 4))) else {
            why("arguments outside title buffers");
            return false;
        };
        let counter = match (count, counter_res) {
            (Some(at), Some(Ok(s))) => Some((s, at)),
            (Some(_), _) => {
                why("count outside title buffers");
                return false;
            }
            (None, _) => None,
        };
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("ei.lookup", &mut mark);
        if let Some(t) = ei_t.as_mut() {
            ei_lookup_ns = t.elapsed().as_nanos() as u64;
            DRAW_PROF[0].fetch_add(ei_lookup_ns, Ordering::Relaxed);
            *t = std::time::Instant::now();
        }
        // Wide indirect `Dispatch` without a GPU count buffer (`stride == 12`)
        // uses the 6-segment `USER_GROUP_BASE` split signature (`P0-R3.2-2`)
        // ONLY when the host adapter cannot execute wide indirect dispatches
        // natively (`widest <= 65,535`, i.e. non-AMD/NVIDIA or `VICTORY_INDIRECT_WIDE=0`).
        // Wide cards (RTX / RDNA) execute up to `WIDEST = 1 << 20` in a single
        // standard `DISPATCH`, avoiding 6× `CONSTANT` indirect root-constant updates.
        let split_dispatch = (kind == DISPATCH
            && counter.is_none()
            && stride == 12
            && crate::indirect::split_indirect_dispatch())
            .then(|| {
                let (param, word) = compute_word(p, victory_shader::emit::USER_GROUP_BASE)?;
                p.split_dispatch_signature(param, word)
            })
            .flatten();
        let clamp_kind = if split_dispatch.is_some() {
            crate::indirect::SPLIT_DISPATCH_KIND
        } else {
            kind
        };
        let signature: &ID3D12CommandSignature = match split_dispatch {
            Some(sig) => sig,
            None => {
                let Some(sig) = matches!(kind, DRAW | INDEXED | DISPATCH | MESH)
                    .then(|| host_signature(kind, stride))
                    .flatten()
                else {
                    why("no host signature");
                    return false;
                };
                sig
            }
        };
        // One record without a count: clamped in a batch (`batches`).
        let batch = if batches() > 0 && max == 1 && count.is_none() {
            refresh_cached_in(&mut self.indirect_refresh_cache, list, &args, arguments, len);
            self.batched(list, &args, (arguments, len), clamp_kind)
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
                refresh_cached_in(
                    &mut self.indirect_refresh_cache,
                    list,
                    &args,
                    arguments,
                    len.max(u64::from(step) * u64::from(records)),
                );
                if let Some((s, at)) = &counter {
                    refresh_cached_in(&mut self.indirect_refresh_cache, list, s, *at, 4);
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
                    } else if list.is_compute {
                        (0, D3D12_BARRIER_SYNC_COMPUTE_SHADING | D3D12_BARRIER_SYNC_COPY)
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
                            (clamp_kind, step, records),
                            &unsynced[..n],
                            sync_before,
                        )
                    }
                } else {
                    let wait = self.wait_needed(list);
                    if windowed && records > 1 {
                        crate::indirect::bound_ahead(list, (&args.buffer, offset), (kind, step, records), wait)
                    } else {
                        crate::indirect::bound(list, (&args.buffer, offset), count_arg, (clamp_kind, step, records), wait)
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
        let exec_max = if let Some(sig) = split_dispatch {
            // `split_dispatch_sig` is owned by `HostPipeline` (not `'static`);
            // keep it alive on `list` until GPU completion in case the title
            // releases the pipeline while this command list is in flight.
            list.keep(sig);
            max.saturating_mul(crate::indirect::DISPATCH_SPLIT_SEGMENTS as u32)
        } else {
            max
        };
        // SAFETY: an open list with everything set; the scratch buffer and
        // host copies are kept alive by the list, and the signature is cached.
        unsafe {
            list.list.ExecuteIndirect(
                signature,
                exec_max,
                &bounded,
                at,
                counter.as_ref().map(|(s, _)| &s.buffer),
                counter.as_ref().map_or(0, |(s, at)| s.offset(*at)),
            )
        };
        if split_dispatch.is_some() {
            // `D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT` overwrote `USER_GROUP_BASE`
            // on the GPU; invalidate cached compute root constants so the next
            // dispatch re-uploads its user-data constants cleanly.
            self.invalidate_compute_root_consts();
        }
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
        list.ran_indirect(p.pso_raw_hint(), &p.name, kind, max, &self.user);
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
            if p.stages.iter().any(|s| s.translated().image_stores) {
                list.invalidate_all_twins();
            }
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

/// Pixel shader hash for `distant_window_emissive_ps`, which reads indirect
/// arguments and instance buffers populated by a prior compute pass.
pub(crate) const DISTANT_WINDOW_EMISSIVE_PS_HASH: &str = "a09dcf112c9345a7";

/// Whether `p` is one of the `hair_resolve_cs` compute pipelines whose root
/// slot 0 table identifies the two hair colour tables.
#[inline]
pub(super) fn is_hair_resolve_cs(p: &HostPipeline) -> bool {
    p.compute
        && p.stages
            .first()
            .is_some_and(|s| crate::hairtables::resolves(&s.shader.hash))
}

/// Whether a pipeline's `(stage, hash)` pairs contain `distant_window_emissive_ps`.
pub(crate) fn is_distant_window_emissive_stages<'a>(
    stages: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> bool {
    stages.into_iter().any(|(stage, hash)| {
        stage == "pixel" && hash.eq_ignore_ascii_case(DISTANT_WINDOW_EMISSIVE_PS_HASH)
    })
}

/// Whether the compute-to-indirect-draw barrier for `distant_window_emissive_ps`
/// is enabled (`VICTORY_WINDOW_MASK_BARRIER=0` disables).
#[inline]
fn distant_window_emissive_barrier_on() -> bool {
    crate::toggled!("VICTORY_WINDOW_MASK_BARRIER")
}

/// Builds the Enhanced `D3D12_GLOBAL_BARRIER` synchronizing compute UAV writes
/// ahead of `distant_window_emissive_ps` indirect draws (`COMPUTE_SHADING/UAV ->
/// DRAW|EXECUTE_INDIRECT / INDIRECT_ARGUMENT|SRV`).
pub(crate) fn distant_window_emissive_global_barrier() -> D3D12_GLOBAL_BARRIER {
    D3D12_GLOBAL_BARRIER {
        SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
        SyncAfter: D3D12_BARRIER_SYNC_DRAW | D3D12_BARRIER_SYNC_EXECUTE_INDIRECT,
        AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
        AccessAfter: D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT | D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
    }
}

/// Emits the `distant_window_emissive_ps` Enhanced Global Barrier (or a legacy
/// global UAV barrier when `ID3D12GraphicsCommandList7` is unavailable).
fn emit_distant_window_emissive_barrier(list: &HostList) {
    if let Some(list7) = list.enhanced_list7() {
        let global = distant_window_emissive_global_barrier();
        let group = D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_GLOBAL,
            NumBarriers: 1,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pGlobalBarriers: &raw const global,
            },
        };
        list.record_op(crate::host::list_ops::OP_BARRIER, 1, 0);
        // SAFETY: `list7` is an open graphics command list and `global` lives across `Barrier`.
        unsafe { list7.Barrier(&[group]) };
        if crate::barstat::on() {
            crate::barstat::enhanced(1, 0, 0);
            crate::barstat::note_enhanced_global_sync(false, false);
        }
    } else {
        let mut barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            ..Default::default()
        };
        // SAFETY: global UAV barrier with null `pResource` on an open command list.
        unsafe {
            barrier.Anonymous.UAV = std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                pResource: std::mem::ManuallyDrop::new(None),
            });
            crate::barstat::rb(&list.list, &[barrier]);
        }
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
#[path = "../tests/unit/draw/thread_tests.rs"]
mod thread_tests;

#[cfg(test)]
#[path = "../tests/unit/draw.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/unit/draw/scissor_clamp_tests.rs"]
mod scissor_clamp_tests;

#[cfg(test)]
#[path = "../tests/unit/draw/record_hash_tests.rs"]
mod record_hash_tests;

#[cfg(test)]
#[path = "../tests/unit/draw/zero_alloc_tests.rs"]
mod zero_alloc_tests;
