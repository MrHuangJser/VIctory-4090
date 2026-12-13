//! GPU-side `WriteBufferImmediate` breadcrumb ring (`VICTORY_WBI_TRACE=1`,
//! diagnostics builds). Writes 32-bit sequence markers directly into a
//! persistently mapped readback buffer via `MARKER_IN`/`MARKER_OUT` so even
//! when DRED breadcrumbs come back empty on silent `0x887A0005` removals, we
//! see the exact active command list and operation that began without finishing.

use std::collections::{BTreeSet, HashSet};
use std::fmt::Write as _;
use crate::sync_util::lock_recover;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::System::Threading::CreateEventW;
use windows::core::Interface;

/// Whether lightweight GPU-side `WriteBufferImmediate` breadcrumb tracing is on
/// (`VICTORY_WBI_TRACE=1`, diagnostics builds).
pub(crate) fn wbi_trace_on() -> bool {
    crate::asked_for!("VICTORY_WBI_TRACE")
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum WbiSync {
    Off,
    Submit,
    List,
}

pub(super) fn wbi_sync_mode() -> WbiSync {
    static MODE: OnceLock<WbiSync> = OnceLock::new();
    *MODE.get_or_init(|| {
        if !wbi_trace_on() {
            return WbiSync::Off;
        }
        match std::env::var("VICTORY_WBI_SYNC").ok().as_deref().map(str::trim) {
            Some("1") | Some("list") => WbiSync::List,
            Some("submit") | Some("2") => WbiSync::Submit,
            _ => WbiSync::Off,
        }
    })
}

pub(super) fn wbi_sync_on() -> bool {
    wbi_sync_mode() != WbiSync::Off
}

pub(super) fn wbi_sync_list() -> bool {
    wbi_sync_mode() == WbiSync::List
}


const OP_RING: usize = 262_144;
const LIST_RING: usize = 16_384;
const EXEC_RING: usize = 8_192;
const STAGE_RING: usize = 128;
const OP_MASK: usize = OP_RING - 1;
const LIST_MASK: usize = LIST_RING - 1;
const EXEC_MASK: usize = EXEC_RING - 1;
const STAGE_MASK: usize = STAGE_RING - 1;
pub(super) const COPY_CHANNELS: usize = 4;
const COPY_RING: usize = 16;
const COPY_CHANNEL_NAMES: [&str; COPY_CHANNELS] = [
    "relay_copy",
    "tex_ahead_0",
    "tex_ahead_1",
    "upq_copy",
];

#[derive(Clone, Default)]
pub(super) struct StageEntry {
    pub(super) seq: u64,
    pub(super) us: u64,
    pub(super) tid: u32,
    pub(super) stage: &'static str,
    pub(super) detail: String,
    pub(super) ok: bool,
}

struct SyncEvent(HANDLE);

// SAFETY: Win32 event handle is only waited on while holding its `Mutex`.
unsafe impl Send for SyncEvent {}

struct WbiTracker {
    buffer: ID3D12Resource,
    gpu_va: u64,
    ptr: *const u32,
    copy_src: ID3D12Resource,
    copy_src_ptr: *mut u32,
    next_op: AtomicU32,
    next_list: AtomicU32,
    ops: Mutex<Vec<(u32, u32, String)>>,
    lists: Mutex<Vec<(u32, String)>>,
    next_exec: AtomicU64,
    last_completed_exec: AtomicU64,
    execs: Mutex<Vec<(u64, u64, u32, String)>>,
    next_stage: AtomicU64,
    stages: Mutex<Vec<StageEntry>>,
    copy_next: [AtomicU32; COPY_CHANNELS],
    copy_labels: [Mutex<(u32, String)>; COPY_CHANNELS],
    flush_fence: ID3D12Fence,
    flush_event: Mutex<SyncEvent>,
    fault_isolated: AtomicBool,
}

// SAFETY: `ID3D12Resource` is free-threaded, the readback and upload
// buffers stay mapped in static storage for the process lifetime, and ring
// vectors/labels are protected by `Mutex`.
unsafe impl Send for WbiTracker {}
// SAFETY: as above.
unsafe impl Sync for WbiTracker {}

impl WbiTracker {
    fn new(device: &ID3D12Device) -> Option<Self> {
        let mut opts3 = D3D12_FEATURE_DATA_D3D12_OPTIONS3::default();
        // SAFETY: valid `CheckFeatureSupport` struct for `D3D12_FEATURE_D3D12_OPTIONS3`.
        let supported = unsafe {
            device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS3,
                std::ptr::from_mut(&mut opts3).cast(),
                std::mem::size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS3>() as u32,
            )
        }
        .is_ok()
            && opts3
                .WriteBufferImmediateSupportFlags
                .contains(D3D12_COMMAND_LIST_SUPPORT_FLAG_DIRECT);
        if !supported {
            tracing::warn!("GPU WriteBufferImmediate not supported on DIRECT lists; VICTORY_WBI_TRACE disabled");
            return None;
        }
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: 256,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut res: Option<ID3D12Resource> = None;
        // SAFETY: plain committed readback buffer creation in `COPY_DEST`.
        unsafe {
            device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut res,
                )
                .ok()?;
        }
        let buffer = res?;
        let mut raw_ptr = std::ptr::null_mut();
        // SAFETY: persistently maps the committed readback buffer for post-fault CPU reads.
        unsafe {
            buffer.Map(0, None, Some(&mut raw_ptr)).ok()?;
        }
        if raw_ptr.is_null() {
            return None;
        }
        let up_heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        let mut up_res: Option<ID3D12Resource> = None;
        // SAFETY: plain committed 256-byte upload buffer for COPY-queue sequence markers.
        unsafe {
            device
                .CreateCommittedResource(
                    &up_heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut up_res,
                )
                .ok()?;
        }
        let copy_src = up_res?;
        let mut copy_raw = std::ptr::null_mut();
        // SAFETY: persistently maps the 256-byte upload ring buffer for COPY-queue markers.
        unsafe {
            copy_src.Map(0, None, Some(&mut copy_raw)).ok()?;
        }
        if copy_raw.is_null() {
            return None;
        }
        // SAFETY: live committed buffer resource.
        let gpu_va = unsafe { buffer.GetGPUVirtualAddress() };
        // SAFETY: plain fence + Win32 event creation for per-list WBI flushes/waits.
        let flush_fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()? };
        // SAFETY: plain auto-reset Win32 event owned for process lifetime.
        let flush_event = unsafe { CreateEventW(None, false, false, None).ok()? };
        tracing::info!(
            gpu_va = format_args!("{gpu_va:#x}"),
            sync = ?wbi_sync_mode(),
            op_ring = OP_RING,
            list_ring = LIST_RING,
            exec_ring = EXEC_RING,
            "GPU WriteBufferImmediate crash tracing enabled (VICTORY_WBI_TRACE=1)"
        );
        Some(Self {
            buffer,
            gpu_va,
            ptr: raw_ptr.cast::<u32>(),
            copy_src,
            copy_src_ptr: copy_raw.cast::<u32>(),
            next_op: AtomicU32::new(1),
            next_list: AtomicU32::new(1),
            ops: Mutex::new(vec![(0, 0, String::new()); OP_RING]),
            lists: Mutex::new(vec![(0, String::new()); LIST_RING]),
            next_exec: AtomicU64::new(1),
            last_completed_exec: AtomicU64::new(0),
            execs: Mutex::new(vec![(0, 0, 0, String::new()); EXEC_RING]),
            next_stage: AtomicU64::new(1),
            stages: Mutex::new(vec![StageEntry::default(); STAGE_RING]),
            copy_next: [const { AtomicU32::new(1) }; COPY_CHANNELS],
            copy_labels: std::array::from_fn(|_| Mutex::new((0, String::new()))),
            flush_fence,
            flush_event: Mutex::new(SyncEvent(flush_event)),
            fault_isolated: AtomicBool::new(false),
        })
    }
}

static TRACKER: OnceLock<Option<WbiTracker>> = OnceLock::new();

fn tracker() -> Option<&'static WbiTracker> {
    if !wbi_trace_on() {
        return None;
    }
    TRACKER
        .get_or_init(|| super::host().and_then(|h| WbiTracker::new(&h.device)))
        .as_ref()
}

fn alloc_non_zero(counter: &AtomicU32) -> u32 {
    loop {
        let seq = counter.fetch_add(1, Ordering::Relaxed);
        if seq != 0 {
            return seq;
        }
    }
}

fn emit_wbi(
    list: &ID3D12GraphicsCommandList,
    dest: u64,
    value: u32,
    mode: D3D12_WRITEBUFFERIMMEDIATE_MODE,
) {
    let Ok(list2) = list.cast::<ID3D12GraphicsCommandList2>() else {
        return;
    };
    let param = D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
        Dest: dest,
        Value: value,
    };
    // SAFETY: `list2` is an open DIRECT command list and `dest` targets our
    // permanently live readback buffer in `D3D12_RESOURCE_STATE_COPY_DEST`.
    unsafe {
        list2.WriteBufferImmediate(1, &param, Some(&mode));
    }
}

pub(super) fn alloc_and_begin_list(list: &ID3D12GraphicsCommandList) -> u32 {
    let Some(t) = tracker() else {
        return 0;
    };
    let seq = alloc_non_zero(&t.next_list);
    emit_wbi(list, t.gpu_va + 8, seq, D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_IN);
    seq
}

pub(super) fn record_list_end(
    list: &ID3D12GraphicsCommandList,
    list_seq: u32,
    pipelines: &BTreeSet<String>,
    fallback: impl FnOnce() -> String,
) {
    if list_seq == 0 {
        return;
    }
    let Some(t) = tracker() else {
        return;
    };
    let mut summary = String::new();
    for (i, name) in pipelines.iter().take(64).enumerate() {
        if i > 0 {
            summary.push_str(", ");
        }
        summary.push_str(name);
    }
    if pipelines.len() > 64 {
        let _ = write!(summary, " (+{} more)", pipelines.len() - 64);
    }
    if summary.is_empty() {
        summary = fallback();
    }
    {
        let mut ring = lock_recover(&t.lists);
        ring[(list_seq as usize) & LIST_MASK] = (list_seq, summary);
    }
    emit_wbi(list, t.gpu_va + 12, list_seq, D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_OUT);
}

pub(super) fn begin_op(
    list: &ID3D12GraphicsCommandList,
    list_seq: u32,
    label: impl FnOnce() -> String,
) -> u32 {
    if list_seq == 0 {
        return 0;
    }
    let Some(t) = tracker() else {
        return 0;
    };
    let op_seq = alloc_non_zero(&t.next_op);
    let text = label();
    {
        let mut ring = lock_recover(&t.ops);
        ring[(op_seq as usize) & OP_MASK] = (op_seq, list_seq, text);
    }
    emit_wbi(list, t.gpu_va, op_seq, D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_IN);
    op_seq
}

pub(super) fn end_op(list: &ID3D12GraphicsCommandList, op_seq: u32) {
    if op_seq == 0 {
        return;
    }
    let Some(t) = tracker() else {
        return;
    };
    emit_wbi(list, t.gpu_va + 4, op_seq, D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_OUT);
}

pub(super) fn begin_standalone(
    list: &ID3D12GraphicsCommandList,
    label: impl FnOnce() -> String,
) -> (u32, u32) {
    if !wbi_trace_on() {
        return (0, 0);
    }
    let list_seq = alloc_and_begin_list(list);
    if list_seq == 0 {
        return (0, 0);
    }
    let op_seq = begin_op(list, list_seq, label);
    (list_seq, op_seq)
}

pub(super) fn end_standalone(
    list: &ID3D12GraphicsCommandList,
    tokens: (u32, u32),
    summary: &str,
) {
    if tokens.0 == 0 {
        return;
    }
    end_op(list, tokens.1);
    let Some(t) = tracker() else {
        return;
    };
    {
        let mut ring = lock_recover(&t.lists);
        ring[(tokens.0 as usize) & LIST_MASK] = (tokens.0, summary.to_owned());
    }
    emit_wbi(list, t.gpu_va + 12, tokens.0, D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_OUT);
}

pub(super) fn copy_begin(
    ch: usize,
    list: &ID3D12GraphicsCommandList,
    label: impl FnOnce() -> String,
) -> u32 {
    if ch >= COPY_CHANNELS || !wbi_trace_on() {
        return 0;
    }
    let Some(t) = tracker() else {
        return 0;
    };
    let seq = alloc_non_zero(&t.copy_next[ch]);
    let text = label();
    {
        let mut slot_label = lock_recover(&t.copy_labels[ch]);
        *slot_label = (seq, text);
    }
    let ring_idx = (seq as usize) & (COPY_RING - 1);
    let word_off = ch * COPY_RING + ring_idx;
    let src_off = (word_off * 4) as u64;
    let dst_off = 16 + (ch as u64) * 8;
    // SAFETY: `copy_src_ptr` points to the 256-byte persistently mapped upload
    // buffer (`COPY_CHANNELS * COPY_RING * 4 == 256`); `list` is an open COPY
    // command list and `t.buffer` is permanently live in `COPY_DEST`.
    unsafe {
        t.copy_src_ptr.add(word_off).write_volatile(seq);
        list.CopyBufferRegion(&t.buffer, dst_off, &t.copy_src, src_off, 4);
    }
    seq
}

pub(super) fn copy_end(ch: usize, list: &ID3D12GraphicsCommandList, seq: u32) {
    if seq == 0 || ch >= COPY_CHANNELS {
        return;
    }
    let Some(t) = tracker() else {
        return;
    };
    let ring_idx = (seq as usize) & (COPY_RING - 1);
    let src_off = ((ch * COPY_RING + ring_idx) * 4) as u64;
    let dst_off = 20 + (ch as u64) * 8;
    // SAFETY: `list` is an open COPY command list and both buffers are
    // permanently live (`t.buffer` in `COPY_DEST`, `t.copy_src` in `GENERIC_READ`).
    unsafe {
        list.CopyBufferRegion(&t.buffer, dst_off, &t.copy_src, src_off, 4);
    }
}

fn sample_completed_exec(t: &WbiTracker) {
    // SAFETY: permanently live fence.
    let done = unsafe { t.flush_fence.GetCompletedValue() };
    if done != u64::MAX {
        t.last_completed_exec.fetch_max(done, Ordering::Relaxed);
    }
}

pub(super) fn note_exec(sub_num: u64, list_seq: u32, tag: String) -> u64 {
    let Some(t) = tracker() else {
        return 0;
    };
    sample_completed_exec(t);
    let seq = t.next_exec.fetch_add(1, Ordering::Relaxed);
    let mut ring = lock_recover(&t.execs);
    ring[(seq as usize) & EXEC_MASK] = (seq, sub_num, list_seq, tag);
    seq
}

pub(super) fn note_exec_batch(sub_num: u64, list_seqs: &[u32], list_tags: &[String]) -> u64 {
    let Some(t) = tracker() else {
        return 0;
    };
    sample_completed_exec(t);
    if list_tags.is_empty() {
        return t.next_exec.fetch_add(1, Ordering::Relaxed);
    }
    let first = t.next_exec.fetch_add(list_tags.len() as u64, Ordering::Relaxed);
    let mut ring = lock_recover(&t.execs);
    for (i, tag) in list_tags.iter().enumerate() {
        let seq = first + i as u64;
        let list_seq = list_seqs.get(i).copied().unwrap_or(0);
        ring[(seq as usize) & EXEC_MASK] = (seq, sub_num, list_seq, tag.clone());
    }
    first + list_tags.len() as u64 - 1
}

pub(super) fn note_event(stage: &str) -> u64 {
    note_exec(0, 0, format!("[{stage}]"))
}

fn wait_flush_fence(t: &WbiTracker, seq: u64) {
    let ev = lock_recover(&t.flush_event);
    // SAFETY: permanently live fence and mutex-guarded event handle.
    unsafe {
        if t.flush_fence.GetCompletedValue() < seq
            && t.flush_fence.SetEventOnCompletion(seq, ev.0).is_ok()
        {
            super::wait_fence_watchdog(
                super::host().map(|h| &h.device),
                &t.flush_fence,
                seq,
                ev.0,
                "wbi_flush",
            );
        }
    }
    drop(ev);
    sample_completed_exec(t);
}

fn record_stage(t: &WbiTracker, stage: &'static str, detail: String, ok: bool) {
    let seq = t.next_stage.fetch_add(1, Ordering::Relaxed);
    let entry = StageEntry {
        seq,
        us: super::now_us(),
        tid: super::thread_id(),
        stage,
        detail,
        ok,
    };
    let mut ring = lock_recover(&t.stages);
    ring[(seq as usize) & STAGE_MASK] = entry;
}

/// Zero-GPU-sync `GetDeviceRemovedReason()` probe recorded into `STAGE_RING`.
/// When the device transitions from `S_OK` to removed on any thread, the first
/// thread to observe it logs the chronological cross-thread `stage_trace`
/// plus the full WBI report so inter-submission and async-queue removals
/// pinpoint the exact preceding operation.
pub(super) fn probe(device: &ID3D12Device, stage: &'static str) {
    probe_detail(device, stage, String::new);
}

/// [`probe`] with a lazily formatted detail string (only evaluated when
/// `VICTORY_WBI_TRACE=1`).
pub(super) fn probe_detail(
    device: &ID3D12Device,
    stage: &'static str,
    detail: impl FnOnce() -> String,
) {
    let Some(t) = tracker() else {
        return;
    };
    // SAFETY: plain device removal query.
    let removed = unsafe { device.GetDeviceRemovedReason() };
    let detail = detail();
    record_stage(t, stage, detail.clone(), removed.is_ok());
    if let Err(e) = removed
        && !t.fault_isolated.swap(true, Ordering::AcqRel)
    {
        let debug_layer = super::made_host().and_then(|h| h.log_messages());
        let dred = super::made_host().map(|h| h.removal_data(&[])).unwrap_or_default();
        let tid = super::thread_id();
        tracing::error!(
            stage,
            tid,
            detail = %detail,
            ?debug_layer,
            dred = %dred,
            error = %e,
            report = %report(),
            "wbi: GPU DEVICE REMOVED AT PROBE"
        );
    }
}

/// Checks `GetDeviceRemovedReason()` immediately before submitting a batch
/// of command lists (`VICTORY_WBI_TRACE=1`) so a removal caused by another
/// queue or thread between submissions is never misattributed to this batch.
pub(super) fn before_submit(
    device: &ID3D12Device,
    where_tag: &'static str,
    sub_num: u64,
    all_tags: &[String],
) {
    let Some(t) = tracker() else {
        return;
    };
    sample_completed_exec(t);
    // SAFETY: plain device removal query.
    let removed = unsafe { device.GetDeviceRemovedReason() };
    record_stage(t, where_tag, format!("before S{sub_num} lists={}", all_tags.len()), removed.is_ok());
    if let Err(e) = removed
        && !t.fault_isolated.swap(true, Ordering::AcqRel)
    {
        let debug_layer = super::made_host().and_then(|h| h.log_messages());
        let dred = super::made_host().map(|h| h.removal_data(&[])).unwrap_or_default();
        tracing::error!(
            where_tag,
            sub_num,
            ?all_tags,
            ?debug_layer,
            dred = %dred,
            error = %e,
            report = %report(),
            "wbi: GPU DEVICE ALREADY REMOVED BEFORE SUBMISSION"
        );
    }
}

/// Signals the WBI fence after a batched submission. Under
/// `VICTORY_WBI_SYNC=submit`, waits once for the entire submission and
/// immediately checks `GetDeviceRemovedReason()`. Under `WBI_SYNC=off`,
/// checks `Signal` / `GetDeviceRemovedReason()` without blocking.
#[allow(clippy::too_many_arguments)]
pub(super) fn after_submit(
    device: &ID3D12Device,
    queue: &ID3D12CommandQueue,
    exec_seq: u64,
    where_tag: &'static str,
    sub_num: u64,
    list_tags: &[String],
    list_seqs: &[u32],
    list_ops: &[Option<Vec<String>>],
) {
    let Some(t) = tracker() else {
        return;
    };
    let sig_res = if exec_seq != 0 {
        // SAFETY: live queue and permanently live tracker fence.
        unsafe { queue.Signal(&t.flush_fence, exec_seq) }
    } else {
        Ok(())
    };
    let sync = wbi_sync_mode() == WbiSync::Submit;
    let wait_t0 = std::time::Instant::now();
    if sync && sig_res.is_ok() && exec_seq != 0 {
        wait_flush_fence(t, exec_seq);
    }
    let wait_us = wait_t0.elapsed().as_micros() as u64;
    // SAFETY: plain device removal & fence queries.
    let reason_res = unsafe { device.GetDeviceRemovedReason() };
    let fence_val = unsafe { t.flush_fence.GetCompletedValue() };
    let sig_ok = sig_res.is_ok();
    let removed = sig_res.and(reason_res.clone());
    record_stage(
        t,
        where_tag,
        format!("after S{sub_num} E{exec_seq} lists={} wait_us={wait_us}", list_tags.len()),
        removed.is_ok(),
    );
    if let Err(e) = removed
        && !t.fault_isolated.swap(true, Ordering::AcqRel)
    {
        let debug_layer = super::made_host().and_then(|h| h.log_messages());
        let dred = super::made_host().map(|h| h.removal_data(&[])).unwrap_or_default();
        let mut ops_summary = String::new();
        let mut dumped = 0usize;
        for (i, ops_opt) in list_ops.iter().enumerate() {
            let Some(ops) = ops_opt.as_deref() else {
                continue;
            };
            if ops.is_empty() || dumped >= 8 {
                continue;
            }
            let tag = list_tags.get(i).map_or("?", String::as_str);
            let _ = write!(ops_summary, "\n  [{i}:{tag}] ");
            for (j, op) in ops.iter().take(64).enumerate() {
                if j > 0 {
                    ops_summary.push_str(" | ");
                }
                let _ = write!(ops_summary, "#{j}:{op}");
            }
            if ops.len() > 64 {
                let _ = write!(ops_summary, " ...(+{} ops)", ops.len() - 64);
            }
            dumped += 1;
        }
        let heading = if sync {
            "wbi sync: EXACT FAULTING SUBMISSION ISOLATED"
        } else {
            "wbi async: GPU DEVICE REMOVAL DETECTED AFTER SUBMISSION"
        };
        tracing::error!(
            where_tag,
            sub_num,
            exec_seq,
            sig_ok,
            wait_us,
            fence_val = format_args!("{fence_val:#x}"),
            reason = ?reason_res,
            ?list_tags,
            ?list_seqs,
            ?debug_layer,
            dred = %dred,
            ops = %ops_summary,
            error = %e,
            report = %report(),
            "{heading}"
        );
    }
}

/// Checks `GetDeviceRemovedReason()` immediately before submitting a single
/// command list under `VICTORY_WBI_SYNC=1` so a removal caused by another
/// queue or thread between submissions is never misattributed to `lists[idx]`.
pub(super) fn before_list(
    device: &ID3D12Device,
    where_tag: &str,
    idx: usize,
    total: usize,
    list_tag: &str,
    all_tags: &[String],
) {
    let Some(t) = tracker() else {
        return;
    };
    sample_completed_exec(t);
    // SAFETY: plain device removal query.
    if let Err(e) = unsafe { device.GetDeviceRemovedReason() }
        && !t.fault_isolated.swap(true, Ordering::Relaxed)
    {
        let debug_layer = super::made_host().and_then(|h| h.log_messages());
        let dred = super::made_host().map(|h| h.removal_data(&[])).unwrap_or_default();
        tracing::error!(
            where_tag,
            idx,
            total,
            list_tag,
            ?all_tags,
            ?debug_layer,
            dred = %dred,
            error = %e,
            report = %report(),
            "wbi sync: GPU DEVICE ALREADY REMOVED BEFORE COMMAND LIST"
        );
    }
}

/// Signals an internal fence on `queue` after a single command list. Under
/// `VICTORY_WBI_SYNC=1` (`WbiSync::List`), waits on CPU for that single list
/// and immediately checks `GetDeviceRemovedReason()` to isolate the exact
/// faulting command list before the next one is even submitted.
#[allow(clippy::too_many_arguments)]
pub(super) fn after_list(
    device: &ID3D12Device,
    queue: &ID3D12CommandQueue,
    exec_seq: u64,
    where_tag: &str,
    idx: usize,
    total: usize,
    list_tag: &str,
    all_tags: &[String],
    list_ops: Option<&[String]>,
) {
    let Some(t) = tracker() else {
        return;
    };
    // SAFETY: live queue and permanently live tracker fence.
    let sig_res = unsafe { queue.Signal(&t.flush_fence, exec_seq) };
    if !wbi_sync_list() {
        return;
    }
    if sig_res.is_ok() {
        wait_flush_fence(t, exec_seq);
    }
    // SAFETY: plain device removal query.
    if let Err(e) = sig_res.and_then(|()| unsafe { device.GetDeviceRemovedReason() })
        && !t.fault_isolated.swap(true, Ordering::Relaxed)
    {
        let debug_layer = super::made_host().and_then(|h| h.log_messages());
        let dred = super::made_host().map(|h| h.removal_data(&[])).unwrap_or_default();
        let ops_summary = list_ops.map(|ops| {
            let mut s = String::new();
            for (i, op) in ops.iter().enumerate() {
                if i > 0 {
                    s.push_str(" | ");
                }
                let _ = write!(s, "#{i}:{op}");
            }
            s
        });
        tracing::error!(
            where_tag,
            idx,
            total,
            exec_seq,
            list_tag,
            ?all_tags,
            ?debug_layer,
            dred = %dred,
            ops = ops_summary.as_deref().unwrap_or(""),
            error = %e,
            report = %report(),
            "wbi sync: EXACT FAULTING COMMAND LIST ISOLATED"
        );
    }
}

/// Lightweight `GetDeviceRemovedReason()` probe (without draining `queue`
/// or appending to `EXEC_RING`) for high-frequency calls like `host::mapped`.
pub(super) fn check_removed_quiet(device: &ID3D12Device, stage: &'static str) {
    probe(device, stage);
}

/// Lightweight `GetDeviceRemovedReason()` probe (plus `EXEC_RING` marker)
/// at asynchronous queue boundaries (such as `hwrt::InitQueue`,
/// `before_card_sync`, `after_relay_copy`) whenever `VICTORY_WBI_TRACE=1`.
pub(super) fn check_removed(device: &ID3D12Device, stage: &'static str) {
    let Some(t) = tracker() else {
        return;
    };
    let _ = note_event(stage);
    // SAFETY: plain device removal query.
    let removed = unsafe { device.GetDeviceRemovedReason() };
    record_stage(t, stage, String::new(), removed.is_ok());
    if let Err(e) = removed
        && !t.fault_isolated.swap(true, Ordering::AcqRel)
    {
        let debug_layer = super::made_host().and_then(|h| h.log_messages());
        let dred = super::made_host().map(|h| h.removal_data(&[])).unwrap_or_default();
        let tid = super::thread_id();
        tracing::error!(
            stage,
            tid,
            ?debug_layer,
            dred = %dred,
            error = %e,
            report = %report(),
            "wbi: GPU DEVICE REMOVED AT BOUNDARY"
        );
    }
}

/// Fence + `GetDeviceRemovedReason()` probe at non-list GPU boundaries
/// (`card_sync`, `before_present`, `after_present`). Waits on GPU completion
/// when `VICTORY_WBI_SYNC` is `1`/`submit`, and always records `EXEC_RING`
/// and checks `GetDeviceRemovedReason()` whenever `VICTORY_WBI_TRACE=1`.
pub(super) fn check_sync_point(
    device: &ID3D12Device,
    queue: &ID3D12CommandQueue,
    stage: &'static str,
    exec_override: Option<u64>,
) {
    let Some(t) = tracker() else {
        return;
    };
    let seq = exec_override.unwrap_or_else(|| note_event(stage));
    // SAFETY: live queue and permanently live tracker fence.
    let sig_res = unsafe { queue.Signal(&t.flush_fence, seq) };
    let wait_t0 = std::time::Instant::now();
    if wbi_sync_on() && sig_res.is_ok() {
        wait_flush_fence(t, seq);
    }
    let wait_us = wait_t0.elapsed().as_micros() as u64;
    // SAFETY: plain device removal & fence queries.
    let reason_res = unsafe { device.GetDeviceRemovedReason() };
    let fence_val = unsafe { t.flush_fence.GetCompletedValue() };
    let sig_ok = sig_res.is_ok();
    let removed = sig_res.and(reason_res.clone());
    record_stage(t, stage, format!("E{seq} wait_us={wait_us}"), removed.is_ok());
    if let Err(e) = removed
        && !t.fault_isolated.swap(true, Ordering::AcqRel)
    {
        let debug_layer = super::made_host().and_then(|h| h.log_messages());
        let dred = super::made_host().map(|h| h.removal_data(&[])).unwrap_or_default();
        let tid = super::thread_id();
        tracing::error!(
            stage,
            tid,
            exec_seq = seq,
            sig_ok,
            wait_us,
            fence_val = format_args!("{fence_val:#x}"),
            reason = ?reason_res,
            ?debug_layer,
            dred = %dred,
            error = %e,
            report = %report(),
            "wbi: GPU DEVICE REMOVED AT SYNC POINT"
        );
    }
}

pub(super) fn log_failed_runs(runs: &[&super::HostList]) {
    if !wbi_trace_on() {
        return;
    }
    let mut summary = String::new();
    for (i, r) in runs.iter().take(256).enumerate() {
        if i > 0 {
            summary.push_str(", ");
        }
        let wl = r.wbi_list.load(Ordering::Acquire);
        let up = r.upscale.load(Ordering::Relaxed) != 0;
        let hud = r.hudless.load(Ordering::Relaxed) != 0;
        let pipes_guard = lock_recover(&r.pipelines);
        let mut pipes = String::new();
        for (j, name) in pipes_guard.iter().enumerate() {
            if j > 0 {
                pipes.push(',');
            }
            pipes.push_str(name);
        }
        let _ = write!(summary, "#{i}:L{wl}(up={up},hud={hud},pipes=[{pipes}])");
    }
    if runs.len() > 256 {
        let _ = write!(summary, " ... (+{} more)", runs.len() - 256);
    }
    tracing::error!("wbi failed submission runs ({}): {summary}", runs.len());
}

pub(super) fn format_report(
    op_in: u32,
    op_out: u32,
    list_in: u32,
    list_out: u32,
    ops: &[(u32, u32, String)],
    lists: &[(u32, String)],
    copy_state: &[(u32, u32, u32, String); COPY_CHANNELS],
) -> String {
    let mut out = format!(
        "markers op_in={op_in} op_out={op_out} list_in={list_in} list_out={list_out}"
    );
    let mut copy_parts = Vec::new();
    for (ch, (c_in, c_out, last_seq, label)) in copy_state.iter().enumerate() {
        if *c_in == 0 && *c_out == 0 && *last_seq == 0 {
            continue;
        }
        let flag = if c_in != c_out { " [IN!=OUT]" } else { "" };
        let name = COPY_CHANNEL_NAMES[ch];
        copy_parts.push(format!("{name}={c_in}/{c_out}{flag}(last=#{last_seq} [{label}])"));
    }
    if !copy_parts.is_empty() {
        let _ = write!(out, "; copy_queues: {}", copy_parts.join(", "));
    }
    let lookup_list = |seq: u32| -> Option<&str> {
        if seq == 0 || lists.is_empty() {
            return None;
        }
        let slot = &lists[(seq as usize) & (lists.len() - 1)];
        (slot.0 == seq).then_some(slot.1.as_str())
    };
    let lookup_op = |seq: u32| -> Option<&(u32, u32, String)> {
        if seq == 0 || ops.is_empty() {
            return None;
        }
        let slot = &ops[(seq as usize) & (ops.len() - 1)];
        (slot.0 == seq).then_some(slot)
    };
    if list_in != 0 {
        let summary = lookup_list(list_in).unwrap_or("active/unclosed");
        let _ = write!(out, "; list_in L{list_in}=[{summary}]");
    }
    if list_out != 0 && list_out != list_in {
        let summary = lookup_list(list_out).unwrap_or("missing");
        let _ = write!(out, "; list_out L{list_out}=[{summary}]");
    }
    if list_out != 0 && !lists.is_empty() {
        let mut recent_lists = Vec::new();
        for delta in -6i64..=6 {
            let seq = if delta < 0 {
                list_out.wrapping_sub((-delta) as u32)
            } else {
                list_out.wrapping_add(delta as u32)
            };
            if let Some(summary) = lookup_list(seq) {
                recent_lists.push((seq, summary));
            }
        }
        if !recent_lists.is_empty() {
            out.push_str("; recent_lists:");
            for (seq, summary) in recent_lists {
                let tag = if seq == list_in && seq == list_out {
                    " [IN,OUT]"
                } else if seq == list_in {
                    " [IN]"
                } else if seq == list_out {
                    " [OUT]"
                } else {
                    ""
                };
                let _ = write!(out, "\n  L{seq}{tag}: [{summary}]");
            }
        }
    }
    let mut shown = HashSet::new();
    let mut entries = Vec::new();
    let push_seq = |seq: u32, shown: &mut HashSet<u32>, entries: &mut Vec<(u32, u32, String)>| {
        if seq != 0
            && let Some((s, l, label)) = lookup_op(seq)
            && shown.insert(*s)
        {
            entries.push((*s, *l, label.clone()));
        }
    };
    for delta in -2i64..=8 {
        let seq = if delta < 0 {
            op_out.wrapping_sub((-delta) as u32)
        } else {
            op_out.wrapping_add(delta as u32)
        };
        push_seq(seq, &mut shown, &mut entries);
    }
    if op_in != 0 {
        push_seq(op_in, &mut shown, &mut entries);
    }
    // Also surface upcoming ops belonging specifically to `list_in`, in case
    // parallel recording interleaved sequence numbers from other lists.
    if list_in != 0 && !ops.is_empty() {
        let mut list_hits = 0usize;
        for step in 1u32..=512 {
            let seq = op_out.wrapping_add(step);
            if let Some((s, l, label)) = lookup_op(seq)
                && *l == list_in
            {
                if shown.insert(*s) {
                    entries.push((*s, *l, label.clone()));
                }
                list_hits += 1;
                if list_hits >= 4 {
                    break;
                }
            }
        }
    }
    if !entries.is_empty() {
        out.push_str("; ops:");
        for (s, l, label) in entries {
            let tag = if s == op_in && s == op_out {
                " [IN,OUT]"
            } else if s == op_in {
                " [IN]"
            } else if s == op_out {
                " [OUT]"
            } else {
                ""
            };
            let _ = write!(out, "\n  #{s}(L{l}){tag}: {label}");
        }
    }
    out
}

pub(super) fn format_exec_order(
    list_in: u32,
    list_out: u32,
    last_done: u64,
    next_exec: u64,
    execs: &[(u64, u64, u32, String)],
) -> String {
    let mut out = format!("; exec_fence={last_done}/{}", next_exec.saturating_sub(1));
    if execs.is_empty() || next_exec <= 1 {
        return out;
    }
    let mask = execs.len() - 1;
    let newest = next_exec - 1;
    let oldest = newest.saturating_sub((execs.len() as u64).saturating_sub(1)).max(1);
    let lookup = |seq: u64| -> Option<&(u64, u64, u32, String)> {
        if seq == 0 {
            return None;
        }
        let slot = &execs[(seq as usize) & mask];
        (slot.0 == seq).then_some(slot)
    };
    // Find the newest execution entry matching `list_in` (or `list_out`), else fall back to `last_done`.
    let mut anchor = None;
    if list_in != 0 {
        let mut seq = newest;
        loop {
            if let Some(entry) = lookup(seq)
                && entry.2 == list_in
            {
                anchor = Some(seq);
                break;
            }
            if seq <= oldest {
                break;
            }
            seq -= 1;
        }
    }
    let center = anchor.unwrap_or_else(|| last_done.clamp(oldest, newest));
    let from = center.saturating_sub(6).max(oldest);
    let to = center.saturating_add(16).min(newest);
    out.push_str("; exec_order:");
    for seq in from..=to {
        if let Some((_, sub, lseq, tag)) = lookup(seq) {
            let lseq = *lseq;
            let mark = if seq == last_done && lseq == list_in && list_in != 0 {
                " [DONE,IN]"
            } else if lseq == list_in && list_in != 0 {
                " [IN]"
            } else if lseq == list_out && list_out != 0 {
                " [OUT]"
            } else if seq == last_done {
                " [DONE]"
            } else {
                ""
            };
            let _ = write!(out, "\n  E{seq} S{sub} L{lseq}{mark}: {tag}");
        }
    }
    out
}

pub(super) fn format_stages(now_us: u64, next_stage: u64, stages: &[StageEntry]) -> String {
    if stages.is_empty() || next_stage <= 1 {
        return String::new();
    }
    let mask = stages.len() - 1;
    let newest = next_stage - 1;
    let max_show = stages.len().min(64) as u64;
    let oldest = newest.saturating_sub(max_show.saturating_sub(1)).max(1);
    let mut out = String::from("; stage_trace:");
    for seq in oldest..=newest {
        let slot = &stages[(seq as usize) & mask];
        if slot.seq != seq {
            continue;
        }
        let delta = now_us.saturating_sub(slot.us);
        let status = if slot.ok { "OK" } else { "REMOVED" };
        if slot.detail.is_empty() {
            let _ = write!(out, "\n  -{delta}us [tid={}] {} {}", slot.tid, slot.stage, status);
        } else {
            let _ = write!(out, "\n  -{delta}us [tid={}] {} ({}) {}", slot.tid, slot.stage, slot.detail, status);
        }
    }
    out
}

pub(super) fn report() -> String {
    if !wbi_trace_on() {
        return String::new();
    }
    let Some(t) = TRACKER.get().and_then(|o| o.as_ref()) else {
        return String::new();
    };
    sample_completed_exec(t);
    // SAFETY: `t.ptr` points into the 256-byte persistently mapped readback buffer.
    let (op_in, op_out, list_in, list_out, copy_markers) = unsafe {
        let mut cm = [(0u32, 0u32); COPY_CHANNELS];
        for (ch, slot) in cm.iter_mut().enumerate() {
            let base = 4 + ch * 2;
            *slot = (t.ptr.add(base).read_volatile(), t.ptr.add(base + 1).read_volatile());
        }
        (
            t.ptr.read_volatile(),
            t.ptr.add(1).read_volatile(),
            t.ptr.add(2).read_volatile(),
            t.ptr.add(3).read_volatile(),
            cm,
        )
    };
    let copy_state: [(u32, u32, u32, String); COPY_CHANNELS] = std::array::from_fn(|ch| {
        let (last_seq, label) = lock_recover(&t.copy_labels[ch]).clone();
        (copy_markers[ch].0, copy_markers[ch].1, last_seq, label)
    });
    let ops = lock_recover(&t.ops);
    let lists = lock_recover(&t.lists);
    let mut text = format_report(op_in, op_out, list_in, list_out, &ops, &lists, &copy_state);
    let last_done = t.last_completed_exec.load(Ordering::Relaxed);
    let next_exec = t.next_exec.load(Ordering::Relaxed);
    let execs = lock_recover(&t.execs);
    text.push_str(&format_exec_order(list_in, list_out, last_done, next_exec, &execs));
    drop(execs);
    let now_us = super::now_us();
    let next_stage = t.next_stage.load(Ordering::Relaxed);
    let stages = lock_recover(&t.stages);
    text.push_str(&format_stages(now_us, next_stage, &stages));
    text
}

#[cfg(test)]
pub(super) fn test_ring_sizes() -> (usize, usize) {
    (OP_RING, LIST_RING)
}

/// Records a `CopyBufferRegion` start breadcrumb for `COPY`-queue channel `ch`
/// (`0=relay_copy`, `1=tex_ahead_0`, `2=tex_ahead_1`, `3=upq_copy`).
pub(crate) fn wbi_copy_begin(
    ch: usize,
    list: &ID3D12GraphicsCommandList,
    label: impl FnOnce() -> String,
) -> u32 {
    copy_begin(ch, list, label)
}

/// Records a `CopyBufferRegion` completion breadcrumb matching [`wbi_copy_begin`].
pub(crate) fn wbi_copy_end(ch: usize, list: &ID3D12GraphicsCommandList, seq: u32) {
    copy_end(ch, list, seq);
}

/// Checks `GetDeviceRemovedReason()` on the host device whenever
/// `VICTORY_WBI_TRACE=1` from external modules (such as `hwrt::InitQueue`).
pub(crate) fn wbi_check_host_removed(stage: &'static str) {
    if let Some(h) = super::made_host() {
        check_removed(&h.device, stage);
    }
}

/// Lightweight cross-thread `GetDeviceRemovedReason()` probe recorded into
/// `STAGE_RING` (without touching `EXEC_RING`) from external modules with a
/// lazily formatted detail string.
pub(crate) fn wbi_probe_host_detail(stage: &'static str, detail: impl FnOnce() -> String) {
    if let Some(h) = super::made_host() {
        probe_detail(&h.device, stage, detail);
    }
}

