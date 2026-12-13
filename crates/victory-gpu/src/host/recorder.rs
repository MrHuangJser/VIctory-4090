//! Low-overhead direct GPU back-buffer video recorder (`VICTORY_GPU_RECORD=<path.mp4>`).
//!
//! Captures the exact swap-chain back buffer rendered by D3D12 (after any
//! upscaling, composition, and HUD overlay) while keeping both GPU and CPU
//! perturbation near zero:
//!
//! 1. **Main graphics queue (~15 µs VRAM-to-VRAM only)**: instead of stalling
//!    the direct graphics queue with a 14.75 MB/frame PCIe RGBA readback copy,
//!    [`GpuRecorder::record_frame`] records a single VRAM-to-VRAM `CopyResource`
//!    into a per-slot staging texture and transitions it to `COMMON`.
//! 2. **Asynchronous compute queue (NV12 pack + DMA readback)**: the background
//!    `victory-record` thread waits on the main queue fence via GPU-side
//!    `ID3D12CommandQueue::Wait` on a dedicated `D3D12_COMMAND_LIST_TYPE_COMPUTE`
//!    queue, then executes a pre-recorded static command list that packs the
//!    back buffer into tightly contiguous BT.709 **NV12** (`W * H * 3 / 2` =
//!    5.53 MB at 1440p, **-62.5% PCIe and RAM bandwidth** vs RGBA) and copies it
//!    into a persistently mapped `READBACK` buffer.
//! 3. **Zero-copy pipe write + strict non-title CCD isolation**: both the
//!    `victory-record` thread and the spawned `ffmpeg` child process are
//!    constrained to the non-title worker CCD at `BELOW_NORMAL` priority via
//!    [`crate::cores::keep_low_priority_off_title`] and
//!    [`crate::cores::pin_child_process_off_title`], streaming the mapped NV12
//!    buffer straight to `ffmpeg` (`hevc_nvenc` by default, or `h264_nvenc` /
//!    `libx264`) without intermediate full-frame CPU copies.
//!
//! Environment switches:
//! - `VICTORY_GPU_RECORD=<file.mp4>`: enables GPU back-buffer recording to an
//!   off-repo path (checked against the repository root).
//! - `VICTORY_GPU_RECORD_TRIGGER=<file>`: optional gate file. Frames are
//!   recorded only while the file exists; removing it flushes in-flight
//!   readbacks and finalises the `.mp4` immediately.
//! - `VICTORY_GPU_RECORD_CODEC=<hevc|h264>`: hardware NVENC codec (default
//!   `hevc` -> `hevc_nvenc -tag:v hvc1`; `h264` -> `h264_nvenc`).
//! - `VICTORY_GPU_RECORD_CQ=<0|14..34>`: NVENC constant quality (`0` enables
//!   true lossless `-tune lossless -rc constqp -qp 0`; otherwise clamped to
//!   `14..=34`, default `22` for HEVC, `20` for H.264).
//! - `VICTORY_GPU_RECORD_LOSSLESS=1`: forces true lossless NVENC encoding
//!   (equivalent to `VICTORY_GPU_RECORD_CQ=0`).
//! - `VICTORY_GPU_RECORD_FPS=<15..120>`: output CFR framerate (default `60`).

use std::io::Write;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::System::Threading::CreateEventW;
use windows::core::Interface;

use super::{compile, name, transition};

const SLOTS: usize = 6;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// True while the background NVENC/ffmpeg video pipe is actively recording.
static RECORDING_LIVE: AtomicBool = AtomicBool::new(false);

/// Returns whether direct GPU back-buffer video recording is currently active.
pub(crate) fn is_recording() -> bool {
    RECORDING_LIVE.load(Ordering::Relaxed)
}

/// Resolves `VICTORY_GPU_RECORD` to an `.mp4` path: when given a directory
/// (existing folder, trailing slash, or path without a video extension),
/// generates a unique timestamped `victory-rec-YYYYMMDD-HHMMSS-<pid>.mp4` inside it.
fn resolve_output_path(trimmed: &str) -> PathBuf {
    let p = PathBuf::from(trimmed);
    let has_video_ext = p
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "mp4" | "mkv" | "mov"));
    if has_video_ext && !p.is_dir() {
        return p;
    }
    let stamp = local_timestamp_compact();
    let pid = std::process::id();
    p.join(format!("victory-rec-{stamp}-{pid}.mp4"))
}

fn local_timestamp_compact() -> String {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: plain POD struct filled by Win32 `GetLocalTime`.
    let st = unsafe {
        let mut st: SYSTEMTIME = std::mem::zeroed();
        GetLocalTime(&mut st);
        st
    };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    )
}

/// Compute shader that packs a swap-chain back buffer (`RGBA8`/`BGRA8`/
/// `R10G10B10A2`/`R16G16B16A16_FLOAT`) into tightly contiguous BT.709
/// TV-range NV12 (`Y` plane `W * H` followed by interleaved `UV` plane
/// `W * (H / 2)`). Each thread handles a 4x2 pixel tile so all Y and UV
/// stores are naturally 4-byte aligned and conflict-free.
const NV12_PACK_HLSL: &str = r#"
#define RS "RootFlags(0), RootConstants(num32BitConstants=3, b0), DescriptorTable(SRV(t0)), UAV(u0)"
cbuffer Params : register(b0) {
    uint width;
    uint height;
    uint flags;
};
Texture2D<float4> src : register(t0);
RWByteAddressBuffer dst : register(u0);

float3 to_srgb(float3 c) {
    c = saturate(c);
    float3 lo = c * 12.92;
    float3 hi = 1.055 * pow(max(c, 1e-6), 1.0 / 2.4) - 0.055;
    return lerp(hi, lo, step(c, 0.0031308));
}

float3 load_rgb(uint x, uint y) {
    float3 c = src.Load(int3(x, y, 0)).rgb;
    if ((flags & 1u) != 0u) {
        c = to_srgb(c);
    }
    return saturate(c);
}

uint rgb_to_y(float3 c) {
    float y = 16.0 + 219.0 * dot(c, float3(0.2126, 0.7152, 0.0722));
    return (uint)clamp(round(y), 16.0, 235.0);
}

uint2 rgb_to_uv(float3 c) {
    float u = 128.0 + 224.0 * dot(c, float3(-0.114572, -0.385428, 0.5));
    float v = 128.0 + 224.0 * dot(c, float3(0.5, -0.454153, -0.045847));
    return uint2(
        (uint)clamp(round(u), 16.0, 240.0),
        (uint)clamp(round(v), 16.0, 240.0)
    );
}

[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint x0 = id.x * 4u;
    uint y0 = id.y * 2u;
    if (x0 >= width || y0 >= height) return;

    float3 p00 = load_rgb(x0 + 0u, y0 + 0u);
    float3 p10 = load_rgb(x0 + 1u, y0 + 0u);
    float3 p20 = load_rgb(x0 + 2u, y0 + 0u);
    float3 p30 = load_rgb(x0 + 3u, y0 + 0u);

    float3 p01 = load_rgb(x0 + 0u, y0 + 1u);
    float3 p11 = load_rgb(x0 + 1u, y0 + 1u);
    float3 p21 = load_rgb(x0 + 2u, y0 + 1u);
    float3 p31 = load_rgb(x0 + 3u, y0 + 1u);

    uint y_row0 = rgb_to_y(p00)
        | (rgb_to_y(p10) << 8)
        | (rgb_to_y(p20) << 16)
        | (rgb_to_y(p30) << 24);
    uint y_row1 = rgb_to_y(p01)
        | (rgb_to_y(p11) << 8)
        | (rgb_to_y(p21) << 16)
        | (rgb_to_y(p31) << 24);

    dst.Store(y0 * width + x0, y_row0);
    dst.Store((y0 + 1u) * width + x0, y_row1);

    uint2 uv0 = rgb_to_uv(0.25 * (p00 + p10 + p01 + p11));
    uint2 uv1 = rgb_to_uv(0.25 * (p20 + p30 + p21 + p31));
    uint uv_pack = uv0.x | (uv0.y << 8) | (uv1.x << 16) | (uv1.y << 24);
    dst.Store(width * height + (y0 >> 1) * width + x0, uv_pack);
}
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordCodec {
    Hevc,
    H264,
}

impl RecordCodec {
    fn parse(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("h264") | Some("avc") | Some("264") => Self::H264,
            _ => Self::Hevc,
        }
    }
}

struct RecordConfig {
    output: PathBuf,
    trigger: Option<PathBuf>,
    codec: RecordCodec,
    cq: u32,
    fps: u32,
    skip_intro: bool,
}

pub(super) fn is_inside_repo(path: &Path) -> bool {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let norm = |p: &Path| -> String {
        p.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    };
    let target = norm(&abs);
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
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
        let output = resolve_output_path(&trimmed);
        if is_inside_repo(&output) {
            tracing::warn!(path = %output.display(), "gpu_record disabled: output path must lie outside the repository");
            return None;
        }
        let trigger = std::env::var_os("VICTORY_GPU_RECORD_TRIGGER")
            .map(|v| v.to_string_lossy().trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let codec = RecordCodec::parse(std::env::var("VICTORY_GPU_RECORD_CODEC").ok().as_deref());
        let default_cq = match codec {
            RecordCodec::Hevc => 22,
            RecordCodec::H264 => 20,
        };
        let lossless_env = std::env::var_os("VICTORY_GPU_RECORD_LOSSLESS")
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        let cq = if lossless_env {
            0
        } else {
            match std::env::var("VICTORY_GPU_RECORD_CQ")
                .ok()
                .and_then(|v| v.trim().parse::<u32>().ok())
            {
                Some(0) => 0,
                Some(n) => n.clamp(14, 34),
                None => default_cq,
            }
        };
        let fps = std::env::var("VICTORY_GPU_RECORD_FPS")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(60)
            .clamp(15, 120);
        let skip_intro = crate::toggled!("VICTORY_GPU_RECORD_SKIP_INTRO");
        tracing::info!(
            output = %output.display(),
            trigger = ?trigger,
            ?codec,
            cq,
            fps,
            skip_intro,
            "gpu_record: configured async NV12 GPU back-buffer recording"
        );
        Some(RecordConfig { output, trigger, codec, cq, fps, skip_intro })
    })
    .as_ref()
}

/// Shared NV12 compute pipeline state compiled once when recording is active.
struct PackPass {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

fn pack_pass(device: &ID3D12Device) -> Option<&'static PackPass> {
    static PASS: OnceLock<Option<PackPass>> = OnceLock::new();
    PASS.get_or_init(|| {
        let code = match compile(NV12_PACK_HLSL, windows::core::s!("main"), windows::core::s!("cs_5_1")) {
            Ok(code) => code,
            Err(error) => {
                tracing::warn!(%error, "gpu_record: failed to compile NV12 pack shader");
                return None;
            }
        };
        // SAFETY: `code` is valid DXBC carrying an embedded root signature.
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
            name(&pso, || "victory: gpu_record nv12 pack".into());
            Some(PackPass { root, pso })
        }
    })
    .as_ref()
}

/// Aligned NV12 frame dimensions (width multiple of 4, height multiple of 2)
/// and exact byte length (`enc_w * enc_h * 3 / 2`).
fn nv12_dimensions(width: u32, height: u32) -> Option<(u32, u32, usize)> {
    let enc_w = width & !3;
    let enc_h = height & !1;
    if enc_w < 16 || enc_h < 16 {
        return None;
    }
    let bytes = (enc_w as usize).checked_mul(enc_h as usize)?.checked_mul(3)? / 2;
    Some((enc_w, enc_h, bytes))
}

/// Resource creation format and SRV view format for `gpu_src`.
/// sRGB back buffers use the matching `TYPELESS` texture + `UNORM` SRV so the
/// shader reads already-gamma-encoded RGB directly without hardware linearisation.
fn staging_formats(format: DXGI_FORMAT) -> (DXGI_FORMAT, DXGI_FORMAT, u32) {
    match format {
        DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => (DXGI_FORMAT_R8G8B8A8_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM, 0),
        DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => (DXGI_FORMAT_B8G8R8A8_TYPELESS, DXGI_FORMAT_B8G8R8A8_UNORM, 0),
        DXGI_FORMAT_R16G16B16A16_FLOAT => (format, format, 1),
        _ => (format, format, 0),
    }
}

struct SlotBuf {
    gpu_src: ID3D12Resource,
    _gpu_nv12: ID3D12Resource,
    readback: ID3D12Resource,
    _srv_heap: ID3D12DescriptorHeap,
    _rec_alloc: ID3D12CommandAllocator,
    rec_list: ID3D12CommandList,
    ptr: *const u8,
    src_width: u32,
    src_height: u32,
    enc_width: u32,
    enc_height: u32,
    nv12_bytes: usize,
    format: DXGI_FORMAT,
    in_use: AtomicBool,
}

// SAFETY: D3D12 COM objects are free-threaded; `ptr` stays persistently mapped
// until `Drop` (which runs only after all in-flight jobs release `Arc<SlotBuf>`);
// access to `gpu_src`, `readback`, and `rec_list` is synchronised by `in_use`
// and D3D12 fences.
unsafe impl Send for SlotBuf {}
// SAFETY: see `Send` above.
unsafe impl Sync for SlotBuf {}

impl Drop for SlotBuf {
    fn drop(&mut self) {
        // SAFETY: unmapping a persistently mapped readback resource on drop.
        unsafe {
            self.readback.Unmap(0, None);
        }
    }
}

impl SlotBuf {
    fn new(
        device: &ID3D12Device,
        pass: &PackPass,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Option<Arc<Self>> {
        let (enc_width, enc_height, nv12_bytes) = nv12_dimensions(width, height)?;
        let buf_bytes = (nv12_bytes as u64).next_multiple_of(256);
        let (tex_fmt, srv_fmt, shader_flags) = staging_formats(format);

        let default_heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let readback_heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let tex_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(width),
            Height: height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: tex_fmt,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_NONE,
            ..Default::default()
        };
        let gpu_nv12_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: buf_bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let rb_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: buf_bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_NONE,
            ..Default::default()
        };

        // SAFETY: creating dedicated per-slot staging texture, NV12 UAV buffer,
        // readback buffer, SRV descriptor heap, and pre-recorded compute command list.
        unsafe {
            let mut gpu_src: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &default_heap,
                    D3D12_HEAP_FLAG_NONE,
                    &tex_desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut gpu_src,
                )
                .ok()?;
            let gpu_src = gpu_src?;
            name(&gpu_src, || "victory: gpu_record staging tex".into());

            let mut gpu_nv12: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &default_heap,
                    D3D12_HEAP_FLAG_NONE,
                    &gpu_nv12_desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut gpu_nv12,
                )
                .ok()?;
            let gpu_nv12 = gpu_nv12?;
            name(&gpu_nv12, || "victory: gpu_record nv12 gpu".into());

            let mut readback: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &readback_heap,
                    D3D12_HEAP_FLAG_NONE,
                    &rb_desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut readback,
                )
                .ok()?;
            let readback = readback?;
            name(&readback, || "victory: gpu_record nv12 readback".into());

            let mut mapped = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut mapped)).ok()?;
            if mapped.is_null() {
                readback.Unmap(0, None);
                return None;
            }

            let srv_heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 1,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .ok()?;
            let srv_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: srv_fmt,
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                        PlaneSlice: 0,
                        ResourceMinLODClamp: 0.0,
                    },
                },
            };
            device.CreateShaderResourceView(
                &gpu_src,
                Some(&srv_desc),
                srv_heap.GetCPUDescriptorHandleForHeapStart(),
            );

            // Pre-record the static compute + DMA readback command list once per
            // slot so runtime dispatch has near-zero CPU overhead.
            let rec_alloc: ID3D12CommandAllocator = device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COMPUTE)
                .ok()?;
            let rec_gfx: ID3D12GraphicsCommandList = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COMPUTE, &rec_alloc, Some(&pass.pso))
                .ok()?;

            rec_gfx.ResourceBarrier(&[
                transition(
                    &gpu_src,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                ),
                transition(
                    &gpu_nv12,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                ),
            ]);
            rec_gfx.SetComputeRootSignature(&pass.root);
            rec_gfx.SetDescriptorHeaps(&[Some(srv_heap.clone())]);
            let params = [enc_width, enc_height, shader_flags];
            rec_gfx.SetComputeRoot32BitConstants(0, params.len() as u32, params.as_ptr().cast(), 0);
            rec_gfx.SetComputeRootDescriptorTable(1, srv_heap.GetGPUDescriptorHandleForHeapStart());
            rec_gfx.SetComputeRootUnorderedAccessView(2, gpu_nv12.GetGPUVirtualAddress());
            rec_gfx.Dispatch(enc_width.div_ceil(32), enc_height.div_ceil(16), 1);

            rec_gfx.ResourceBarrier(&[transition(
                &gpu_nv12,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            rec_gfx.CopyBufferRegion(&readback, 0, &gpu_nv12, 0, nv12_bytes as u64);
            rec_gfx.ResourceBarrier(&[
                transition(
                    &gpu_nv12,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_COMMON,
                ),
                transition(
                    &gpu_src,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    D3D12_RESOURCE_STATE_COMMON,
                ),
            ]);
            rec_gfx.Close().ok()?;
            let rec_list: ID3D12CommandList = rec_gfx.cast().ok()?;

            Some(Arc::new(Self {
                gpu_src,
                _gpu_nv12: gpu_nv12,
                readback,
                _srv_heap: srv_heap,
                _rec_alloc: rec_alloc,
                rec_list,
                ptr: mapped.cast::<u8>() as *const u8,
                src_width: width,
                src_height: height,
                enc_width,
                enc_height,
                nv12_bytes,
                format,
                in_use: AtomicBool::new(false),
            }))
        }
    }
}

/// Handle returned by [`GpuRecorder::record_frame`] until the main command list
/// is executed and its fence value is passed to [`GpuRecorder::submitted`].
pub(crate) struct PendingFrame {
    slot: Arc<SlotBuf>,
    record_video: bool,
    snapshot: Option<PathBuf>,
}

enum WorkerMsg {
    Frame {
        slot: Arc<SlotBuf>,
        main_flown: u64,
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

/// Minimum draws in a single presented frame that distinguishes real 3D
/// gameplay/cutscene rendering from 2D boot logos, Bink intro videos, and
/// static loading splash screens (which issue `< 50` draws/frame).
const WORLD_DRAW_THRESHOLD: u64 = 200;

/// Latches true on the first presented frame that renders at least
/// [`WORLD_DRAW_THRESHOLD`] draws so `VICTORY_GPU_RECORD_SKIP_INTRO=1` skips
/// intro videos and loading splashes cleanly without cutting later dark fades.
fn intro_gate_ready(
    skip_intro: bool,
    world_started: &mut bool,
    prev_drawn: &mut u64,
    total_drawn: u64,
) -> (bool, u64) {
    let delta = total_drawn.saturating_sub(*prev_drawn);
    *prev_drawn = total_drawn;
    if !skip_intro || *world_started {
        return (true, delta);
    }
    if delta >= WORLD_DRAW_THRESHOLD {
        *world_started = true;
        return (true, delta);
    }
    (false, delta)
}

/// Present-side low-overhead direct GPU back-buffer recorder attached to
/// [`super::Presenter`].
pub(crate) struct GpuRecorder {
    cfg: Option<&'static RecordConfig>,
    slots: [Option<Arc<SlotBuf>>; SLOTS],
    next_slot: usize,
    tx: Option<mpsc::Sender<WorkerMsg>>,
    worker: Option<std::thread::JoinHandle<()>>,
    gate: GateState,
    last_gate_check: Instant,
    dropped: Arc<AtomicU64>,
    world_started: bool,
    prev_drawn: u64,
}

impl GpuRecorder {
    pub(crate) fn new(device: &ID3D12Device, main_fence: &ID3D12Fence) -> Self {
        let cfg = config();
        let dropped = Arc::new(AtomicU64::new(0));
        let (tx, worker, gate) = if let Some(c) = cfg {
            // Create a dedicated async compute queue + fence only when
            // recording is explicitly configured; zero overhead otherwise.
            // SAFETY: creating an independent compute queue and fence on the live host device.
            let async_gpu = unsafe {
                let queue: Option<ID3D12CommandQueue> = device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                        Type: D3D12_COMMAND_LIST_TYPE_COMPUTE,
                        Priority: D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0,
                        Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
                        NodeMask: 0,
                    })
                    .ok();
                let fence: Option<ID3D12Fence> = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok();
                queue.zip(fence)
            };
            if let Some((rec_queue, rec_fence)) = async_gpu {
                name(&rec_queue, || "victory: gpu_record async compute queue".into());
                let (tx, rx) = mpsc::channel();
                let main_fence_clone = main_fence.clone();
                let out_path = c.output.clone();
                let codec = c.codec;
                let cq = c.cq;
                let fps = c.fps;
                let dropped_bg = dropped.clone();
                let handle = std::thread::Builder::new()
                    .name("victory-record".into())
                    .spawn(move || {
                        encoder_thread(
                            rx,
                            main_fence_clone,
                            rec_queue,
                            rec_fence,
                            out_path,
                            codec,
                            cq,
                            fps,
                            dropped_bg,
                        )
                    })
                    .ok();
                let initial_gate = if c.trigger.is_some() { GateState::Idle } else { GateState::Active };
                (handle.as_ref().map(|_| tx), handle, initial_gate)
            } else {
                tracing::warn!("gpu_record: failed to create async compute queue/fence; recording disabled");
                (None, None, GateState::Finished)
            }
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
            world_started: false,
            prev_drawn: crate::draw::drawn(),
        }
    }

    fn poll_gate(&mut self) -> (bool, Option<PathBuf>) {
        let Some(cfg) = self.cfg else { return (false, None) };
        if self.gate == GateState::Finished {
            return (false, None);
        }
        let Some(trigger) = cfg.trigger.as_ref() else {
            let was_started = self.world_started;
            let (ready, delta) = intro_gate_ready(
                cfg.skip_intro,
                &mut self.world_started,
                &mut self.prev_drawn,
                crate::draw::drawn(),
            );
            if ready && cfg.skip_intro && !was_started {
                tracing::info!(
                    draws = delta,
                    output = %cfg.output.display(),
                    "gpu_record: first 3D world frame detected, starting gameplay capture (VICTORY_GPU_RECORD_SKIP_INTRO=1)"
                );
            }
            return (ready, None);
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
                tracing::info!(output = %cfg.output.display(), "gpu_record: trigger active, starting async NV12 GPU capture");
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

    /// Records a ~15 µs VRAM-to-VRAM `CopyResource` of `back` (currently in
    /// `COPY_DEST`) into a free staging slot, leaving `back` in `COPY_DEST` and
    /// `slot.gpu_src` in `COMMON` for the async compute queue to pack to NV12.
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
        if !supports_format(format) || nv12_dimensions(width, height).is_none() {
            return None;
        }

        // Pick a free slot without ever blocking the present thread.
        let mut chosen = None;
        for step in 0..SLOTS {
            let idx = (self.next_slot + step) % SLOTS;
            let free = self.slots[idx]
                .as_ref()
                .is_none_or(|s| !s.in_use.load(Ordering::Acquire));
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
            Some(s) => s.src_width != width || s.src_height != height || s.format != format,
            None => true,
        };
        if need_alloc {
            let pass = pack_pass(device)?;
            self.slots[idx] = SlotBuf::new(device, pass, width, height, format);
        }
        let slot = self.slots[idx].as_ref()?;
        slot.in_use.store(true, Ordering::Release);

        // SAFETY: `back` is in `COPY_DEST`, `slot.gpu_src` is in `COMMON`
        // (implicitly promoted to `COPY_DEST` on copy), dimensions & typeless
        // family match, and `list` is open. Both resources are kept alive via
        // `PendingFrame` -> `WorkerMsg` until the async compute queue finishes.
        unsafe {
            crate::barstat::rb(list, &[transition(
                back,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.CopyResource(&slot.gpu_src, back);
            crate::barstat::rb(list, &[
                transition(
                    back,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                ),
                transition(
                    &slot.gpu_src,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COMMON,
                ),
            ]);
        }
        Some(PendingFrame { slot: slot.clone(), record_video, snapshot })
    }

    /// Hands the submitted main-queue fence value to the background recorder
    /// thread so its async compute queue can GPU-wait and pack NV12.
    pub(crate) fn submitted(&mut self, pending: PendingFrame, main_flown: u64) {
        if let Some(tx) = &self.tx {
            if tx
                .send(WorkerMsg::Frame {
                    slot: pending.slot.clone(),
                    main_flown,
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
    stdin: ChildStdin,
    width: u32,
    height: u32,
}

fn ffmpeg_args_nvenc(
    codec: RecordCodec,
    size: &str,
    fps_s: &str,
    cq_s: &str,
    out_s: &str,
) -> Vec<String> {
    let mut args: Vec<String> = [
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
        "nv12",
        "-s",
        size,
        "-color_range",
        "tv",
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-use_wallclock_as_timestamps",
        "1",
        "-i",
        "pipe:0",
        "-fps_mode",
        "cfr",
        "-r",
        fps_s,
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let lossless = cq_s == "0";
    match codec {
        RecordCodec::Hevc => {
            if lossless {
                args.extend(
                    [
                        "-c:v",
                        "hevc_nvenc",
                        "-preset",
                        "p4",
                        "-tune",
                        "lossless",
                        "-rc",
                        "constqp",
                        "-qp",
                        "0",
                        "-tag:v",
                        "hvc1",
                    ]
                    .into_iter()
                    .map(str::to_owned),
                );
            } else {
                args.extend(
                    [
                        "-c:v",
                        "hevc_nvenc",
                        "-preset",
                        "p4",
                        "-bf",
                        "0",
                        "-rc",
                        "vbr",
                        "-cq",
                        cq_s,
                        "-b:v",
                        "0",
                        "-maxrate",
                        "48M",
                        "-bufsize",
                        "96M",
                        "-tag:v",
                        "hvc1",
                    ]
                    .into_iter()
                    .map(str::to_owned),
                );
            }
        }
        RecordCodec::H264 => {
            if lossless {
                args.extend(
                    [
                        "-c:v",
                        "h264_nvenc",
                        "-preset",
                        "p4",
                        "-tune",
                        "lossless",
                        "-rc",
                        "constqp",
                        "-qp",
                        "0",
                    ]
                    .into_iter()
                    .map(str::to_owned),
                );
            } else {
                args.extend(
                    [
                        "-c:v",
                        "h264_nvenc",
                        "-preset",
                        "p4",
                        "-bf",
                        "0",
                        "-rc",
                        "vbr",
                        "-cq",
                        cq_s,
                        "-b:v",
                        "0",
                        "-maxrate",
                        "40M",
                        "-bufsize",
                        "80M",
                    ]
                    .into_iter()
                    .map(str::to_owned),
                );
            }
        }
    }
    args.extend(["-movflags", "+faststart", out_s].into_iter().map(str::to_owned));
    args
}

fn spawn_ffmpeg(
    output: &Path,
    width: u32,
    height: u32,
    codec: RecordCodec,
    cq: u32,
    fps: u32,
) -> Option<FfmpegPipe> {
    if let Some(parent) = output.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let size = format!("{width}x{height}");
    let cq_s = cq.to_string();
    let fps_s = fps.to_string();
    let out_s = output.to_string_lossy().into_owned();

    let try_spawn = |args: &[String]| -> Option<FfmpegPipe> {
        let mut child = Command::new("ffmpeg")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .ok()?;
        crate::cores::pin_child_process_off_submit(child.as_raw_handle(), "ffmpeg");
        let stdin = child.stdin.take()?;
        Some(FfmpegPipe { child, stdin, width, height })
    };

    let primary_args = ffmpeg_args_nvenc(codec, &size, &fps_s, &cq_s, &out_s);
    if let Some(pipe) = try_spawn(&primary_args) {
        let encoder = match codec {
            RecordCodec::Hevc => "hevc_nvenc",
            RecordCodec::H264 => "h264_nvenc",
        };
        tracing::info!(
            width,
            height,
            fps,
            cq,
            encoder,
            pix_fmt = "nv12",
            path = %output.display(),
            "gpu_record: encoder started"
        );
        RECORDING_LIVE.store(true, Ordering::Relaxed);
        return Some(pipe);
    }

    // Fallback: software x264 if NVENC spawn fails.
    let sw_args: Vec<String> = [
        "-nostdin",
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "nv12",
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
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let pipe = try_spawn(&sw_args);
    if pipe.is_some() {
        RECORDING_LIVE.store(true, Ordering::Relaxed);
        tracing::info!(
            width,
            height,
            fps,
            cq,
            encoder = "libx264",
            pix_fmt = "nv12",
            path = %output.display(),
            "gpu_record: encoder started (fallback)"
        );
    } else {
        tracing::warn!("gpu_record: failed to spawn ffmpeg encoder");
    }
    pipe
}

fn close_ffmpeg(pipe: &mut Option<FfmpegPipe>) {
    if let Some(mut p) = pipe.take() {
        RECORDING_LIVE.store(false, Ordering::Relaxed);
        let _ = p.stdin.flush();
        drop(p.stdin);
        let _ = p.child.wait();
    }
}

#[allow(clippy::too_many_arguments)]
fn encoder_thread(
    rx: mpsc::Receiver<WorkerMsg>,
    main_fence: ID3D12Fence,
    rec_queue: ID3D12CommandQueue,
    rec_fence: ID3D12Fence,
    output: PathBuf,
    codec: RecordCodec,
    cq: u32,
    fps: u32,
    dropped: Arc<AtomicU64>,
) {
    // Place `victory-record` off `victory-submit`'s dedicated core at
    // `BELOW_NORMAL` priority across all other cores so pipe I/O floats onto
    // idle logical cores instead of fighting saturated CCD1 list/refresh workers.
    crate::cores::keep_recorder_off_submit("victory-record");
    // SAFETY: creating a private auto-reset Win32 event owned by this thread.
    let event: HANDLE = unsafe { CreateEventW(None, false, false, None).unwrap_or_default() };
    let mut pipe: Option<FfmpegPipe> = None;
    let mut frames_written = 0u64;
    let mut rec_seq = 0u64;
    let mut failed = false;

    while let Ok(msg) = rx.recv() {
        match msg {
            WorkerMsg::Finish => break,
            WorkerMsg::Frame { slot, main_flown, record_video, snapshot } => {
                if failed && snapshot.is_none() {
                    slot.in_use.store(false, Ordering::Release);
                    continue;
                }
                rec_seq += 1;
                // SAFETY: GPU-side wait for main-queue VRAM staging copy, then
                // execute the slot's pre-recorded NV12 compute + DMA readback
                // command list on our private async compute queue and wait for
                // completion on our private event.
                let gpu_ok = unsafe {
                    let waited = main_flown == 0 || rec_queue.Wait(&main_fence, main_flown).is_ok();
                    if !waited {
                        false
                    } else {
                        rec_queue.ExecuteCommandLists(&[Some(slot.rec_list.clone())]);
                        if rec_queue.Signal(&rec_fence, rec_seq).is_err() {
                            false
                        } else {
                            let done = rec_fence.GetCompletedValue();
                            if done != u64::MAX && done < rec_seq {
                                if !event.is_invalid() && rec_fence.SetEventOnCompletion(rec_seq, event).is_ok() {
                                    super::wait_fence_watchdog(
                                        super::host().map(|h| &h.device),
                                        &rec_fence,
                                        rec_seq,
                                        event,
                                        "gpu_record_nv12",
                                    );
                                } else {
                                    while rec_fence.GetCompletedValue() < rec_seq {
                                        std::thread::sleep(Duration::from_micros(250));
                                    }
                                }
                            }
                            rec_fence.GetCompletedValue() != u64::MAX
                        }
                    }
                };
                if !gpu_ok {
                    slot.in_use.store(false, Ordering::Release);
                    failed = true;
                    tracing::warn!("gpu_record: async compute NV12 pack/readback failed; stopping capture");
                    continue;
                }

                // SAFETY: `rec_fence >= rec_seq` completed so `slot.ptr` holds
                // `slot.nv12_bytes` of tightly packed BT.709 NV12 pixels.
                let nv12 = unsafe { std::slice::from_raw_parts(slot.ptr, slot.nv12_bytes) };

                if let Some(snap_path) = snapshot {
                    if let Err(e) = write_ppm_thumbnail_nv12(
                        nv12,
                        slot.enc_width as usize,
                        slot.enc_height as usize,
                        320,
                        180,
                        &snap_path,
                    ) {
                        tracing::warn!(path = %snap_path.display(), error = %e, "gpu_record: snapshot write failed");
                    } else {
                        tracing::info!(path = %snap_path.display(), "gpu_record: snapshot captured");
                    }
                }

                if record_video && !failed {
                    if pipe
                        .as_ref()
                        .is_some_and(|p| p.width != slot.enc_width || p.height != slot.enc_height)
                    {
                        close_ffmpeg(&mut pipe);
                    }
                    if pipe.is_none() {
                        pipe = spawn_ffmpeg(&output, slot.enc_width, slot.enc_height, codec, cq, fps);
                        if pipe.is_none() {
                            failed = true;
                        }
                    }
                    if let Some(p) = pipe.as_mut() {
                        // Zero-copy write directly from mapped readback NV12 to ffmpeg stdin.
                        if p.stdin.write_all(nv12).is_err() {
                            tracing::warn!("gpu_record: ffmpeg stdin closed early");
                            close_ffmpeg(&mut pipe);
                            failed = true;
                        } else {
                            frames_written += 1;
                        }
                    }
                }

                slot.in_use.store(false, Ordering::Release);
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
fn nv12_pixel_to_rgb(y: u8, u: u8, v: u8) -> [u8; 3] {
    let yf = (f32::from(y) - 16.0) * (255.0 / 219.0);
    let uf = (f32::from(u) - 128.0) * (255.0 / 224.0);
    let vf = (f32::from(v) - 128.0) * (255.0 / 224.0);
    let r = (yf + 1.5748 * vf).round().clamp(0.0, 255.0) as u8;
    let g = (yf - 0.187324 * uf - 0.468124 * vf).round().clamp(0.0, 255.0) as u8;
    let b = (yf + 1.8556 * uf).round().clamp(0.0, 255.0) as u8;
    [r, g, b]
}

fn write_ppm_thumbnail_nv12(
    nv12: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    path: &Path,
) -> std::io::Result<()> {
    let y_size = src_w.saturating_mul(src_h);
    let total = y_size.saturating_add(y_size / 2);
    if src_w < 4 || src_h < 2 || dst_w == 0 || dst_h == 0 || nv12.len() < total {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid NV12 buffer",
        ));
    }
    let header = format!("P6\n{dst_w} {dst_h}\n255\n");
    let mut out = Vec::with_capacity(header.len() + dst_w * dst_h * 3);
    out.extend_from_slice(header.as_bytes());
    for dy in 0..dst_h {
        let sy = (dy * src_h) / dst_h;
        let y_row = sy * src_w;
        let uv_row = y_size + (sy >> 1) * src_w;
        for dx in 0..dst_w {
            let sx = (dx * src_w) / dst_w;
            let y = nv12[y_row + sx];
            let uv_idx = uv_row + (sx & !1);
            let u = nv12[uv_idx];
            let v = nv12[uv_idx + 1];
            out.extend_from_slice(&nv12_pixel_to_rgb(y, u, v));
        }
    }
    std::fs::write(path, out)
}

#[cfg(test)]
#[path = "../../tests/unit/host/recorder.rs"]
mod tests;
