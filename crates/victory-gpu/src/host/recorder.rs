//! Direct GPU back-buffer video recorder (`VICTORY_GPU_RECORD=<path.mp4>`).
//!
//! Captures the exact swap-chain back buffer rendered by D3D12 (after any
//! upscaling, composition, and HUD overlay) via a 3-slot asynchronous
//! `D3D12_HEAP_TYPE_READBACK` ring and a dedicated background encoder thread
//! (`victory-record`) piping raw RGBA frames to `ffmpeg` (`h264_nvenc`, with
//! `libx264` fallback).
//!
//! Because frames are read straight from the GPU back buffer rather than the
//! desktop compositor (`ddagrab`/`gdigrab`), recording works reliably even when
//! the window is occluded, unfocused, or running on a background/non-interactive
//! desktop, without disturbing the user's screen or mouse.
//!
//! Environment switches:
//! - `VICTORY_GPU_RECORD=<file.mp4>`: enables GPU back-buffer recording to an
//!   off-repo path (checked by `victory_core::ensure_outside_repo`).
//! - `VICTORY_GPU_RECORD_TRIGGER=<file>`: optional gate file. When set, frames
//!   are recorded only while the file exists; once it transitions from existing
//!   to removed, the encoder flushes all in-flight readbacks and finalises the
//!   `.mp4` immediately so external scripts can bracket an exact benchmark window.
//! - `VICTORY_GPU_RECORD_CQ=<18..28>`: NVENC constant quality (default `20`).
//! - `VICTORY_GPU_RECORD_FPS=<30..120>`: output CFR framerate (default `60`).

use std::io::{BufWriter, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};

use super::transition;

const SLOTS: usize = 3;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;

struct RecordConfig {
    output: PathBuf,
    trigger: Option<PathBuf>,
    cq: u32,
    fps: u32,
}

fn is_inside_repo(path: &std::path::Path) -> bool {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let norm = |p: &std::path::Path| -> String {
        p.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    };
    let target = norm(&abs);
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent());
    if let Some(root) = repo_root {
        let r = norm(root);
        if target == r || target.starts_with(&format!("{r}\\")) {
            return true;
        }
    }
    false
}

fn config() -> Option<&'static RecordConfig> {
    static CFG: OnceLock<Option<RecordConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let raw = std::env::var_os("VICTORY_GPU_RECORD")?;
        let trimmed = raw.to_string_lossy().trim().to_owned();
        if trimmed.is_empty() {
            return None;
        }
        let output = PathBuf::from(trimmed);
        if is_inside_repo(&output) {
            tracing::warn!(path = %output.display(), "gpu_record disabled: output path must lie outside the repository");
            return None;
        }
        let trigger = std::env::var_os("VICTORY_GPU_RECORD_TRIGGER")
            .map(|v| v.to_string_lossy().trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let cq = std::env::var("VICTORY_GPU_RECORD_CQ")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(20)
            .clamp(14, 34);
        let fps = std::env::var("VICTORY_GPU_RECORD_FPS")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(60)
            .clamp(15, 120);
        tracing::info!(
            output = %output.display(),
            trigger = ?trigger,
            cq,
            fps,
            "gpu_record: configured direct GPU back-buffer recording"
        );
        Some(RecordConfig { output, trigger, cq, fps })
    })
    .as_ref()
}

struct SlotBuf {
    resource: ID3D12Resource,
    ptr: *const u8,
    width: u32,
    height: u32,
    pitch: usize,
    format: DXGI_FORMAT,
    in_use: AtomicBool,
}

// SAFETY: `ID3D12Resource` is free-threaded COM; `ptr` stays mapped for the
// lifetime of `SlotBuf` (unmapped on `Drop` only after all jobs release it)
// and access is synchronised by `in_use` + D3D12 fence completion.
unsafe impl Send for SlotBuf {}
// SAFETY: see `Send` above.
unsafe impl Sync for SlotBuf {}

impl Drop for SlotBuf {
    fn drop(&mut self) {
        // SAFETY: unmapping a persistently mapped readback resource on drop.
        unsafe {
            self.resource.Unmap(0, None);
        }
    }
}

impl SlotBuf {
    fn new(
        device: &ID3D12Device,
        back: &ID3D12Resource,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Option<(Arc<Self>, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)> {
        let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut total = 0u64;
        // SAFETY: querying copyable footprint for a live swap-chain back buffer.
        unsafe {
            let desc = back.GetDesc();
            device.GetCopyableFootprints(&desc, 0, 1, 0, Some(&mut footprint), None, None, Some(&mut total));
        }
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: total,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut res: Option<ID3D12Resource> = None;
        // SAFETY: standard committed readback buffer creation + persistent map.
        let (resource, ptr) = unsafe {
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
            let resource = res?;
            let mut mapped = std::ptr::null_mut();
            resource.Map(0, None, Some(&mut mapped)).ok()?;
            if mapped.is_null() {
                resource.Unmap(0, None);
                return None;
            }
            (resource, mapped.cast::<u8>() as *const u8)
        };
        let pitch = footprint.Footprint.RowPitch as usize;
        let slot = Arc::new(Self {
            resource,
            ptr,
            width,
            height,
            pitch,
            format,
            in_use: AtomicBool::new(false),
        });
        Some((slot, footprint))
    }
}

/// Handle returned by [`GpuRecorder::record_frame`] until the command list is
/// executed and its fence value is passed to [`GpuRecorder::submitted`].
pub(crate) struct PendingFrame {
    slot: Arc<SlotBuf>,
    record_video: bool,
    snapshot: Option<PathBuf>,
}

enum WorkerMsg {
    Frame {
        slot: Arc<SlotBuf>,
        flown: u64,
        record_video: bool,
        snapshot: Option<PathBuf>,
    },
    Finish,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GateState {
    Idle,
    Active,
    Finished,
}

/// Present-side direct GPU back-buffer recorder attached to [`super::Presenter`].
pub(crate) struct GpuRecorder {
    cfg: Option<&'static RecordConfig>,
    slots: [Option<(Arc<SlotBuf>, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)>; SLOTS],
    next_slot: usize,
    tx: Option<mpsc::Sender<WorkerMsg>>,
    worker: Option<std::thread::JoinHandle<()>>,
    gate: GateState,
    last_gate_check: Instant,
    dropped: Arc<AtomicU64>,
}

impl GpuRecorder {
    pub(crate) fn new(fence: &ID3D12Fence) -> Self {
        let cfg = config();
        let dropped = Arc::new(AtomicU64::new(0));
        let (tx, worker, gate) = if let Some(c) = cfg {
            let (tx, rx) = mpsc::channel();
            let fence_clone = fence.clone();
            let out_path = c.output.clone();
            let cq = c.cq;
            let fps = c.fps;
            let dropped_bg = dropped.clone();
            let handle = std::thread::Builder::new()
                .name("victory-record".into())
                .spawn(move || encoder_thread(rx, fence_clone, out_path, cq, fps, dropped_bg))
                .ok();
            let initial_gate = if c.trigger.is_some() { GateState::Idle } else { GateState::Active };
            (handle.as_ref().map(|_| tx), handle, initial_gate)
        } else {
            (None, None, GateState::Finished)
        };
        Self {
            cfg,
            slots: [const { None }; SLOTS],
            next_slot: 0,
            tx,
            worker,
            gate,
            last_gate_check: Instant::now() - Duration::from_secs(1),
            dropped,
        }
    }

    fn poll_gate(&mut self) -> (bool, Option<PathBuf>) {
        let Some(cfg) = self.cfg else { return (false, None) };
        if self.gate == GateState::Finished {
            return (false, None);
        }
        let Some(trigger) = cfg.trigger.as_ref() else {
            return (true, None);
        };
        if self.last_gate_check.elapsed() < Duration::from_millis(80) {
            return (self.gate == GateState::Active, None);
        }
        self.last_gate_check = Instant::now();
        let snap_req = PathBuf::from(format!("{}.snap", trigger.display()));
        let snapshot = if snap_req.exists() {
            let _ = std::fs::remove_file(&snap_req);
            Some(PathBuf::from(format!("{}.snap.ppm", trigger.display())))
        } else {
            None
        };
        let exists = trigger.exists();
        let record_video = match (self.gate, exists) {
            (GateState::Idle, true) => {
                self.gate = GateState::Active;
                tracing::info!(output = %cfg.output.display(), "gpu_record: trigger active, starting direct GPU capture");
                true
            }
            (GateState::Active, false) => {
                self.gate = GateState::Finished;
                tracing::info!("gpu_record: trigger removed, finalising video");
                if let Some(tx) = self.tx.take() {
                    let _ = tx.send(WorkerMsg::Finish);
                }
                false
            }
            (GateState::Active, true) => true,
            _ => false,
        };
        (record_video, snapshot)
    }

    /// Records an asynchronous copy of `back` (currently in `COPY_DEST`) into a
    /// free readback ring slot, leaving `back` back in `COPY_DEST`.
    pub(crate) fn record_frame(
        &mut self,
        device: &ID3D12Device,
        list: &ID3D12GraphicsCommandList,
        back: &ID3D12Resource,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
    ) -> Option<PendingFrame> {
        if self.cfg.is_none() || self.tx.is_none() {
            return None;
        }
        let (record_video, snapshot) = self.poll_gate();
        if !record_video && snapshot.is_none() {
            return None;
        }
        if width < 16 || height < 16 || !supports_format(format) {
            return None;
        }

        // Pick a free slot without ever blocking the present thread.
        let mut chosen = None;
        for step in 0..SLOTS {
            let idx = (self.next_slot + step) % SLOTS;
            let free = self.slots[idx]
                .as_ref()
                .is_none_or(|(s, _)| !s.in_use.load(Ordering::Acquire));
            if free {
                chosen = Some(idx);
                self.next_slot = (idx + 1) % SLOTS;
                break;
            }
        }
        let Some(idx) = chosen else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return None;
        };

        let need_alloc = match &self.slots[idx] {
            Some((s, _)) => s.width != width || s.height != height || s.format != format,
            None => true,
        };
        if need_alloc {
            self.slots[idx] = SlotBuf::new(device, back, width, height, format);
        }
        let (slot, footprint) = self.slots[idx].as_ref()?;
        slot.in_use.store(true, Ordering::Release);

        // SAFETY: `back` is in `COPY_DEST`, `slot.resource` is a live `COPY_DEST`
        // readback buffer sized via `GetCopyableFootprints`, and `list` is open.
        unsafe {
            crate::barstat::rb(list, &[transition(
                back,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&slot.resource),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: *footprint,
                },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(back),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            crate::barstat::rb(list, &[transition(
                back,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )]);
        }
        Some(PendingFrame { slot: slot.clone(), record_video, snapshot })
    }

    /// Hands the submitted fence value to the background encoder thread.
    pub(crate) fn submitted(&mut self, pending: PendingFrame, flown: u64) {
        if let Some(tx) = &self.tx {
            if tx
                .send(WorkerMsg::Frame {
                    slot: pending.slot.clone(),
                    flown,
                    record_video: pending.record_video,
                    snapshot: pending.snapshot,
                })
                .is_err()
            {
                pending.slot.in_use.store(false, Ordering::Release);
            }
        } else {
            pending.slot.in_use.store(false, Ordering::Release);
        }
    }

    /// Flushes remaining frames and finalises the video container.
    pub(crate) fn finish(&mut self) {
        self.gate = GateState::Finished;
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(WorkerMsg::Finish);
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for GpuRecorder {
    fn drop(&mut self) {
        self.finish();
    }
}

fn supports_format(format: DXGI_FORMAT) -> bool {
    matches!(
        format,
        DXGI_FORMAT_R8G8B8A8_UNORM
            | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
            | DXGI_FORMAT_B8G8R8A8_UNORM
            | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
            | DXGI_FORMAT_R10G10B10A2_UNORM
            | DXGI_FORMAT_R16G16B16A16_FLOAT
    )
}

struct FfmpegPipe {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    width: u32,
    height: u32,
}

fn spawn_ffmpeg(output: &Path, width: u32, height: u32, cq: u32, fps: u32) -> Option<FfmpegPipe> {
    if let Some(parent) = output.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let size = format!("{width}x{height}");
    let cq_s = cq.to_string();
    let fps_s = fps.to_string();
    let out_s = output.to_string_lossy().into_owned();

    // Primary: hardware NVENC fed native `rgba` directly (NVENC converts RGB ->
    // YUV420p on dedicated silicon with zero CPU swscale overhead).
    let nvenc_args = [
        "-nostdin",
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-threads",
        "2",
        "-filter_threads",
        "1",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgba",
        "-s",
        &size,
        "-use_wallclock_as_timestamps",
        "1",
        "-i",
        "pipe:0",
        "-fps_mode",
        "cfr",
        "-r",
        &fps_s,
        "-c:v",
        "h264_nvenc",
        "-preset",
        "p4",
        "-rc",
        "vbr",
        "-cq",
        &cq_s,
        "-b:v",
        "0",
        "-maxrate",
        "14M",
        "-bufsize",
        "28M",
        "-movflags",
        "+faststart",
        &out_s,
    ];
    let try_spawn = |args: &[&str]| -> Option<FfmpegPipe> {
        let mut child = Command::new("ffmpeg")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
            .spawn()
            .ok()?;
        let stdin = child.stdin.take()?;
        Some(FfmpegPipe {
            child,
            stdin: BufWriter::with_capacity(4 << 20, stdin),
            width,
            height,
        })
    };

    if let Some(pipe) = try_spawn(&nvenc_args) {
        tracing::info!(width, height, fps, cq, encoder = "h264_nvenc", path = %output.display(), "gpu_record: encoder started");
        return Some(pipe);
    }

    // Fallback: software x264 if NVENC is unavailable.
    let sw_args = [
        "-nostdin",
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgba",
        "-s",
        &size,
        "-use_wallclock_as_timestamps",
        "1",
        "-i",
        "pipe:0",
        "-fps_mode",
        "cfr",
        "-r",
        &fps_s,
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        &cq_s,
        "-pix_fmt",
        "yuv420p",
        "-movflags",
        "+faststart",
        &out_s,
    ];
    let pipe = try_spawn(&sw_args);
    if pipe.is_some() {
        tracing::info!(width, height, fps, cq, encoder = "libx264", path = %output.display(), "gpu_record: encoder started (fallback)");
    } else {
        tracing::warn!("gpu_record: failed to spawn ffmpeg encoder");
    }
    pipe
}

fn close_ffmpeg(pipe: &mut Option<FfmpegPipe>) {
    if let Some(mut p) = pipe.take() {
        let _ = p.stdin.flush();
        drop(p.stdin);
        let _ = p.child.wait();
    }
}

fn encoder_thread(
    rx: mpsc::Receiver<WorkerMsg>,
    fence: ID3D12Fence,
    output: PathBuf,
    cq: u32,
    fps: u32,
    dropped: Arc<AtomicU64>,
) {
    // Lower priority only (do not pin to CCD1, which is heavily saturated by
    // `victory-list-*` and `victory-wide` on 6+6 dual-CCD CPUs).
    // SAFETY: lowering only the current background recorder thread's scheduling priority.
    unsafe {
        windows_sys::Win32::System::Threading::SetThreadPriority(
            windows_sys::Win32::System::Threading::GetCurrentThread(),
            windows_sys::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL,
        );
    }
    // SAFETY: creating a private auto-reset Win32 event owned by this thread.
    let event: HANDLE = unsafe { CreateEventW(None, false, false, None).unwrap_or_default() };
    let mut pipe: Option<FfmpegPipe> = None;
    let mut rgba_buf: Vec<u8> = Vec::new();
    let mut frames_written = 0u64;
    let mut failed = false;

    while let Ok(msg) = rx.recv() {
        match msg {
            WorkerMsg::Finish => break,
            WorkerMsg::Frame { slot, flown, record_video, snapshot } => {
                if failed && snapshot.is_none() {
                    slot.in_use.store(false, Ordering::Release);
                    continue;
                }
                if flown > 0 {
                    // SAFETY: waiting on our private event for the submitted GPU copy fence.
                    unsafe {
                        let done = fence.GetCompletedValue();
                        if done != u64::MAX && done < flown {
                            if !event.is_invalid() && fence.SetEventOnCompletion(flown, event).is_ok() {
                                WaitForSingleObject(event, INFINITE);
                            } else {
                                while fence.GetCompletedValue() < flown {
                                    std::thread::sleep(Duration::from_micros(250));
                                }
                            }
                        }
                    }
                }

                let w = slot.width as usize;
                let h = slot.height as usize;
                let needed = w * h * 4;
                if rgba_buf.len() != needed {
                    rgba_buf.resize(needed, 0);
                }
                // SAFETY: GPU fence for this copy has completed and `slot.ptr`
                // spans `slot.pitch * h` readable bytes in mapped readback memory.
                let src = unsafe { std::slice::from_raw_parts(slot.ptr, slot.pitch * h) };
                if matches!(
                    slot.format,
                    DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
                ) && slot.pitch == w * 4
                {
                    // Tightly packed 1440p/1080p RGBA8: single linear memcpy instead of row loop.
                    rgba_buf.copy_from_slice(&src[..needed]);
                } else {
                    pack_rgba8(slot.format, w, h, slot.pitch, src, &mut rgba_buf);
                }
                // Release GPU readback slot immediately before potentially blocking on pipe I/O.
                slot.in_use.store(false, Ordering::Release);

                if let Some(snap_path) = snapshot {
                    if let Err(e) = write_ppm_thumbnail(&rgba_buf, w, h, 320, 180, &snap_path) {
                        tracing::warn!(path = %snap_path.display(), error = %e, "gpu_record: snapshot write failed");
                    } else {
                        tracing::info!(path = %snap_path.display(), "gpu_record: snapshot captured");
                    }
                }
                if !record_video || failed {
                    continue;
                }

                if pipe.as_ref().is_some_and(|p| p.width != slot.width || p.height != slot.height) {
                    close_ffmpeg(&mut pipe);
                }
                if pipe.is_none() {
                    pipe = spawn_ffmpeg(&output, slot.width, slot.height, cq, fps);
                    if pipe.is_none() {
                        failed = true;
                        continue;
                    }
                }
                if let Some(p) = pipe.as_mut() {
                    if p.stdin.write_all(&rgba_buf).is_err() {
                        tracing::warn!("gpu_record: ffmpeg stdin closed early");
                        close_ffmpeg(&mut pipe);
                        failed = true;
                    } else {
                        frames_written += 1;
                    }
                }
            }
        }
    }

    close_ffmpeg(&mut pipe);
    if !event.is_invalid() {
        // SAFETY: closing the private event created on this thread.
        unsafe {
            let _ = CloseHandle(event);
        }
    }
    tracing::info!(
        frames = frames_written,
        dropped = dropped.load(Ordering::Relaxed),
        path = %output.display(),
        "gpu_record: finished"
    );
}

#[inline]
fn f16_to_srgb_u8(bits: u16) -> u8 {
    let sign = (bits >> 15) != 0;
    let exp = ((bits >> 10) & 0x1F) as i32;
    let frac = (bits & 0x3FF) as u32;
    let linear = if sign {
        0.0f32
    } else if exp == 0 {
        (frac as f32) * (1.0 / 16_777_216.0)
    } else if exp == 31 {
        1.0
    } else {
        f32::from_bits(((exp + 112) as u32) << 23 | (frac << 13))
    };
    let clamped = linear.clamp(0.0, 1.0);
    let srgb = if clamped <= 0.003_130_8 {
        clamped * 12.92
    } else {
        1.055 * clamped.powf(1.0 / 2.4) - 0.055
    };
    (srgb * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

/// Converts a D3D12 readback buffer slice (`pitch * height` bytes) into tightly
/// packed `RGBA8` (`width * height * 4` bytes) for `ffmpeg -pix_fmt rgba`.
fn pack_rgba8(
    format: DXGI_FORMAT,
    width: usize,
    height: usize,
    pitch: usize,
    src: &[u8],
    dst: &mut [u8],
) {
    let row_bytes = width * 4;
    match format {
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => {
            for y in 0..height {
                let s = &src[y * pitch..][..row_bytes];
                let d = &mut dst[y * row_bytes..][..row_bytes];
                d.copy_from_slice(s);
            }
        }
        DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => {
            for y in 0..height {
                let s = &src[y * pitch..][..row_bytes];
                let d = &mut dst[y * row_bytes..][..row_bytes];
                for (sp, dp) in s.chunks_exact(4).zip(d.chunks_exact_mut(4)) {
                    dp[0] = sp[2];
                    dp[1] = sp[1];
                    dp[2] = sp[0];
                    dp[3] = 255;
                }
            }
        }
        DXGI_FORMAT_R10G10B10A2_UNORM => {
            for y in 0..height {
                let s = &src[y * pitch..][..row_bytes];
                let d = &mut dst[y * row_bytes..][..row_bytes];
                for (sp, dp) in s.chunks_exact(4).zip(d.chunks_exact_mut(4)) {
                    let v = u32::from_le_bytes([sp[0], sp[1], sp[2], sp[3]]);
                    dp[0] = ((v & 0x3FF) >> 2) as u8;
                    dp[1] = (((v >> 10) & 0x3FF) >> 2) as u8;
                    dp[2] = (((v >> 20) & 0x3FF) >> 2) as u8;
                    dp[3] = 255;
                }
            }
        }
        DXGI_FORMAT_R16G16B16A16_FLOAT => {
            let src_row = width * 8;
            for y in 0..height {
                let s = &src[y * pitch..][..src_row];
                let d = &mut dst[y * row_bytes..][..row_bytes];
                for (sp, dp) in s.chunks_exact(8).zip(d.chunks_exact_mut(4)) {
                    let r = u16::from_le_bytes([sp[0], sp[1]]);
                    let g = u16::from_le_bytes([sp[2], sp[3]]);
                    let b = u16::from_le_bytes([sp[4], sp[5]]);
                    dp[0] = f16_to_srgb_u8(r);
                    dp[1] = f16_to_srgb_u8(g);
                    dp[2] = f16_to_srgb_u8(b);
                    dp[3] = 255;
                }
            }
        }
        _ => {}
    }
}

fn write_ppm_thumbnail(
    rgba: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    path: &Path,
) -> std::io::Result<()> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || rgba.len() < src_w * src_h * 4 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid image buffer"));
    }
    let header = format!("P6\n{dst_w} {dst_h}\n255\n");
    let mut out = Vec::with_capacity(header.len() + dst_w * dst_h * 3);
    out.extend_from_slice(header.as_bytes());
    for dy in 0..dst_h {
        let sy = (dy * src_h) / dst_h;
        let row = sy * src_w * 4;
        for dx in 0..dst_w {
            let sx = (dx * src_w) / dst_w;
            let px = row + sx * 4;
            out.extend_from_slice(&rgba[px..px + 3]);
        }
    }
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    std::fs::write(&tmp, &out)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/host/recorder.rs"]
mod tests;
