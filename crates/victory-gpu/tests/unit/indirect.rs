use super::*;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::Interface;

const WORKER_CS: &str = r#"
#define RS "UAV(u0)"
RWByteAddressBuffer hits : register(u0);
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
uint prev;
hits.InterlockedAdd(0, 1, prev);
}
"#;

pub(crate) struct WarpHarness {
    pub(crate) device: ID3D12Device,
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    pub(crate) list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    submitted: u64,
    event: HANDLE,
    clamp: Clamp,
    worker: Clamp,
    /// Last, so given up last.
    _turn: std::sync::MutexGuard<'static, ()>,
}

/// The software adapter is one test's at a time. Two tests that compile
/// and run shaders on it at once (it is one device for the process) make
/// `d3d10warp.dll` (10.0.26100) crash now and then: access violations in
/// its own shader compiler, on its own worker threads, in 12% of runs of
/// all tests and 3% of runs of these alone on two threads; none in 100
/// runs one after the other.
pub(crate) fn warp_turn() -> std::sync::MutexGuard<'static, ()> {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TURN.lock().unwrap_or_else(|e| e.into_inner())
}

impl WarpHarness {
    pub(crate) fn new() -> Option<Self> {
        Self::on(true)
    }

    /// On the software adapter, or the first one (for measurements).
    pub(crate) fn on(software: bool) -> Option<Self> {
        let turn = warp_turn();
        // SAFETY: plain DXGI query and D3D12 test harness setup.
        unsafe {
            let factory: IDXGIFactory4 =
                CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).ok()?;
            let adapter: IDXGIAdapter = if software {
                factory.EnumWarpAdapter().ok()?
            } else {
                factory.EnumAdapters(0).ok()?
            };
            let desc = adapter.cast::<IDXGIAdapter1>().ok()?.GetDesc1().ok()?;
            if software != (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0) {
                return None;
            }
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).ok()?;
            let device = device?;
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .ok()?;
            let allocator: ID3D12CommandAllocator = device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .ok()?;
            let list: ID3D12GraphicsCommandList = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                .ok()?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
            let event = CreateEventW(None, false, false, None).ok()?;
            let clamp = make_for(&device).expect("clamp shader must compile on WARP");
            let worker = compile_cs(&device, WORKER_CS).expect("worker shader must compile");
            Some(Self {
                device,
                queue,
                allocator,
                list,
                fence,
                submitted: 0,
                event,
                clamp,
                worker,
                _turn: turn,
            })
        }
    }

    /// CPU-mapped L0 write-back buffer matching `Shadow`'s heap type.
    pub(crate) fn shared_buffer(&self, size: u64) -> (ID3D12Resource, *mut u8, u64) {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(4),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain buffer creation and persistent CPU mapping.
        unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
                .unwrap();
            let buffer = buffer.unwrap();
            buffer.Map(0, None, Some(&mut data)).unwrap();
            let gpu = buffer.GetGPUVirtualAddress();
            (buffer, data.cast(), gpu)
        }
    }

    /// Upload-heap (`GENERIC_READ`) buffer matching production upload rings.
    pub(crate) fn upload_buffer(&self, size: u64) -> (ID3D12Resource, *mut u8, u64) {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(4),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain upload buffer creation and persistent CPU mapping.
        unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut buffer,
                )
                .unwrap();
            let buffer = buffer.unwrap();
            buffer.Map(0, None, Some(&mut data)).unwrap();
            let gpu = buffer.GetGPUVirtualAddress();
            (buffer, data.cast(), gpu)
        }
    }

    /// Device-local `DEFAULT`-heap UAV scratch buffer.
    pub(crate) fn default_uav(&self, size: u64) -> ID3D12Resource {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(64 << 10),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain device-local buffer creation.
        unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
                .unwrap();
        }
        buffer.unwrap()
    }

    fn signature(&self, kind: u32, stride: u32) -> ID3D12CommandSignature {
        let arg = D3D12_INDIRECT_ARGUMENT_DESC {
            Type: D3D12_INDIRECT_ARGUMENT_TYPE(kind as i32),
            ..Default::default()
        };
        let desc = D3D12_COMMAND_SIGNATURE_DESC {
            ByteStride: stride,
            NumArgumentDescs: 1,
            pArgumentDescs: &arg,
            NodeMask: 0,
        };
        let mut sig: Option<ID3D12CommandSignature> = None;
        // SAFETY: valid single-argument command signature description.
        unsafe {
            self.device
                .CreateCommandSignature(&desc, None::<&ID3D12RootSignature>, &mut sig)
                .unwrap();
        }
        sig.unwrap()
    }

    pub(crate) fn submit_and_wait(&mut self) {
        self.submitted += 1;
        // SAFETY: closing, executing, waiting on fence, and resetting our list.
        unsafe {
            self.list.Close().unwrap();
            let cmd: ID3D12CommandList = self.list.cast().unwrap();
            self.queue.ExecuteCommandLists(&[Some(cmd)]);
            self.queue.Signal(&self.fence, self.submitted).unwrap();
            self.fence
                .SetEventOnCompletion(self.submitted, self.event)
                .unwrap();
            WaitForSingleObject(self.event, INFINITE);
            self.allocator.Reset().unwrap();
            self.list.Reset(&self.allocator, None).unwrap();
        }
    }
}

fn compile_cs(device: &ID3D12Device, source: &str) -> windows::core::Result<Clamp> {
    let code = crate::host::compile(source, s!("main"), s!("cs_5_1"))?;
    // SAFETY: the bytecode and its embedded root signature live through both calls.
    unsafe {
        let bytes = code.as_slice();
        let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes)?;
        let pso = device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: bytes.as_ptr().cast(),
                BytecodeLength: bytes.len(),
            },
            ..Default::default()
        })?;
        Ok(Clamp { root, pso })
    }
}

/// The compare of copies in the card's memory (`crate::host`), on the
/// software adapter. Told 1 it flags the pieces whose bytes are not
/// what was hashed last and leaves the hashes: a piece a shader changed
/// and a later one changed back then looks untouched, which is right
/// only if the piece was fetched after both. Told 2 (submissions sent
/// ahead with the relay, whose pieces are fetched flight by flight) it
/// stores the hash it made: each compare flags what changed since the
/// compare before it, also a change back.
#[test]
fn warp_card_compare_stores_the_hash_it_made_when_told() {
    let Some(gpu) = WarpHarness::new() else { return };
    check_card_compare(gpu);
}

#[test]
#[ignore = "requires a hardware D3D12 adapter"]
fn hardware_card_compare_stores_the_hash_it_made_when_told() {
    let gpu = WarpHarness::on(false).expect("a hardware D3D12 adapter");
    check_card_compare(gpu);
}

fn check_card_compare(mut warp: WarpHarness) {
    let compare = compile_cs(&warp.device, crate::host::CARD_COMPARE).expect("the card compare must compile");
    const PIECE: usize = 64 << 10;
    const PIECES: u32 = 3;
    let size = PIECE * PIECES as usize;
    let (_now, now_ptr, now_gpu) = warp.shared_buffer(size as u64);
    let (_hashes, _, hashes_gpu) = warp.shared_buffer(16 * u64::from(PIECES));
    let (_differs, differs_ptr, differs_gpu) = warp.shared_buffer(64);
    let content: Vec<u8> = (0..size).map(|i| (i * 31 + i / 251) as u8).collect();
    // SAFETY: the mapping holds `size` bytes.
    unsafe { std::ptr::copy_nonoverlapping(content.as_ptr(), now_ptr, size) };
    // One pass over the three pieces; what it left in `differs` (7s
    // where it stored nothing).
    let run = |warp: &mut WarpHarness, mode: u32| -> [u32; 3] {
        // SAFETY: our open list, live buffers, the compare's own root
        // signature; the mappings hold what is read and written.
        unsafe {
            for piece in 0..PIECES as usize {
                differs_ptr.cast::<u32>().add(piece).write_volatile(7);
            }
            warp.list.SetComputeRootSignature(&compare.root);
            warp.list.SetPipelineState(&compare.pso);
            let constants = [0u32, 0, size as u32, PIECES, 0, mode];
            warp.list.SetComputeRoot32BitConstants(0, 6, constants.as_ptr().cast(), 0);
            warp.list.SetComputeRootShaderResourceView(1, now_gpu);
            warp.list.SetComputeRootUnorderedAccessView(2, hashes_gpu);
            warp.list.SetComputeRootUnorderedAccessView(3, differs_gpu);
            warp.list.Dispatch(PIECES, 1, 1);
        }
        warp.submit_and_wait();
        // SAFETY: as above.
        let found = [0, 1, 2].map(|piece| unsafe { differs_ptr.cast::<u32>().add(piece).read_volatile() });
        if mode == 0 {
            return found;
        }
        // Above the flag, the hash: as `host::torn` makes it of the bytes.
        for (piece, d) in found.iter().enumerate() {
            // SAFETY: inside the mapping, which the card has read.
            let bytes = unsafe { std::slice::from_raw_parts(now_ptr.add(piece * PIECE).cast_const(), PIECE) };
            assert_eq!(d >> 1, crate::host::piece_hash(bytes), "piece {piece}");
        }
        found.map(|d| d & 1)
    };
    let at = PIECE + 1234;
    // SAFETY (each): inside the mapping.
    let set = |value: u8| unsafe { now_ptr.add(at).write_volatile(value) };
    // 0: the hashes are stored, nothing is flagged.
    assert_eq!(run(&mut warp, 0), [7, 7, 7]);
    assert_eq!(run(&mut warp, 1), [0, 0, 0]);
    // A change in the second piece: flagged, and with 1 flagged again
    // (the hash stays the old one).
    set(content[at] ^ 0x40);
    assert_eq!(run(&mut warp, 1), [0, 1, 0]);
    assert_eq!(run(&mut warp, 1), [0, 1, 0]);
    // Changed back: with 1 the piece looks untouched.
    set(content[at]);
    assert_eq!(run(&mut warp, 1), [0, 0, 0]);
    // With 2 the change is flagged once, and the hash is the new one.
    set(content[at] ^ 0x40);
    assert_eq!(run(&mut warp, 2), [0, 1, 0]);
    assert_eq!(run(&mut warp, 2), [0, 0, 0]);
    // Changed back: flagged, where 1 saw nothing.
    set(content[at]);
    assert_eq!(run(&mut warp, 2), [0, 1, 0]);
    assert_eq!(run(&mut warp, 2), [0, 0, 0]);
}

/// [`crate::host::CARD_COMPARE_BATCH`] produces bit-exact identical
/// `differs` dwords (hash + flag) and stored `hashes` to
/// [`crate::host::CARD_COMPARE`] across modes 0/1/2, non-zero `skew`,
/// scattered non-contiguous pieces, and non-zero `job_base`.
#[test]
fn warp_card_compare_batch_matches_single_pass() {
    let Some(mut warp) = WarpHarness::new() else {
        return;
    };
    let single = compile_cs(&warp.device, crate::host::CARD_COMPARE).expect("CARD_COMPARE must compile");
    let batch = compile_cs(&warp.device, crate::host::CARD_COMPARE_BATCH).expect("CARD_COMPARE_BATCH must compile");
    const PIECE: usize = 64 << 10;
    const PIECES: u32 = 6;
    const SKEW: u32 = 4096;
    let size = PIECE * (PIECES as usize - 1);
    let (_now, now_ptr, now_gpu) = warp.shared_buffer(size as u64);
    let (_h_single, h_single_ptr, h_single_gpu) = warp.shared_buffer(16 * u64::from(PIECES));
    let (_h_batch, h_batch_ptr, h_batch_gpu) = warp.shared_buffer(16 * u64::from(PIECES));
    let (_d_single, d_single_ptr, d_single_gpu) = warp.shared_buffer(256);
    let (_d_batch, d_batch_ptr, d_batch_gpu) = warp.shared_buffer(256);
    let (_jobs, jobs_ptr, jobs_gpu) = warp.upload_buffer(256);
    let content: Vec<u8> = (0..size).map(|i| ((i * 53) ^ (i >> 7) ^ 0xA5) as u8).collect();
    // SAFETY: mappings hold the respective byte sizes.
    unsafe { std::ptr::copy_nonoverlapping(content.as_ptr(), now_ptr, size) };
    let scattered: &[(u32, u32)] = &[(0, 2), (2, 0), (4, 5), (5, 3), (1, 1)];
    let dup_mode0: &[(u32, u32)] = &[(0, 0), (2, 1), (2, 2), (5, 3)];
    let job_base_entries = 3u32;
    let run_both = |warp: &mut WarpHarness, pairs: &[(u32, u32)], mode: u32| {
        // SAFETY: open list, live buffers, exact root signatures.
        unsafe {
            for slot in 0..8usize {
                d_single_ptr.cast::<u32>().add(slot).write_volatile(0xDEAD_BEEF);
                d_batch_ptr.cast::<u32>().add(slot).write_volatile(0xDEAD_BEEF);
            }
            warp.list.SetComputeRootSignature(&single.root);
            warp.list.SetPipelineState(&single.pso);
            warp.list.SetComputeRootShaderResourceView(1, now_gpu);
            warp.list.SetComputeRootUnorderedAccessView(2, h_single_gpu);
            warp.list.SetComputeRootUnorderedAccessView(3, d_single_gpu);
            for &(piece, out_slot) in pairs {
                let constants = [piece, SKEW, size as u32, 1u32, out_slot * 4, mode];
                warp.list.SetComputeRoot32BitConstants(0, 6, constants.as_ptr().cast(), 0);
                warp.list.Dispatch(1, 1, 1);
            }
            for (i, &(piece, out_slot)) in pairs.iter().enumerate() {
                jobs_ptr
                    .cast::<[u32; 2]>()
                    .add(job_base_entries as usize + i)
                    .write_volatile([piece, out_slot * 4]);
            }
            warp.list.SetComputeRootSignature(&batch.root);
            warp.list.SetPipelineState(&batch.pso);
            warp.list.SetComputeRootShaderResourceView(1, now_gpu);
            warp.list.SetComputeRootShaderResourceView(2, jobs_gpu);
            warp.list.SetComputeRootUnorderedAccessView(3, h_batch_gpu);
            warp.list.SetComputeRootUnorderedAccessView(4, d_batch_gpu);
            let constants = [SKEW, size as u32, job_base_entries * 8, mode];
            warp.list.SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
            warp.list.Dispatch(pairs.len() as u32, 1, 1);
        }
        warp.submit_and_wait();
        // SAFETY: GPU completed both dispatches.
        unsafe {
            let d_s = std::slice::from_raw_parts(d_single_ptr.cast::<u32>().cast_const(), 8);
            let d_b = std::slice::from_raw_parts(d_batch_ptr.cast::<u32>().cast_const(), 8);
            assert_eq!(d_s, d_b, "differs mismatch for mode {mode}");
            let h_s = std::slice::from_raw_parts(h_single_ptr.cast_const(), 16 * PIECES as usize);
            let h_b = std::slice::from_raw_parts(h_batch_ptr.cast_const(), 16 * PIECES as usize);
            assert_eq!(h_s, h_b, "hashes mismatch for mode {mode}");
        }
    };
    run_both(&mut warp, dup_mode0, 0);
    run_both(&mut warp, scattered, 0);
    run_both(&mut warp, scattered, 1);
    // SAFETY: inside `now_ptr`.
    unsafe {
        now_ptr.add(2 * PIECE - SKEW as usize + 77).write_volatile(0x33);
        now_ptr.add(size - 17).write_volatile(0x77);
    }
    run_both(&mut warp, scattered, 1);
    run_both(&mut warp, scattered, 2);
    run_both(&mut warp, scattered, 2);
}

/// [`crate::host::CARD_COMPARE_MULTI_SM6`] produces bit-exact identical
/// `differs` dwords and stored `hashes` to [`crate::host::CARD_COMPARE`]
/// across all 12 slots, mixed modes (0/1/2), varying buffer sizes, non-zero
/// `skew`s, and non-zero `job_base`.
#[test]
fn card_compare_multi_sm6_matches_single_pass_across_12_slots() {
    let Some(mut gpu) = WarpHarness::on(false).or_else(WarpHarness::new) else {
        return;
    };
    let Ok(multi_code) = crate::hlsl::compile_compute_sm6("card compare multi sm6", crate::host::CARD_COMPARE_MULTI_SM6)
    else {
        return;
    };
    let single = compile_cs(&gpu.device, crate::host::CARD_COMPARE).expect("CARD_COMPARE must compile");
    // SAFETY: bytecode and embedded root signature stay alive through creation.
    let multi = unsafe {
        let bytes = multi_code.as_slice();
        let root: ID3D12RootSignature = gpu.device.CreateRootSignature(0, bytes).expect("multi root");
        let pso = gpu
            .device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: bytes.as_ptr().cast(),
                    BytecodeLength: bytes.len(),
                },
                ..Default::default()
            })
            .expect("multi pso");
        Clamp { root, pso }
    };
    const SLOTS: usize = crate::host::CARD_MULTI_SLOTS;
    const PIECE: usize = 64 << 10;
    const PIECES: u32 = 3;
    let mut nows = Vec::with_capacity(SLOTS);
    let mut h_single = Vec::with_capacity(SLOTS);
    let mut h_multi = Vec::with_capacity(SLOTS);
    let mut sizes = Vec::with_capacity(SLOTS);
    let mut skews = Vec::with_capacity(SLOTS);
    for s in 0..SLOTS {
        let skew = ((s as u32) * 4096) & 0xFFFF;
        let size = PIECE * 2 + ((s + 1) * 2048);
        let (nb, nptr, ngpu) = gpu.shared_buffer(size as u64);
        let (hsb, hsptr, hsgpu) = gpu.shared_buffer(16 * u64::from(PIECES));
        let (hmb, hmptr, hmgpu) = gpu.shared_buffer(16 * u64::from(PIECES));
        let content: Vec<u8> = (0..size).map(|i| ((i * (37 + s * 7)) ^ (i >> 6) ^ (s * 19 + 0x5A)) as u8).collect();
        // SAFETY: mapping covers `size` bytes.
        unsafe { std::ptr::copy_nonoverlapping(content.as_ptr(), nptr, size) };
        nows.push((nb, nptr, ngpu));
        h_single.push((hsb, hsptr, hsgpu));
        h_multi.push((hmb, hmptr, hmgpu));
        sizes.push(size);
        skews.push(skew);
    }
    let (_d_single, d_single_ptr, d_single_gpu) = gpu.shared_buffer(1024);
    let (_d_multi, d_multi_ptr, d_multi_gpu) = gpu.shared_buffer(1024);
    let (_jobs, jobs_ptr, jobs_gpu) = gpu.upload_buffer(4096);
    let run_pass = |gpu: &mut WarpHarness, plan: &[(usize, u32, u32, u32)]| {
        let job_base_slot = 5u32; // non-zero 8-byte slot offset
        // SAFETY: open list, live buffers, exact root signatures.
        unsafe {
            for i in 0..64usize {
                d_single_ptr.cast::<u32>().add(i).write_volatile(0xDEAD_BEEF);
                d_multi_ptr.cast::<u32>().add(i).write_volatile(0xDEAD_BEEF);
            }
            gpu.list.SetComputeRootSignature(&single.root);
            gpu.list.SetPipelineState(&single.pso);
            gpu.list.SetComputeRootUnorderedAccessView(3, d_single_gpu);
            for &(s, piece, out_slot, mode) in plan {
                gpu.list.SetComputeRootShaderResourceView(1, nows[s].2);
                gpu.list.SetComputeRootUnorderedAccessView(2, h_single[s].2);
                let constants = [piece, skews[s], sizes[s] as u32, 1u32, out_slot * 4, mode];
                gpu.list.SetComputeRoot32BitConstants(0, 6, constants.as_ptr().cast(), 0);
                gpu.list.Dispatch(1, 1, 1);
            }
            let mut out = jobs_ptr.cast::<[u32; 2]>().add(job_base_slot as usize).cast::<[u32; 4]>();
            for &(s, piece, out_slot, mode) in plan {
                let meta = (s as u32) | ((mode & 3) << 4) | (skews[s] << 8);
                out.write([piece, out_slot * 4, sizes[s] as u32, meta]);
                out = out.add(1);
            }
            gpu.list.SetComputeRootSignature(&multi.root);
            gpu.list.SetPipelineState(&multi.pso);
            gpu.list.SetComputeRootShaderResourceView(1, jobs_gpu);
            gpu.list.SetComputeRootUnorderedAccessView(2, d_multi_gpu);
            for s in 0..SLOTS {
                gpu.list.SetComputeRootShaderResourceView(3 + s as u32, nows[s].2);
                gpu.list.SetComputeRootUnorderedAccessView(15 + s as u32, h_multi[s].2);
            }
            let job_base = job_base_slot * 8;
            gpu.list.SetComputeRoot32BitConstants(0, 1, (&job_base as *const u32).cast(), 0);
            gpu.list.Dispatch(plan.len() as u32, 1, 1);
        }
        gpu.submit_and_wait();
        // SAFETY: GPU completed both dispatches.
        unsafe {
            let d_s = std::slice::from_raw_parts(d_single_ptr.cast::<u32>().cast_const(), 64);
            let d_m = std::slice::from_raw_parts(d_multi_ptr.cast::<u32>().cast_const(), 64);
            assert_eq!(d_s, d_m, "multi differs mismatch");
            for s in 0..SLOTS {
                let hs = std::slice::from_raw_parts(h_single[s].1.cast_const(), 16 * PIECES as usize);
                let hm = std::slice::from_raw_parts(h_multi[s].1.cast_const(), 16 * PIECES as usize);
                assert_eq!(hs, hm, "multi hashes mismatch on slot {s}");
            }
        }
    };
    let mut init_plan = Vec::new();
    for s in 0..SLOTS {
        for p in 0..PIECES {
            init_plan.push((s, p, 0, 0));
        }
    }
    run_pass(&mut gpu, &init_plan);
    let mut cmp_plan = Vec::new();
    let mut out_idx = 0u32;
    for s in 0..SLOTS {
        for p in 0..PIECES {
            let mode = if (s + p as usize).is_multiple_of(2) { 1 } else { 2 };
            cmp_plan.push((s, p, out_idx, mode));
            out_idx += 1;
        }
    }
    run_pass(&mut gpu, &cmp_plan);
    // Mutate distinct bytes across even and odd slots and re-verify modes 1 and 2.
    for s in (0..SLOTS).step_by(2) {
        // SAFETY: offset is inside `nows[s]` (`size > 2 * PIECE`).
        unsafe { nows[s].1.add(PIECE + s * 13 + 7).write_volatile(0xEE ^ s as u8) };
    }
    run_pass(&mut gpu, &cmp_plan);
    run_pass(&mut gpu, &cmp_plan);
}

/// What the passes over copies in the card's memory cost on the card
/// (ignored: a measurement): rounds of a few passes of some pieces and a
/// wait, as a frame has them. `VICTORY_BENCH_CS=<file>` times another
/// source of the shader.
#[test]
#[ignore]
fn card_compare_costs() {
    let Some(mut gpu) = WarpHarness::on(false) else {
        return;
    };
    let other = std::env::var("VICTORY_BENCH_CS").ok().map(|f| std::fs::read_to_string(f).unwrap());
    let source: &'static str = other.map_or(crate::host::CARD_COMPARE, |s| Box::leak(s.into_boxed_str()));
    let walked_alone = source.contains("SV_DispatchThreadID");
    let compare = compile_cs(&gpu.device, source).expect("the compare must compile");
    let now = gpu.default_uav(256 << 20);
    let hashes = gpu.default_uav(64 << 10);
    let differs = gpu.default_uav(64 << 10);
    for (rounds, passes, pieces) in [(80u32, 5u32, 1u32), (80, 5, 5), (80, 5, 64), (80, 5, 500), (1, 1, 4000)] {
        let mut best = f64::MAX;
        for _ in 0..6 {
            // SAFETY: our open list, live buffers, the compare's own
            // root signature; the pieces lie in the buffers.
            unsafe {
                gpu.list.SetComputeRootSignature(&compare.root);
                gpu.list.SetPipelineState(&compare.pso);
                gpu.list.SetComputeRootShaderResourceView(1, now.GetGPUVirtualAddress());
                gpu.list.SetComputeRootUnorderedAccessView(2, hashes.GetGPUVirtualAddress());
                gpu.list.SetComputeRootUnorderedAccessView(3, differs.GetGPUVirtualAddress());
                for _ in 0..rounds {
                    for pass in 0..passes {
                        let first = if pieces * passes < 4096 { pass * pieces } else { 0 };
                        let constants = [first, 0u32, 256 << 20, pieces, 0, 1];
                        gpu.list.SetComputeRoot32BitConstants(0, 6, constants.as_ptr().cast(), 0);
                        gpu.list.Dispatch(if walked_alone { pieces.div_ceil(64) } else { pieces }, 1, 1);
                    }
                    crate::barstat::rb(&gpu.list, &[D3D12_RESOURCE_BARRIER {
                        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                        Anonymous: D3D12_RESOURCE_BARRIER_0 {
                            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                                pResource: std::mem::ManuallyDrop::new(None),
                            }),
                        },
                        ..Default::default()
                    }]);
                }
            }
            let t = std::time::Instant::now();
            gpu.submit_and_wait();
            best = best.min(t.elapsed().as_secs_f64() * 1e3);
        }
        let mb = f64::from(rounds * passes * pieces) / 16.0;
        println!("{rounds} rounds of {passes} passes of {pieces} pieces: {best:.2} ms ({mb:.0} MB, {:.0} GB/s)", mb / best / 1.024);
    }
}

/// What raw loads through views that are not raw give past the view's
/// end (ignored: a measurement of the card). A buffer view of 4 KiB in a
/// buffer of 1 MiB whose every dword says where it lies: zeros past the
/// view, or the bytes there (whatever the card has in that place).
#[test]
#[ignore]
fn raw_loads_past_views() {
    let Some(mut gpu) = WarpHarness::on(std::env::var_os("VICTORY_BENCH_WARP").is_some()) else {
        return;
    };
    const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=4,b0), DescriptorTable(SRV(t0,numDescriptors=8)), UAV(u0), DescriptorTable(CBV(b1,numDescriptors=8))"
cbuffer C : register(b0) { uint which; uint first; uint step; uint at; }
ByteAddressBuffer v[8] : register(t0);
struct Block { uint4 d[4096]; };
ConstantBuffer<Block> c[8] : register(b1);
RWByteAddressBuffer o : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID, uint g : SV_GroupIndex) {
if (step == 0) { if (id.x == 0) o.Store(at, v[which].Load(first)); }
else if (step == 1) { if (id.x == 0) o.Store(at, c[which].d[first / 16][(first / 4) & 3]); }
else if (step == 16) { o.Store(at + id.x * 4, c[which].d[first / 16 + id.x][(first / 4) & 3]); }
else { o.Store(at + id.x * 4, v[which].Load(first + id.x * step)); }
}
"#;
    let pass = compile_cs(&gpu.device, SOURCE).expect("the pass must compile");
    let (buffer, data, _) = gpu.shared_buffer(1 << 20);
    for i in 0..(1usize << 18) {
        // SAFETY: inside the mapping.
        unsafe { data.cast::<u32>().add(i).write(0xA000_0000 | i as u32) };
    }
    let (_out, out_ptr, out_gpu) = gpu.shared_buffer(1 << 16);
    // SAFETY: plain heap creation, views of a live buffer.
    let heap: ID3D12DescriptorHeap = unsafe {
        gpu.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: 16,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            NodeMask: 0,
        })
    }
    .unwrap();
    // SAFETY: as above.
    let (cpu, table, step) = unsafe {
        (
            heap.GetCPUDescriptorHandleForHeapStart().ptr,
            heap.GetGPUDescriptorHandleForHeapStart(),
            gpu.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize,
        )
    };
    let names = ["raw", "structured 24 at 24", "structured 16", "typed u32", "typed u16", "typed 4 x u32", "constant buffer", "raw, moved to 8"];
    let view = |i: usize, format: i32, first: u64, count: u32, stride: u32, raw: bool, null: bool| {
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT(format),
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: first,
                    NumElements: count,
                    StructureByteStride: stride,
                    Flags: if raw { D3D12_BUFFER_SRV_FLAG_RAW } else { D3D12_BUFFER_SRV_FLAG_NONE },
                },
            },
        };
        let at = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu + i * step };
        // SAFETY: a slot of our heap, a live buffer.
        unsafe { gpu.device.CreateShaderResourceView(if null { None } else { Some(&buffer) }, Some(&desc), at) };
    };
    for base in [0, 8] {
        view(base, 39, 0, 1024, 0, true, false);
        view(base + 1, 0, 1, 170, 24, false, false);
        view(base + 2, 0, 0, 256, 16, false, false);
        view(base + 3, 42, 0, 1024, 0, false, false);
        view(base + 4, 57, 0, 2048, 0, false, false);
        view(base + 5, 3, 0, 256, 0, false, false);
        // 1,024 dwords from 0 made in a heap the card does not see, moved
        // on by 8 bytes (`descriptor::host::move_raw`), copied in.
        // SAFETY: plain heap creation, slots of live heaps.
        unsafe {
            let beside: ID3D12DescriptorHeap = gpu
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 1,
                    ..Default::default()
                })
                .unwrap();
            let at = beside.GetCPUDescriptorHandleForHeapStart();
            let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT(39),
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV {
                        FirstElement: 0,
                        NumElements: 1024,
                        StructureByteStride: 0,
                        Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                    },
                },
            };
            gpu.device.CreateShaderResourceView(&buffer, Some(&desc), at);
            let moved = crate::descriptor::host::move_raw(at, buffer.GetGPUVirtualAddress(), 4096, 8);
            println!("the raw view was moved: {moved}");
            gpu.device.CopyDescriptorsSimple(
                1,
                D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu + (base + 7) * step },
                at,
                D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            );
        }
        let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
            // SAFETY: a live buffer.
            BufferLocation: unsafe { buffer.GetGPUVirtualAddress() },
            SizeInBytes: 4096,
        };
        // SAFETY: a slot of our heap.
        unsafe { gpu.device.CreateConstantBufferView(Some(&desc), D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu + (base + 6) * step }) };
    }
    let table2 = D3D12_GPU_DESCRIPTOR_HANDLE { ptr: table.ptr + 8 * step as u64 };
    let offsets = [0u32, 4092, 4096, 4104, 8192, 65536, 524_288, (1 << 20) - 4];
    for mode in ["one load (uniform)", "a load a thread", "constant buffer load", "Constant buffer load a thread"] {
        println!("{mode}:");
        for (which, name) in names.iter().enumerate() {
            // SAFETY: our open list, live buffers.
            unsafe {
                std::ptr::write_bytes(out_ptr, 0x77, 1 << 16);
                gpu.list.SetDescriptorHeaps(&[Some(heap.clone())]);
                gpu.list.SetComputeRootSignature(&pass.root);
                gpu.list.SetPipelineState(&pass.pso);
                gpu.list.SetComputeRootDescriptorTable(1, table);
                gpu.list.SetComputeRootUnorderedAccessView(2, out_gpu);
                gpu.list.SetComputeRootDescriptorTable(3, table2);
                for (k, &offset) in offsets.iter().enumerate() {
                    let step = match mode.as_bytes()[0] {
                        b'o' => 0u32,
                        b'c' => 1,
                        b'C' => 16,
                        _ => 4,
                    };
                    // (A thread's loads end at the offset.)
                    let first = if step == 4 { offset.saturating_sub(63 * 4) } else { offset };
                    let constants = [which as u32, first, step, k as u32 * 256];
                    gpu.list.SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
                    gpu.list.Dispatch(1, 1, 1);
                }
            }
            gpu.submit_and_wait();
            let found: Vec<String> = offsets
                .iter()
                .enumerate()
                .map(|(k, &offset)| {
                    let thread = if mode.as_bytes()[0] == b'a' { (offset.min(63 * 4) / 4) as usize } else { 0 };
                    // SAFETY: inside the mapping.
                    let word = unsafe { out_ptr.cast::<u32>().add(k * 64 + thread).read_volatile() };
                    format!("{offset}: {word:#x}")
                })
                .collect();
            println!("  {name:20} {}", found.join("  "));
        }
    }
    // SAFETY: a plain query.
    println!("device: {:?}", unsafe { gpu.device.GetDeviceRemovedReason() });
}

/// Whether the card can read a texture's descriptor half written
/// (ignored: a measurement of the card, `VICTORY_BENCH_S` seconds a way,
/// 5). Two slots change between a texture of 64x64 and one of 2048x2048
/// as fast as a thread can write them, while groups that each load the
/// descriptor anew ask its size and read its last texel: size and texel
/// of two textures are one descriptor half written. (Both lie in one heap
/// that is there as a whole: a read past the small one finds memory.)
#[test]
#[ignore]
fn descriptors_written_under_readers() {
    let Some(mut gpu) = WarpHarness::on(std::env::var_os("VICTORY_BENCH_WARP").is_some()) else {
        return;
    };
    let seconds = std::env::var("VICTORY_BENCH_S").ok().and_then(|v| v.parse().ok()).unwrap_or(5u64);
    const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=1,b0), DescriptorTable(SRV(t0,numDescriptors=2,flags=DESCRIPTORS_VOLATILE)), UAV(u0)"
cbuffer C : register(b0) { uint odd; }
Texture2D<float4> t[2] : register(t0);
RWByteAddressBuffer o : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 g : SV_GroupID, uint i : SV_GroupIndex) {
uint w, h, n;
uint which = (g.x + odd) & 1;
t[which].GetDimensions(0, w, h, n);
uint r = (uint)(t[which].Load(int3(w - 1, h - 1, 0)).x * 255.0 + 0.5);
// 0: small, 1: large, 2: no size of the two, 3: small with another texel, 4: large with another
uint kind = (w == 64 && h == 64) ? (r == 17 ? 0 : 3) : (w == 2048 && h == 2048) ? (r == 34 ? 1 : 4) : 2;
if (i == 0) {
    uint was;
    o.InterlockedAdd(kind * 4, 1, was);
    if (kind > 1) { o.Store(32, w); o.Store(36, h); o.Store(40, r); }
}
}
"#;
    let pass = compile_cs(&gpu.device, SOURCE).expect("the pass must compile");
    let texture = |size: u64| D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: size,
        Height: size as u32,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT(28),
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    };
    // SAFETY: plain creation; each texture in its own half of the heap.
    let (heap, textures) = unsafe {
        let mut heap: Option<ID3D12Heap> = None;
        gpu.device
            .CreateHeap(
                &D3D12_HEAP_DESC {
                    SizeInBytes: 64 << 20,
                    Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    Alignment: 0,
                    Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
                },
                &mut heap,
            )
            .unwrap();
        let heap = heap.unwrap();
        let textures = [(0u64, 64u64), (32 << 20, 2048)].map(|(at, size)| {
            let mut made: Option<ID3D12Resource> = None;
            gpu.device
                .CreatePlacedResource(&heap, at, &texture(size), D3D12_RESOURCE_STATE_COPY_DEST, None, &mut made)
                .unwrap();
            made.unwrap()
        });
        (heap, textures)
    };
    // Fill them: 17 and 34 in every byte.
    for (texture, (size, byte)) in textures.iter().zip([(64u32, 17u8), (2048, 34)]) {
        let pitch = size * 4;
        let (from, data, _) = gpu.shared_buffer(u64::from(pitch) * u64::from(size));
        // SAFETY: the mapping holds the bytes; an open list, live resources.
        unsafe {
            std::ptr::write_bytes(data, byte, (pitch * size) as usize);
            let src = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&from),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: DXGI_FORMAT(28),
                            Width: size,
                            Height: size,
                            Depth: 1,
                            RowPitch: pitch,
                        },
                    },
                },
            };
            let dst = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(texture),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            gpu.list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
            crate::barstat::rb(&gpu.list, &[crate::host::transition(
                texture,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            )]);
        }
        gpu.submit_and_wait();
    }
    let view_heap = |visible: bool| -> ID3D12DescriptorHeap {
        // SAFETY: plain heap creation.
        unsafe {
            gpu.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 4,
                Flags: if visible { D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE } else { D3D12_DESCRIPTOR_HEAP_FLAG_NONE },
                NodeMask: 0,
            })
        }
        .unwrap()
    };
    let (shown, kept) = (view_heap(true), view_heap(false));
    // SAFETY: live heaps.
    let (to, from, step) = unsafe {
        (
            shown.GetCPUDescriptorHandleForHeapStart().ptr,
            kept.GetCPUDescriptorHandleForHeapStart().ptr,
            gpu.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize,
        )
    };
    let at = |base: usize, i: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: base + i * step };
    for (i, texture) in textures.iter().enumerate() {
        // SAFETY: slots of our heaps, live textures.
        unsafe {
            gpu.device.CreateShaderResourceView(texture, None, at(from, i));
            gpu.device.CreateShaderResourceView(texture, None, at(to, i));
        }
    }
    let bytes = |base: usize, i: usize| {
        // SAFETY: a heap's handle; what it points at is read if it is memory.
        let mut out = vec![0u8; step];
        crate::host::read_into((base + i * step) as *const u8, &mut out).then_some(out)
    };
    println!("step {step}, the heaps' handles point at {:#x} and {:#x} (shown, kept)", to, from);
    for i in 0..2 {
        println!("  shown {i}: {:02x?}", bytes(to, i));
        println!("  kept  {i}: {:02x?}", bytes(from, i));
    }
    let same = bytes(to, 0).is_some() && bytes(to, 0) == bytes(from, 0) && bytes(to, 1) == bytes(from, 1);
    println!("the shown heap's memory is the descriptors' own bytes: {same}");
    let images = [bytes(from, 0), bytes(from, 1)];
    // SAFETY: a live heap.
    let table = unsafe { shown.GetGPUDescriptorHandleForHeapStart() };
    for way in ["view creation", "copies from a CPU heap", "one 32 byte store"] {
        if way.starts_with("one") && !(same && step == 32) {
            continue;
        }
        let (_out, out_ptr, out_gpu) = gpu.shared_buffer(1 << 12);
        // SAFETY: the mapping.
        unsafe { std::ptr::write_bytes(out_ptr, 0, 1 << 12) };
        let stop = std::sync::atomic::AtomicBool::new(false);
        let writes = std::sync::atomic::AtomicU64::new(0);
        std::thread::scope(|scope| {
            let device = gpu.device.clone();
            let (stop, writes, textures, images) = (&stop, &writes, &textures, &images);
            scope.spawn(move || {
                let mut k = 0usize;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    for slot in 0..2 {
                        let which = (k + slot) & 1;
                        // SAFETY: slots of our heaps, live textures.
                        unsafe {
                            match way.as_bytes()[0] {
                                b'v' => device.CreateShaderResourceView(&textures[which], None, at(to, slot)),
                                b'c' => device.CopyDescriptorsSimple(
                                    1,
                                    at(to, slot),
                                    at(from, which),
                                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                                ),
                                _ => store32(to + slot * step, images[which].as_deref().unwrap()),
                            }
                        }
                    }
                    k += 1;
                    writes.fetch_add(2, std::sync::atomic::Ordering::Relaxed);
                }
            });
            let started = std::time::Instant::now();
            let mut odd = 0u32;
            while started.elapsed().as_secs() < seconds {
                // SAFETY: our open list, live objects.
                unsafe {
                    gpu.list.SetDescriptorHeaps(&[Some(shown.clone())]);
                    gpu.list.SetComputeRootSignature(&pass.root);
                    gpu.list.SetPipelineState(&pass.pso);
                    gpu.list.SetComputeRootDescriptorTable(1, table);
                    gpu.list.SetComputeRootUnorderedAccessView(2, out_gpu);
                    for _ in 0..8 {
                        gpu.list.SetComputeRoot32BitConstants(0, 1, (&raw const odd).cast(), 0);
                        gpu.list.Dispatch(65_535, 1, 1);
                        odd += 1;
                    }
                }
                gpu.submit_and_wait();
            }
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        // SAFETY: the mapping, the card is done.
        let found: Vec<u32> = (0..11).map(|i| unsafe { out_ptr.cast::<u32>().add(i).read_volatile() }).collect();
        println!(
            "{way}: {} writes; groups that saw the small texture {}, the large {}; no size of the two {}, the small size with another texel {}, the large size with another texel {}; the last such: {}x{} texel {}",
            writes.load(std::sync::atomic::Ordering::Relaxed),
            found[0],
            found[1],
            found[2],
            found[3],
            found[4],
            found[8],
            found[9],
            found[10]
        );
        // SAFETY: a plain query.
        println!("  device: {:?}", unsafe { gpu.device.GetDeviceRemovedReason() });
    }
    drop(heap);
}

/// 32 bytes to `to` (32 byte aligned) in one store, then a fence.
///
/// # Safety
/// `to` is 32 bytes of memory that may be written.
unsafe fn store32(to: usize, bytes: &[u8]) {
    #[target_feature(enable = "avx")]
    unsafe fn store(to: usize, bytes: *const u8) {
        use std::arch::x86_64::*;
        // SAFETY: the caller's.
        unsafe {
            _mm256_stream_si256(to as *mut __m256i, _mm256_loadu_si256(bytes.cast()));
            _mm_sfence();
        }
    }
    assert!(std::is_x86_feature_detected!("avx") && bytes.len() == 32 && to.is_multiple_of(32));
    // SAFETY: asked for above; the caller's memory.
    unsafe { store(to, bytes.as_ptr()) }
}

/// What a texture read in another dimension than its view's gives
/// (ignored: a measurement of the card): a view of a small 2D texture
/// read as an array, a volume and a cube, and a small volume read as 2D,
/// far out. The texture lies at the start of a heap whose other megabytes
/// hold other bytes: a texel of those is a read past the texture.
#[test]
#[ignore]
fn textures_read_in_another_dimension() {
    let Some(mut gpu) = WarpHarness::on(std::env::var_os("VICTORY_BENCH_WARP").is_some()) else {
        return;
    };
    const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=2,b0), DescriptorTable(SRV(t0,numDescriptors=4,flags=DESCRIPTORS_VOLATILE)), UAV(u0), StaticSampler(s0,filter=FILTER_MIN_MAG_MIP_POINT,addressU=TEXTURE_ADDRESS_WRAP,addressV=TEXTURE_ADDRESS_WRAP,addressW=TEXTURE_ADDRESS_WRAP)"
cbuffer C : register(b0) { uint how; uint far; }
Texture2D<float4> flat_ : register(t0);
Texture2DArray<float4> layers : register(t1);
Texture3D<float4> volume : register(t2);
TextureCubeArray<float4> cube : register(t3);
SamplerState s : register(s0);
RWByteAddressBuffer o : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 t : SV_DispatchThreadID) {
uint2 at = uint2(t.x & 7, t.x >> 3);
float4 c = 0;
if (how == 0) c = flat_.Load(int3(at, 0));
if (how == 1) c = layers.Load(int4(at, far, 0));
if (how == 2) c = volume.Load(int4(at, far, 0));
if (how == 3) c = layers.SampleLevel(s, float3((at + 0.5) / 64, far), 0);
if (how == 4) c = volume.SampleLevel(s, float3((at + 0.5) / 64, (far + 0.5) / 4096.0), 0);
if (how == 5) c = cube.SampleLevel(s, float4(1, (at + 0.5) / 64, far), 0);
if (how == 6) c = flat_.Load(int3(at, far));
uint r = (uint)(c.x * 255.0 + 0.5), was;
// the texture's own bytes, zeros, anything else
o.InterlockedAdd(r == 17 ? 0 : r == 0 ? 4 : 8, 1, was);
if (r != 17 && r != 0) o.Store(12, r);
}
"#;
    let pass = compile_cs(&gpu.device, SOURCE).expect("the pass must compile");
    // SAFETY: plain creation, each thing in its own part of the heap.
    let (_heap, small) = unsafe {
        let mut heap: Option<ID3D12Heap> = None;
        gpu.device
            .CreateHeap(
                &D3D12_HEAP_DESC {
                    SizeInBytes: 256 << 20,
                    Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    Alignment: 0,
                    Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
                },
                &mut heap,
            )
            .unwrap();
        let heap = heap.unwrap();
        let place = |at: u64, size: u64| {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: size,
                Height: size as u32,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT(28),
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            let mut made: Option<ID3D12Resource> = None;
            gpu.device
                .CreatePlacedResource(&heap, at, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut made)
                .unwrap();
            made.unwrap()
        };
        let small = place(0, 64);
        // The rest: 34 in every byte.
        let mut fill: Vec<(ID3D12Resource, u32, u8)> = vec![(small.clone(), 64, 17)];
        for k in 0..15u64 {
            fill.push((place((1 + k) << 24, 2048), 2048, 34));
        }
        for k in 1..16u64 {
            fill.push((place(k << 20, 512), 512, 34));
        }
        for (texture, size, byte) in fill {
            let pitch = size * 4;
            let (from, data, _) = gpu.shared_buffer(u64::from(pitch) * u64::from(size));
            std::ptr::write_bytes(data, byte, (pitch * size) as usize);
            let src = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&from),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: DXGI_FORMAT(28),
                            Width: size,
                            Height: size,
                            Depth: 1,
                            RowPitch: pitch,
                        },
                    },
                },
            };
            let dst = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&texture),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            gpu.list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
            crate::barstat::rb(&gpu.list, &[crate::host::transition(
                &texture,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            )]);
            gpu.submit_and_wait();
        }
        (heap, small)
    };
    // SAFETY: plain heap creation; slots of it, a live texture.
    let heap: ID3D12DescriptorHeap = unsafe {
        let heap: ID3D12DescriptorHeap = gpu
            .device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 4,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .unwrap();
        let step = gpu.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        for i in 0..4 {
            let at = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: heap.GetCPUDescriptorHandleForHeapStart().ptr + i * step };
            // A 2D view of the small texture in every slot.
            gpu.device.CreateShaderResourceView(&small, None, at);
        }
        heap
    };
    for (how, name) in
        ["2D", "array, loaded", "volume, loaded", "array, sampled", "volume, sampled", "cube array", "2D, a level it has not"]
            .iter()
            .enumerate()
    {
        for far in [0u32, 1, 7, 63, 1000, 4000] {
            let (_out, out_ptr, out_gpu) = gpu.shared_buffer(1 << 12);
            // SAFETY: the mapping; our open list, live objects.
            unsafe {
                std::ptr::write_bytes(out_ptr, 0, 1 << 12);
                gpu.list.SetDescriptorHeaps(&[Some(heap.clone())]);
                gpu.list.SetComputeRootSignature(&pass.root);
                gpu.list.SetPipelineState(&pass.pso);
                gpu.list.SetComputeRoot32BitConstants(0, 2, [how as u32, far].as_ptr().cast(), 0);
                gpu.list.SetComputeRootDescriptorTable(1, heap.GetGPUDescriptorHandleForHeapStart());
                gpu.list.SetComputeRootUnorderedAccessView(2, out_gpu);
                gpu.list.Dispatch(1, 1, 1);
            }
            gpu.submit_and_wait();
            // SAFETY: the mapping, the card is done.
            let found: Vec<u32> = (0..4).map(|i| unsafe { out_ptr.cast::<u32>().add(i).read_volatile() }).collect();
            println!("{name} at {far}: its own texels {}, zeros {}, others {} (the last {})", found[0], found[1], found[2], found[3]);
        }
    }
    // SAFETY: a plain query.
    println!("device: {:?}", unsafe { gpu.device.GetDeviceRemovedReason() });
}

/// Loads far outside their views (ignored: it may lose the device, and
/// says which way did): raw, typed, constant and texture loads at the
/// ends of 32 bits, uniform and per lane, and samples at coordinates,
/// levels and gradients that are no numbers. Each way is a submission of
/// its own.
#[test]
#[ignore]
fn loads_far_outside_views() {
    let Some(mut gpu) = WarpHarness::on(std::env::var_os("VICTORY_BENCH_WARP").is_some()) else {
        return;
    };
    const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=4,b0), DescriptorTable(SRV(t0,numDescriptors=4),CBV(b1)), UAV(u0), StaticSampler(s0,filter=FILTER_MIN_MAG_MIP_LINEAR,addressU=TEXTURE_ADDRESS_WRAP,addressV=TEXTURE_ADDRESS_WRAP)"
cbuffer C : register(b0) { uint how; uint far; uint lane; uint out_at; }
ByteAddressBuffer raw : register(t0);
Buffer<float4> typed : register(t1);
Texture2D<float4> tex : register(t2);
struct Block { uint4 d[4096]; };
ConstantBuffer<Block> block : register(b1);
SamplerState s : register(s0);
RWByteAddressBuffer o : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 t : SV_DispatchThreadID) {
uint at = far + t.x * lane * 4;
float4 c = 0;
if (how == 0) c = asfloat(raw.Load4(at));
if (how == 1) c = asfloat(raw.Load(at + 4092));
if (how == 2) c = typed.Load(at);
if (how == 3) c = asfloat(block.d[at]);
if (how == 4) c = tex.Load(int3(at, 0, 0));
if (how == 5) c = tex.Load(int3(0, 0, at));
if (how == 6) c = tex.SampleLevel(s, asfloat(uint2(at, at)), 0);
if (how == 7) c = tex.SampleLevel(s, float2(0.5, 0.5), asfloat(at));
if (how == 8) c = tex.SampleGrad(s, float2(0.5, 0.5), asfloat(at).xx, asfloat(at).xx);
uint was;
o.InterlockedAdd(any(asuint(c) != 0) ? 4 : 0, 1, was);
}
"#;
    let pass = compile_cs(&gpu.device, SOURCE).expect("the pass must compile");
    let (buffer, data, gpu_at) = gpu.shared_buffer(1 << 16);
    // SAFETY: the mapping.
    unsafe { std::ptr::write_bytes(data, 0x3f, 1 << 16) };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: 64,
        Height: 64,
        DepthOrArraySize: 1,
        MipLevels: 7,
        Format: DXGI_FORMAT(28),
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    };
    // SAFETY: plain creation; slots of our heap, live objects.
    let (_texture, heap) = unsafe {
        let mut made: Option<ID3D12Resource> = None;
        gpu.device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                None,
                &mut made,
            )
            .unwrap();
        let texture = made.unwrap();
        let heap: ID3D12DescriptorHeap = gpu
            .device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 5,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .unwrap();
        let step = gpu.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let at = |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: heap.GetCPUDescriptorHandleForHeapStart().ptr + i * step };
        for (i, format, count, flags) in
            [(0, 39, 1024, D3D12_BUFFER_SRV_FLAG_RAW), (1, 2, 256, D3D12_BUFFER_SRV_FLAG_NONE)]
        {
            let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT(format),
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV { FirstElement: 0, NumElements: count, StructureByteStride: 0, Flags: flags },
                },
            };
            gpu.device.CreateShaderResourceView(&buffer, Some(&view), at(i));
        }
        gpu.device.CreateShaderResourceView(&texture, None, at(2));
        gpu.device.CreateShaderResourceView(&texture, None, at(3));
        gpu.device.CreateConstantBufferView(
            Some(&D3D12_CONSTANT_BUFFER_VIEW_DESC { BufferLocation: gpu_at, SizeInBytes: 4096 }),
            at(4),
        );
        (texture, heap)
    };
    let names = [
        "raw, 4 dwords",
        "raw, offset added",
        "typed",
        "constant buffer",
        "texel",
        "level of a texel",
        "sample",
        "level of a sample",
        "gradients of a sample",
    ];
    for (how, name) in names.iter().enumerate() {
        for far in [
            0u32,
            0x1000,
            0x7fff_fff0,
            0x8000_0000,
            0xffff_f000,
            0xffff_fff0,
            0xffff_fffc,
            0x7fc0_0000,
            0x7f80_0000,
            0xff80_0000,
            0x7f7f_ffff,
        ] {
            for lane in [0u32, 1] {
                let (_out, out_ptr, out_gpu) = gpu.shared_buffer(1 << 12);
                // SAFETY: the mapping; our open list, live objects.
                unsafe {
                    std::ptr::write_bytes(out_ptr, 0, 1 << 12);
                    gpu.list.SetDescriptorHeaps(&[Some(heap.clone())]);
                    gpu.list.SetComputeRootSignature(&pass.root);
                    gpu.list.SetPipelineState(&pass.pso);
                    gpu.list.SetComputeRoot32BitConstants(0, 4, [how as u32, far, lane, 0].as_ptr().cast(), 0);
                    gpu.list.SetComputeRootDescriptorTable(1, heap.GetGPUDescriptorHandleForHeapStart());
                    gpu.list.SetComputeRootUnorderedAccessView(2, out_gpu);
                    gpu.list.Dispatch(1, 1, 1);
                    // (Not `submit_and_wait`, which expects to go on.)
                    gpu.list.Close().unwrap();
                    gpu.submitted += 1;
                    let cmd: ID3D12CommandList = gpu.list.cast().unwrap();
                    gpu.queue.ExecuteCommandLists(&[Some(cmd)]);
                    let _ = gpu.queue.Signal(&gpu.fence, gpu.submitted);
                    let _ = gpu.fence.SetEventOnCompletion(gpu.submitted, gpu.event);
                    WaitForSingleObject(gpu.event, 8_000);
                }
                // SAFETY: the mapping; plain queries.
                let (zeros, others, device) = unsafe {
                    (
                        out_ptr.cast::<u32>().read_volatile(),
                        out_ptr.cast::<u32>().add(1).read_volatile(),
                        gpu.device.GetDeviceRemovedReason(),
                    )
                };
                println!(
                    "{name} at {far:#x}, lanes {lane}: zeros {zeros}, others {others}{}",
                    if device.is_ok() { "" } else { " DEVICE LOST" }
                );
                if device.is_err() {
                    return;
                }
                // SAFETY: the card is done with them.
                unsafe {
                    gpu.allocator.Reset().unwrap();
                    gpu.list.Reset(&gpu.allocator, None).unwrap();
                }
            }
        }
    }
}

/// Whether lists on the card may read a texture of a block made after
/// they were sent, through a slot they read by index (ignored: a
/// measurement that loses the device, so each way runs in a process of
/// its own; `VICTORY_BENCH_S` seconds a way, 30; `VICTORY_BENCH_N` runs of
/// each, 3). Threads (`VICTORY_BENCH_THREADS`, 4) make blocks of 64 MiB, a texture in each and its
/// view, and copies the view into a slot; long dispatches that read all
/// the slots are always on the card.
#[test]
#[ignore]
fn new_blocks_under_readers() {
    if let Ok(way) = std::env::var("VICTORY_BLOCK_WAY") {
        return new_blocks(&way);
    }
    let times: u32 = std::env::var("VICTORY_BENCH_N").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
    let seconds = std::env::var("VICTORY_BENCH_S").unwrap_or_else(|_| "30".into());
    // "never": never resident, what must lose the device. "fresh-": no
    // block goes (280 of them, 18 GB), so each has addresses no block had.
    for way in ["fresh-made", "fresh-waited", "fresh-enqueued", "made", "waited", "enqueued", "never"] {
        let fresh = way.starts_with("fresh-");
        for n in 0..if way == "never" { 1 } else if fresh { times * 5 } else { times } {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["indirect::tests::new_blocks_under_readers", "--exact", "--ignored", "--nocapture"])
                .env("VICTORY_BLOCK_WAY", way)
                .env("VICTORY_BENCH_S", if fresh { "3" } else { &seconds })
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            let said = |what: &str| text.lines().find(|l| l.contains(what)).unwrap_or("(nothing said)").trim().to_owned();
            println!("{way}, run {n}: {}; {} (exit {:?})", said("dispatches a"), said("blocks,"), out.status.code());
        }
    }
}

fn new_blocks(way: &str) {
    let Some(gpu) = WarpHarness::on(false) else {
        println!("no card: 0 blocks,");
        return;
    };
    let (way, fresh) = match way.strip_prefix("fresh-") {
        Some(way) => (way, true),
        None => (way, false),
    };
    const SLOTS: usize = 64;
    const BLOCK: u64 = 64 << 20;
    let seconds = std::env::var("VICTORY_BENCH_S").ok().and_then(|v| v.parse().ok()).unwrap_or(30u64);
    const SOURCE: &str = r#"
#define RS "DescriptorTable(SRV(t0,numDescriptors=64,flags=DESCRIPTORS_VOLATILE|DATA_VOLATILE)), UAV(u0)"
Texture2D<float4> t[64] : register(t0);
RWByteAddressBuffer o : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 g : SV_GroupID, uint i : SV_GroupIndex) {
uint which = g.x & 63;
float4 c = 0;
for (uint k = 0; k < 8; k++)
    c += t[(which + k * 8) & 63].Load(int3((i + k * 13) & 127, (g.y + k * 29) & 255, 0));
if (c.x < -1) o.Store(0, 1);
}
"#;
    let pass = compile_cs(&gpu.device, SOURCE).expect("the pass must compile");
    // SAFETY: plain heap creation.
    let heap = |visible: bool, n: u32| -> ID3D12DescriptorHeap {
        unsafe {
            gpu.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: n,
                Flags: if visible { D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE } else { D3D12_DESCRIPTOR_HEAP_FLAG_NONE },
                NodeMask: 0,
            })
        }
        .unwrap()
    };
    let (shown, beside) = (heap(true, SLOTS as u32), heap(false, 65));
    // SAFETY: live heaps.
    let (to, from, step) = unsafe {
        (
            shown.GetCPUDescriptorHandleForHeapStart().ptr,
            beside.GetCPUDescriptorHandleForHeapStart().ptr,
            gpu.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize,
        )
    };
    let null = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT(28),
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() },
        },
    };
    let slot = |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: to + i * step };
    let own = |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: from + i * step };
    // SAFETY: slots of our heaps.
    unsafe {
        gpu.device.CreateShaderResourceView(None::<&ID3D12Resource>, Some(&null), own(0));
        for i in 0..SLOTS {
            gpu.device.CopyDescriptorsSimple(1, slot(i), own(0), D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
        }
    }
    let (_out, _, out_gpu) = gpu.shared_buffer(1 << 12);
    // SAFETY: a live heap.
    let table = unsafe { shown.GetGPUDescriptorHandleForHeapStart() };
    let list = |dispatches: u32| -> (ID3D12CommandAllocator, ID3D12GraphicsCommandList) {
        // SAFETY: plain creation and recording.
        unsafe {
            let allocator: ID3D12CommandAllocator =
                gpu.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: ID3D12GraphicsCommandList =
                gpu.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
            list.SetDescriptorHeaps(&[Some(shown.clone())]);
            list.SetComputeRootSignature(&pass.root);
            list.SetPipelineState(&pass.pso);
            list.SetComputeRootDescriptorTable(0, table);
            list.SetComputeRootUnorderedAccessView(1, out_gpu);
            for _ in 0..dispatches {
                list.Dispatch(1024, 64, 1);
            }
            list.Close().unwrap();
            (allocator, list)
        }
    };
    // Lists of some 5 ms, always five sent: some run while a slot changes.
    let mut sent = 0u64;
    let mut dispatches = 8;
    let ms = loop {
        let one = list(dispatches);
        let began = std::time::Instant::now();
        // SAFETY: a closed list of ours; waited for.
        unsafe {
            gpu.queue.ExecuteCommandLists(&[Some(one.1.cast().unwrap())]);
            sent += 1;
            gpu.queue.Signal(&gpu.fence, sent).unwrap();
            let _ = gpu.fence.SetEventOnCompletion(sent, gpu.event);
            WaitForSingleObject(gpu.event, 10_000);
        }
        let ms = began.elapsed().as_secs_f64() * 1e3;
        if ms >= 4.0 || dispatches >= 1 << 14 {
            break ms;
        }
        dispatches *= 2;
    };
    println!("{dispatches} dispatches a list, {ms:.1} ms each");
    let lists: Vec<_> = (0..6).map(|_| list(dispatches)).collect();
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
    let sent = AtomicU64::new(sent);
    let stop = AtomicBool::new(false);
    // Blocks; microseconds making a block, the longest; waiting, the longest.
    let counts: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
    let threads: usize = std::env::var("VICTORY_BENCH_THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or(4);
    let started = std::time::Instant::now();
    let lost = std::thread::scope(|scope| {
        for thread in 0..threads {
            let (device, fence) = (gpu.device.clone(), gpu.fence.clone());
            let (sent, stop, counts) = (&sent, &stop, &counts);
            scope.spawn(move || {
                // Slots of its own, and a staged view of its own.
                let mine = SLOTS / threads;
                let slot = |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: to + (thread * mine + i) * step };
                let own = |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: from + i * step };
                let wait = way != "made";
                let mut alive: Vec<(ID3D12Heap, ID3D12Resource)> = Vec::new();
                let mut n = 0u64;
                while !stop.load(SeqCst) {
                    // SAFETY: plain creation; slots of our heaps, this thread's.
                    unsafe {
                        let mut block: Option<ID3D12Heap> = None;
                        let flags = D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES
                            | if wait { D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT } else { D3D12_HEAP_FLAG_NONE };
                        let heap = D3D12_HEAP_DESC {
                            SizeInBytes: BLOCK,
                            Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                            Alignment: 0,
                            Flags: flags,
                        };
                        let began = std::time::Instant::now();
                        if device.CreateHeap(&heap, &mut block).is_err() {
                            break;
                        }
                        let us = began.elapsed().as_micros() as u64;
                        counts[1].fetch_add(us, SeqCst);
                        counts[2].fetch_max(us, SeqCst);
                        let block = block.unwrap();
                        let pageable: ID3D12Pageable = block.cast().unwrap();
                        let began = std::time::Instant::now();
                        if way == "waited" && device.MakeResident(&[Some(pageable.clone())]).is_err() {
                            break;
                        }
                        if way == "enqueued" {
                            let device: ID3D12Device3 = device.cast().unwrap();
                            let paged: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
                            let asked =
                                device.EnqueueMakeResident(D3D12_RESIDENCY_FLAG_NONE, &[Some(pageable)], &paged, 1);
                            if asked.is_err() {
                                break;
                            }
                            while paged.GetCompletedValue() < 1 {
                                std::hint::spin_loop();
                            }
                        }
                        let us = began.elapsed().as_micros() as u64;
                        counts[3].fetch_add(us, SeqCst);
                        counts[4].fetch_max(us, SeqCst);
                        let desc = D3D12_RESOURCE_DESC {
                            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                            Width: 128,
                            Height: 256,
                            DepthOrArraySize: 1,
                            MipLevels: 1,
                            Format: DXGI_FORMAT(28),
                            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                            ..Default::default()
                        };
                        let mut texture: Option<ID3D12Resource> = None;
                        // Somewhere in the block, as the pool's pieces are.
                        let at = (n * 7 % 900) << 16;
                        if device
                            .CreatePlacedResource(&block, at, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut texture)
                            .is_err()
                        {
                            break;
                        }
                        let texture = texture.unwrap();
                        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
                        device.CreateShaderResourceView(&texture, None, own(1 + thread));
                        device.CopyDescriptorsSimple(1, slot(n as usize % mine), own(1 + thread), kind);
                        alive.push((block, texture));
                        n += 1;
                        counts[0].fetch_add(1, SeqCst);
                        if fresh {
                            if alive.len() >= 280 / threads {
                                break;
                            }
                        } else if alive.len() >= 24 {
                            // Nothing shows or reads them any more when they go.
                            for i in 0..mine {
                                device.CopyDescriptorsSimple(1, slot(i), own(0), kind);
                            }
                            let until = sent.load(SeqCst) + 1;
                            while fence.GetCompletedValue() < until && !stop.load(SeqCst) {
                                std::thread::sleep(std::time::Duration::from_millis(1));
                            }
                            if fence.GetCompletedValue() < until {
                                break;
                            }
                            alive.clear();
                        }
                    }
                }
                // The lists sent last may read them: the process goes next.
                std::mem::forget(alive);
            });
        }
        let lost = loop {
            // SAFETY: closed lists of ours, each run again only when it has run.
            unsafe {
                let done = gpu.fence.GetCompletedValue();
                if done == u64::MAX || gpu.device.GetDeviceRemovedReason().is_err() {
                    break true;
                }
                while sent.load(SeqCst) < done + 5 {
                    let n = sent.load(SeqCst);
                    let list: ID3D12CommandList = lists[(n % 6) as usize].1.cast().unwrap();
                    gpu.queue.ExecuteCommandLists(&[Some(list)]);
                    let _ = gpu.queue.Signal(&gpu.fence, n + 1);
                    sent.store(n + 1, SeqCst);
                }
            }
            if started.elapsed().as_secs() >= seconds {
                break false;
            }
            std::thread::sleep(std::time::Duration::from_micros(300));
        };
        stop.store(true, SeqCst);
        lost
    });
    let sent = sent.into_inner();
    let counts = counts.map(|c| c.into_inner());
    let blocks = counts[0];
    // SAFETY: a plain query.
    let reason = unsafe { gpu.device.GetDeviceRemovedReason() };
    println!(
        "{blocks} blocks, {sent} lists in {:.1} s; making {:.0} us a block, the longest {}; waiting {:.0} us, the longest {}; {}",
        started.elapsed().as_secs_f64(),
        counts[1] as f64 / blocks.max(1) as f64,
        counts[2],
        counts[3] as f64 / blocks.max(1) as f64,
        counts[4],
        if lost { format!("LOST: {reason:?}") } else { "the device lives".to_owned() }
    );
    if !lost {
        // SAFETY: waits for what was sent.
        unsafe {
            let _ = gpu.fence.SetEventOnCompletion(sent, gpu.event);
            WaitForSingleObject(gpu.event, 10_000);
        }
    }
}

/// The clamp compiles with the system's compiler and the host takes it.
#[test]
fn argument_clamp_builds() {
    if super::host().is_none() {
        return; // no host GPU here
    }
    assert!(super::clamp().is_some());
}

#[test]
fn rejects_unaligned_or_undersized_layouts() {
    assert_eq!(validate_layout((0, 16, 4), 0, None), Some(64));
    assert_eq!(validate_layout((1, 20, 4), 64, Some(128)), Some(80));
    assert_eq!(validate_layout((2, 12, 0), 0, Some(0)), Some(0));
    assert_eq!(validate_layout((10, 16, 2), 8, None), Some(32));
    // Undersized strides for each kind.
    assert_eq!(validate_layout((0, 12, 1), 0, None), None);
    assert_eq!(validate_layout((1, 16, 1), 0, None), None);
    assert_eq!(validate_layout((2, 8, 1), 0, None), None);
    assert_eq!(validate_layout((10, 8, 1), 0, None), None);
    // Unknown kind.
    assert_eq!(validate_layout((3, 16, 1), 0, None), None);
    // Unaligned stride, source offset, or count offset.
    assert_eq!(validate_layout((0, 18, 1), 0, None), None);
    assert_eq!(validate_layout((0, 16, 1), 2, None), None);
    assert_eq!(validate_layout((0, 16, 1), 0, Some(6)), None);
    // Total byte size exceeding 32-bit ByteAddressBuffer indexing.
    assert_eq!(validate_layout((1, 20, u32::MAX), 0, None), None);
}

/// WARP D3D12 execution test proving:
/// (a) `countBuffer` with a small count (`3`) and `4,093` garbage tail slots
///     (`max = 4096`) does NOT blow `BUDGET` or zero valid dispatches in
///     this or subsequent `ExecuteIndirect` calls in the same list,
/// (b) `src_args` (and `count_buf`) are NOT mutated in-place, and
/// (c) full `stride` bytes (`stride = 24` > `12`) are copied for active
///     records into `dst_args` at offset `0`.
#[test]
fn warp_count_buffer_ignores_garbage_tail_and_preserves_source() {
    let Some(mut warp) = WarpHarness::new() else {
        return;
    };
    const KIND_DISPATCH: u32 = 2;
    const STRIDE: u32 = 24; // 6 dwords: 3 dispatch group counts + 3 extra payload dwords
    const MAX: u32 = 4096;
    const ARGS_OFFSET: usize = 64; // non-zero offset with sentinel prefix
    const COUNT_OFFSET_1: usize = 128;
    const COUNT_OFFSET_2: usize = 192;

    let src_bytes = ARGS_OFFSET + (STRIDE as usize) * (MAX as usize) + 64;
    let (src_buf, src_ptr, _) = warp.shared_buffer(src_bytes as u64);
    let (count_buf, count_ptr, _) = warp.shared_buffer(512);
    let (_budget_buf, budget_ptr, budget_gpu) = warp.shared_buffer(256);
    let (_hits_buf, hits_ptr, hits_gpu) = warp.shared_buffer(256);
    let (readback_buf, readback_ptr, _) = warp.shared_buffer((STRIDE * 8) as u64);
    let dst_buf = warp.default_uav(u64::from(STRIDE) * u64::from(MAX));
    let sig = warp.signature(KIND_DISPATCH, STRIDE);

    // Fill the entire source buffer with non-zero sentinel bytes, then
    // populate 3 valid records at `ARGS_OFFSET` and 4,093 huge garbage
    // records in `3..MAX` that would exhaust `BUDGET` ~2,000x over if read.
    let mut initial_src = vec![0xA5u8; src_bytes];
    let write_record = |buf: &mut [u8], idx: usize, words: [u32; 6]| {
        let base = ARGS_OFFSET + idx * (STRIDE as usize);
        for (w, val) in words.into_iter().enumerate() {
            buf[base + w * 4..base + (w + 1) * 4].copy_from_slice(&val.to_le_bytes());
        }
    };
    write_record(
        &mut initial_src,
        0,
        [3, 2, 1, 0x1111_2222, 0x3333_4444, 0x5555_6666],
    );
    write_record(
        &mut initial_src,
        1,
        [5, 1, 1, 0x7777_8888, 0x9999_AAAA, 0xBBBB_CCCC],
    );
    // Record 2 exceeds what any card runs in X -> clamped to (65535, 1, 1).
    write_record(
        &mut initial_src,
        2,
        [(1 << 20) + 1, 1, 1, 0xDDDD_EEEE, 0xFFFF_0001, 0x0123_4567],
    );
    for slot in 3..MAX as usize {
        // Each garbage slot would clamp to 65535 * 16 * 1 = 1,048,560 groups
        // (`cost = 67,107,840 ~= BUDGET / 2`), exhausting `BUDGET` immediately!
        write_record(
            &mut initial_src,
            slot,
            [0xFFFF_FFFF, 16, 1, 0xDEAD_BEEF, 0xBAD0_C0DE, slot as u32],
        );
    }

    // Second indirect call's source records (at offset 0 of a second buffer,
    // or later in `count_buf`): put 2 active records + garbage tail in a
    // second range to run back-to-back in the SAME command list.
    let mut initial_count = vec![0x5Au8; 512];
    initial_count[COUNT_OFFSET_1..COUNT_OFFSET_1 + 4].copy_from_slice(&3u32.to_le_bytes());
    initial_count[COUNT_OFFSET_2..COUNT_OFFSET_2 + 4].copy_from_slice(&2u32.to_le_bytes());

    // SAFETY: buffers are mapped with exact capacities above.
    unsafe {
        std::ptr::copy_nonoverlapping(initial_src.as_ptr(), src_ptr, src_bytes);
        std::ptr::copy_nonoverlapping(initial_count.as_ptr(), count_ptr, 512);
        (budget_ptr as *mut u32).write_volatile(0);
        (hits_ptr as *mut u32).write_volatile(0);
        std::ptr::write_bytes(readback_ptr, 0, (STRIDE * 8) as usize);
    }

    // Record Call #1 (`eff_count = 3` out of `MAX = 4096`), copy the first
    // 5 records of `dst_buf` out for inspection, then record Call #2
    // (`eff_count = 2` out of `MAX = 4096`) reusing `dst_buf` in the same list!
    assert!(record_clamp_as(
        &warp.clamp,
        &warp.list,
        (&dst_buf, D3D12_RESOURCE_STATE_COMMON),
        budget_gpu,
        (&src_buf, ARGS_OFFSET as u64),
        Some((&count_buf, COUNT_OFFSET_1 as u64)),
        (KIND_DISPATCH, STRIDE, MAX),
        false,
    ));
    // SAFETY: open command list, valid worker PSO/root and buffers.
    unsafe {
        warp.list.SetComputeRootSignature(&warp.worker.root);
        warp.list.SetPipelineState(&warp.worker.pso);
        warp.list.SetComputeRootUnorderedAccessView(0, hits_gpu);
        warp.list.ExecuteIndirect(
            &sig,
            MAX,
            &dst_buf,
            0,
            Some(&count_buf),
            COUNT_OFFSET_1 as u64,
        );
    }

    // Snapshot `dst_buf` after Call #1 (copy 5 * STRIDE bytes, then leave
    // `dst_buf` readable as arguments again, as the clamp left it).
    // SAFETY: open command list; the clamp left `dst_buf` in `INDIRECT_ARGUMENT`.
    unsafe {
        crate::barstat::rb(&warp.list, &[transition(
            &dst_buf,
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        )]);
        warp.list
            .CopyBufferRegion(&readback_buf, 0, &dst_buf, 0, u64::from(STRIDE * 5));
        crate::barstat::rb(&warp.list, &[transition(
            &dst_buf,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
        )]);
    }

    // Call #2 in the SAME command list (`eff_count = 2` -> records 0 and 1:
    // 6 + 5 = 11 groups). Would run empty if Call #1's tail blew `BUDGET`!
    // The scratch buffer goes straight from arguments back to unordered
    // access.
    assert!(record_clamp_as(
        &warp.clamp,
        &warp.list,
        (&dst_buf, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT),
        budget_gpu,
        (&src_buf, ARGS_OFFSET as u64),
        Some((&count_buf, COUNT_OFFSET_2 as u64)),
        (KIND_DISPATCH, STRIDE, MAX),
        false,
    ));
    // SAFETY: open command list, valid worker PSO/root and buffers.
    unsafe {
        warp.list.SetComputeRootSignature(&warp.worker.root);
        warp.list.SetPipelineState(&warp.worker.pso);
        warp.list.SetComputeRootUnorderedAccessView(0, hits_gpu);
        warp.list.ExecuteIndirect(
            &sig,
            MAX,
            &dst_buf,
            0,
            Some(&count_buf),
            COUNT_OFFSET_2 as u64,
        );
    }

    warp.submit_and_wait();

    // SAFETY: GPU execution finished; read mapped host results.
    let (hits, spent, after_src, after_count, clamped_words) = unsafe {
        let hits = (hits_ptr as *const u32).read_volatile();
        let spent = (budget_ptr as *const u32).read_volatile();
        let after_src = std::slice::from_raw_parts(src_ptr.cast_const(), src_bytes).to_vec();
        let after_count = std::slice::from_raw_parts(count_ptr.cast_const(), 512).to_vec();
        let words = std::slice::from_raw_parts(
            readback_ptr.cast::<u32>().cast_const(),
            (STRIDE as usize / 4) * 5,
        )
        .to_vec();
        (hits, spent, after_src, after_count, words)
    };

    // Call #1: (3*2*1) + (5*1*1) + (65535*1*1) = 65,546 groups.
    // Call #2: (3*2*1) + (5*1*1) = 11 groups.
    let expected_groups = (6 + 5 + 65_535) + (6 + 5);
    assert_eq!(
        hits, expected_groups,
        "valid indirect dispatches must all execute"
    );
    assert_eq!(
        spent,
        expected_groups * 64,
        "budget must reflect only active records below countBuffer"
    );
    assert_eq!(
        after_src, initial_src,
        "src_args must never be mutated in-place"
    );
    assert_eq!(
        after_count, initial_count,
        "count_buf must never be mutated"
    );

    // Check `dst_args` records 0..3: clamped group counts + preserved extra stride words.
    assert_eq!(
        &clamped_words[0..6],
        &[3, 2, 1, 0x1111_2222, 0x3333_4444, 0x5555_6666]
    );
    assert_eq!(
        &clamped_words[6..12],
        &[5, 1, 1, 0x7777_8888, 0x9999_AAAA, 0xBBBB_CCCC]
    );
    assert_eq!(
        &clamped_words[12..18],
        &[65_535, 1, 1, 0xDDDD_EEEE, 0xFFFF_0001, 0x0123_4567]
    );
    // Inactive slot 3 was never copied from `src_args`.
    assert_ne!(clamped_words[21], 0xDEAD_BEEF);
}

/// Filled mesh records with only X set must run, and unused slots must
/// remain empty without charging the budget.
#[test]
fn warp_window_leaves_unfilled_slots_empty_and_uncharged() {
    let Some(mut warp) = WarpHarness::new() else {
        return;
    };
    const KIND_MESH: u32 = 10;
    const STRIDE: u32 = 32;
    const RECORDS: u32 = 16;
    let filled = [[1593u32, 0, 0], [0, 1, 1], [519, u32::MAX, 0]];
    let total = (STRIDE * RECORDS) as usize;
    let mut src = vec![0xffu8; total];
    for (i, [x, y, z]) in filled.into_iter().enumerate() {
        let words = [x, y, z, 0xAB00 + i as u32];
        for (w, word) in words.into_iter().enumerate() {
            let at = i * STRIDE as usize + w * 4;
            src[at..at + 4].copy_from_slice(&word.to_le_bytes());
        }
    }
    for ahead in [true, false] {
        let (src_buf, src_ptr, _) = warp.shared_buffer(total as u64);
        let (_budget_buf, budget_ptr, budget_gpu) = warp.shared_buffer(256);
        let (readback_buf, readback_ptr, _) = warp.shared_buffer(total as u64);
        let dst_buf = warp.default_uav(total as u64);
        // SAFETY: mapped buffers of these sizes.
        unsafe {
            std::ptr::copy_nonoverlapping(src.as_ptr(), src_ptr, total);
            std::ptr::write_bytes(budget_ptr, 0, 256);
            std::ptr::write_bytes(readback_ptr, 0, total);
        }
        assert!(record_clamp_as(
            &warp.clamp,
            &warp.list,
            (&dst_buf, D3D12_RESOURCE_STATE_COMMON),
            budget_gpu,
            (&src_buf, 0),
            None,
            (KIND_MESH, STRIDE, RECORDS),
            ahead,
        ));
        // SAFETY: an open list; the scratch buffer, which the clamp left
        // readable as arguments, is copied for the check.
        unsafe {
            crate::barstat::rb(&warp.list, &[transition(
                &dst_buf,
                D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            warp.list.CopyBufferRegion(&readback_buf, 0, &dst_buf, 0, total as u64);
        }
        warp.submit_and_wait();
        // SAFETY: the work is done; mapped buffers.
        let (spent, largest, out) = unsafe {
            (
                (budget_ptr as *const u32).read_volatile(),
                (budget_ptr as *const u32).add(1).read_volatile(),
                std::slice::from_raw_parts(readback_ptr.cast::<u32>().cast_const(), total / 4).to_vec(),
            )
        };
        for (i, [groups, ..]) in filled.into_iter().enumerate() {
            let rec = &out[i * 8..i * 8 + 4];
            assert_eq!(rec, [groups, 1, 1, 0xAB00 + i as u32], "filled record {i}, ahead {ahead}");
        }
        let charged_filled = (1593 + 519) * 128;
        // As one window ahead of its draws and one by one alike.
        for i in filled.len()..RECORDS as usize {
            assert_eq!(out[i * 8..i * 8 + 3], [0, 0, 0], "unfilled slot {i} must come out empty");
            assert_eq!(out[i * 8 + 3], u32::MAX, "the words after the record are copied as they are");
        }
        assert_eq!(spent, charged_filled, "unfilled slots charge nothing");
        assert_eq!(largest, 1593, "and are not counted as asked for");
    }
}

#[test]
fn warp_budget_saturates_without_wraparound_and_preserves_draw_fields() {
    let Some(mut warp) = WarpHarness::new() else {
        return;
    };
    const KIND_INDEXED: u32 = 1;
    const STRIDE: u32 = 24; // 5 indexed-draw words + 1 trailing custom word
    const RECORDS: u32 = 128; // 2 waves of 64: old InterlockedAdd wrapped 2^32 at 64!
    const BUDGET_CAP: u32 = 1 << 27;

    let total_bytes = (STRIDE * RECORDS) as usize;
    let (src_buf, src_ptr, _) = warp.shared_buffer(total_bytes as u64);
    let (_budget_buf, budget_ptr, budget_gpu) = warp.shared_buffer(256);
    let (readback_buf, readback_ptr, _) = warp.shared_buffer(total_bytes as u64);
    let dst_buf = warp.default_uav(total_bytes as u64);

    let mut initial_src = vec![0u8; total_bytes];
    for i in 0..RECORDS as usize {
        let words: [u32; 6] = [
            // The last is no draw: empty, and free.
            if i + 1 < RECORDS as usize { 1 << 22 } else { 1 << 23 }, // IndexCount
            u32::MAX,                    // InstanceCount -> clamps to 16 (cost = 1 << 26)
            1000 + i as u32,             // StartIndexLocation
            (-200i32 + i as i32) as u32, // BaseVertexLocation
            5000 + i as u32,             // StartInstanceLocation
            0xCAFE_0000 | (i as u32),    // Extra stride word
        ];
        let base = i * (STRIDE as usize);
        for (w, val) in words.into_iter().enumerate() {
            initial_src[base + w * 4..base + (w + 1) * 4].copy_from_slice(&val.to_le_bytes());
        }
    }

    // SAFETY: mapped buffers have sufficient capacity.
    unsafe {
        std::ptr::copy_nonoverlapping(initial_src.as_ptr(), src_ptr, total_bytes);
        (budget_ptr as *mut u32).write_volatile(0);
        std::ptr::write_bytes(readback_ptr, 0, total_bytes);
    }

    assert!(record_clamp_as(
        &warp.clamp,
        &warp.list,
        (&dst_buf, D3D12_RESOURCE_STATE_COMMON),
        budget_gpu,
        (&src_buf, 0),
        None,
        (KIND_INDEXED, STRIDE, RECORDS),
        false,
    ));

    // SAFETY: open command list; copy clamped scratch buffer (left
    // readable as arguments) for verification.
    unsafe {
        crate::barstat::rb(&warp.list, &[transition(
            &dst_buf,
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        )]);
        warp.list
            .CopyBufferRegion(&readback_buf, 0, &dst_buf, 0, total_bytes as u64);
    }
    warp.submit_and_wait();

    // SAFETY: GPU work completed.
    let (spent, after_src, out_words) = unsafe {
        let spent = (budget_ptr as *const u32).read_volatile();
        let after_src = std::slice::from_raw_parts(src_ptr.cast_const(), total_bytes).to_vec();
        let out_words = std::slice::from_raw_parts(
            readback_ptr.cast::<u32>().cast_const(),
            total_bytes / 4,
        )
        .to_vec();
        (spent, after_src, out_words)
    };

    assert_eq!(
        spent, BUDGET_CAP,
        "budget must saturate at BUDGET without wrapping"
    );
    assert_eq!(after_src, initial_src, "src_args must remain untouched");

    let mut kept = 0usize;
    let mut zeroed = 0usize;
    for i in 0..RECORDS as usize {
        let rec = &out_words[i * 6..(i + 1) * 6];
        if rec[0] == (1 << 22) && rec[1] == 16 {
            kept += 1;
        } else {
            assert_eq!((rec[0], rec[1]), (0, 0), "excess draw must be zeroed");
            zeroed += 1;
        }
        assert_eq!(rec[2], 1000 + i as u32);
        assert_eq!(rec[3], (-200i32 + i as i32) as u32);
        assert_eq!(rec[4], 5000 + i as u32);
        assert_eq!(rec[5], 0xCAFE_0000 | (i as u32));
    }
    assert_eq!((kept, zeroed), (2, (RECORDS as usize) - 2));
}

/// Exercises `HostList::indirect_scratch`, `bound`, the scratch buffer's
/// tracked state, `Host::execute`, and `HostList::reset` end-to-end on
/// the host device.
#[test]
fn host_list_reuses_and_grows_scratch_across_submissions() {
    let Some(host) = super::host() else {
        return;
    };
    // What earlier tests left in the debug layer's queue, if it is on.
    let _ = host.log_messages();
    let Ok(list) = host.new_list() else {
        return;
    };
    let Some((src_buf, src_ptr)) = host.shared_buffer(256 << 10) else {
        return;
    };
    let Some((count_buf, count_ptr)) = host.shared_buffer(256) else {
        return;
    };
    // SAFETY: mapped host buffers.
    unsafe {
        std::ptr::write_bytes(src_ptr, 0x7F, 256 << 10);
        (count_ptr as *mut u32).write_volatile(2);
    }

    let args = D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT;
    // First two calls fit inside the initial 64 KiB scratch buffer and
    // must reuse the exact same `ID3D12Resource`, which stays readable
    // as arguments between them.
    let b1 = bound(&list, (&src_buf, 0), Some((&count_buf, 0)), (0, 16, 64), true).unwrap();
    assert_eq!(
        list.indirect_state(&b1),
        args,
        "a clamp leaves the scratch readable as arguments"
    );
    let b2 = bound(&list, (&src_buf, 64), Some((&count_buf, 0)), (1, 20, 128), true).unwrap();
    assert_eq!(
        b1.as_raw(),
        b2.as_raw(),
        "scratch buffer within capacity must be reused"
    );
    assert_eq!(list.indirect_state(&b2), args);

    // A call needing >64 KiB grows the scratch buffer mid-list while keeping
    // `b1` alive until reset. The new buffer starts out common.
    let grown = list.indirect_scratch(5000 * 20).unwrap();
    assert_eq!(
        list.indirect_state(&grown),
        D3D12_RESOURCE_STATE_COMMON,
        "a new scratch buffer is common"
    );
    let b3 = bound(&list, (&src_buf, 0), Some((&count_buf, 0)), (1, 20, 5000), true).unwrap();
    assert_eq!(b3.as_raw(), grown.as_raw());
    assert_ne!(
        b3.as_raw(),
        b1.as_raw(),
        "larger request must grow scratch buffer"
    );
    assert_eq!(list.indirect_state(&b3), args);
    assert_eq!(
        list.indirect_state(&b1),
        D3D12_RESOURCE_STATE_COMMON,
        "the replaced buffer went back to common"
    );

    list.close();
    // With the debug layer on (`VICTORY_D3D12_DEBUG=1`, diagnostics):
    // every barrier recorded named the state the buffer was in. Read
    // before the submission, which moves the messages to the log.
    assert_eq!(host.log_messages(), None, "the debug layer found an error");
    host.execute(&[&list]);
    list.reset();

    // After reset, requests up to the grown high-water mark reuse `b3` with
    // zero new allocations; the buffer decayed to common when the
    // submission ran.
    assert_eq!(
        list.indirect_state(&b3),
        D3D12_RESOURCE_STATE_COMMON,
        "a reset list starts with a common scratch buffer"
    );
    let b4 = bound(&list, (&src_buf, 0), Some((&count_buf, 0)), (1, 20, 4096), true).unwrap();
    assert_eq!(
        b4.as_raw(),
        b3.as_raw(),
        "grown scratch buffer must persist across reset"
    );
    assert_eq!(list.indirect_state(&b4), args);
    list.close();
    assert_eq!(host.log_messages(), None, "the debug layer found an error");
    host.execute(&[&list]);
    list.reset();
}

/// A group charges its records in lane order: with 300 left of the
/// budget, the first draw (100) fits, the second (250) does not and
/// takes the rest, and the ones after it run empty. (Racing for the
/// word record by record, which of them fitted was up to the GPU.)
#[test]
fn warp_a_group_charges_its_records_in_lane_order() {
    let Some((left, out)) = four_records_of_a_group(true) else {
        return;
    };
    assert_eq!(out[0..4], [100, 1, 7, 9], "the first record fits");
    for i in 1..4 {
        assert_eq!(out[i * 4..i * 4 + 4], [0, 0, 7, 9], "record {i} runs empty");
    }
    assert_eq!(left, 0, "the record that did not fit took the rest");
}

/// As above where a record that does not fit takes nothing
/// (`VICTORY_INDIRECT_REST=0`): those after it that fit run.
#[test]
fn warp_a_record_that_does_not_fit_may_take_nothing() {
    let Some((left, out)) = four_records_of_a_group(false) else {
        return;
    };
    for (i, count) in [100, 0, 50, 100].into_iter().enumerate() {
        assert_eq!(out[i * 4..i * 4 + 4], [count, count.min(1), 7, 9], "record {i}");
    }
    assert_eq!(left, 50);
}

/// Draws of 100, 250, 50 and 100 with 300 left of the budget: what is
/// left then, and the records as clamped.
fn four_records_of_a_group(rest: bool) -> Option<(u32, Vec<u32>)> {
    let mut warp = WarpHarness::new()?;
    let source = SOURCE.replace("REST ?", if rest { "true ?" } else { "false ?" });
    let clamp = make_from(&warp.device, &source).expect("the clamp must compile on WARP");
    const KIND_DRAW: u32 = 0;
    const STRIDE: u32 = 16;
    const BUDGET_CAP: u32 = 1 << 27;
    let counts = [100u32, 250, 50, 100];
    let total = counts.len() * STRIDE as usize;
    let (src_buf, src_ptr, _) = warp.shared_buffer(total as u64);
    let (_budget_buf, budget_ptr, budget_gpu) = warp.shared_buffer(256);
    let (readback_buf, readback_ptr, _) = warp.shared_buffer(total as u64);
    let dst_buf = warp.default_uav(total as u64);
    // SAFETY: mapped buffers of these sizes.
    unsafe {
        for (i, &count) in counts.iter().enumerate() {
            let words = [count, 1, 7, 9];
            std::ptr::copy_nonoverlapping(
                words.as_ptr().cast::<u8>(),
                src_ptr.add(i * STRIDE as usize),
                16,
            );
        }
        std::ptr::write_bytes(budget_ptr, 0, 256);
        (budget_ptr as *mut u32).write_volatile(BUDGET_CAP - 300);
    }
    assert!(record_clamp_as(
        &clamp,
        &warp.list,
        (&dst_buf, D3D12_RESOURCE_STATE_COMMON),
        budget_gpu,
        (&src_buf, 0),
        None,
        (KIND_DRAW, STRIDE, counts.len() as u32),
        false,
    ));
    // SAFETY: an open list; the clamped records are copied for the check.
    unsafe {
        crate::barstat::rb(&warp.list, &[transition(
            &dst_buf,
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        )]);
        warp.list.CopyBufferRegion(&readback_buf, 0, &dst_buf, 0, total as u64);
    }
    warp.submit_and_wait();
    // SAFETY: the work is done; mapped buffers.
    let (spent, out) = unsafe {
        (
            (budget_ptr as *const u32).read_volatile(),
            std::slice::from_raw_parts(readback_ptr.cast::<u32>().cast_const(), total / 4)
                .to_vec(),
        )
    };
    Some((BUDGET_CAP - spent, out))
}

/// The list's budget starts empty at each submission, wherever it
/// lives (the card's copy is zeroed in the list): a recording whose
/// clamps spend all of it is followed, after the reset, by one whose
/// small record still runs.
#[test]
fn host_list_budget_starts_empty_at_each_submission() {
    let Some(host) = super::host() else {
        return;
    };
    let Ok(list) = host.new_list() else {
        return;
    };
    let _ = host.log_messages();
    let worker = compile_cs(&host.device, WORKER_CS).expect("worker shader must compile");
    const KIND_DISPATCH: u32 = 2;
    const STRIDE: u32 = 12;
    let signature = {
        let arg = D3D12_INDIRECT_ARGUMENT_DESC {
            Type: D3D12_INDIRECT_ARGUMENT_TYPE(KIND_DISPATCH as i32),
            ..Default::default()
        };
        let desc = D3D12_COMMAND_SIGNATURE_DESC {
            ByteStride: STRIDE,
            NumArgumentDescs: 1,
            pArgumentDescs: &arg,
            NodeMask: 0,
        };
        let mut sig: Option<ID3D12CommandSignature> = None;
        // SAFETY: a valid single-argument command signature description.
        unsafe {
            host.device
                .CreateCommandSignature(&desc, None::<&ID3D12RootSignature>, &mut sig)
                .unwrap();
        }
        sig.unwrap()
    };
    // Two records of 65,535 x 16 groups (64 threads each, 2^26 - 2,048
    // threads), then one of 32 groups (2,048 threads): together exactly
    // the budget, so the small record after them does not fit whether
    // or not a record that does not fit takes the rest (`rest`).
    let Some((big, big_ptr)) = host.shared_buffer(3 * u64::from(STRIDE)) else {
        return;
    };
    let Some((small, small_ptr)) = host.shared_buffer(u64::from(STRIDE)) else {
        return;
    };
    let Some((hits_buf, hits_ptr)) = host.shared_buffer(256) else {
        return;
    };
    // SAFETY: mapped buffers of these sizes; nothing runs yet.
    unsafe {
        for i in 0..3 {
            let words = if i < 2 { [65535u32, 16, 1] } else { [32, 1, 1] };
            std::ptr::copy_nonoverlapping(
                words.as_ptr().cast::<u8>(),
                big_ptr.add(i * STRIDE as usize),
                12,
            );
        }
        std::ptr::copy_nonoverlapping([33u32, 1, 1].as_ptr().cast::<u8>(), small_ptr, 12);
        std::ptr::write_bytes(hits_ptr, 0, 256);
    }
    // SAFETY: a live buffer.
    let hits_gpu = unsafe { hits_buf.GetGPUVirtualAddress() };
    for round in 0..2 {
        // SAFETY: mapped buffer; nothing runs yet.
        unsafe {
            std::ptr::write_bytes(hits_ptr, 0, 256);
        }
        // Spends the budget (clamped, not executed), then one group.
        bound(&list, (&big, 0), None, (KIND_DISPATCH, STRIDE, 3), true).unwrap();
        let scratch = bound(&list, (&small, 0), None, (KIND_DISPATCH, STRIDE, 1), true).unwrap();
        // SAFETY: an open list; the worker's root signature and
        // pipeline; buffers the test holds until the list has run.
        unsafe {
            list.list.SetComputeRootSignature(&worker.root);
            list.list.SetPipelineState(&worker.pso);
            list.list.SetComputeRootUnorderedAccessView(0, hits_gpu);
            list.list.ExecuteIndirect(&signature, 1, &scratch, 0, None, 0);
        }
        list.close();
        assert_eq!(host.log_messages(), None, "the debug layer found an error");
        host.execute(&[&list]);
        list.reset();
        // SAFETY: the list has run; a mapped buffer.
        let hits = unsafe { (hits_ptr as *const u32).read_volatile() };
        // The small record comes after the big ones spent the budget:
        // it runs empty, in every round alike (none carries over).
        assert_eq!(hits, 0, "round {round}: the spent budget empties the record after it");
    }
    // A recording with only the small record: the budget is empty
    // again, so it runs.
    unsafe { std::ptr::copy_nonoverlapping([1u32, 1, 1].as_ptr().cast::<u8>(), small_ptr, 12); }
    let scratch = bound(&list, (&small, 0), None, (KIND_DISPATCH, STRIDE, 1), true).unwrap();
    // SAFETY: as above.
    unsafe {
        list.list.SetComputeRootSignature(&worker.root);
        list.list.SetPipelineState(&worker.pso);
        list.list.SetComputeRootUnorderedAccessView(0, hits_gpu);
        list.list.ExecuteIndirect(&signature, 1, &scratch, 0, None, 0);
    }
    list.close();
    assert_eq!(host.log_messages(), None, "the debug layer found an error");
    host.execute(&[&list]);
    list.reset();
    // SAFETY: the list has run; a mapped buffer.
    let hits = unsafe { (hits_ptr as *const u32).read_volatile() };
    assert_eq!(hits, 1, "the budget starts empty at the next submission");
}

/// Records the dispatch records `groups` (three words each, `step`
/// bytes apart, the rest of each record ones) into a fresh mapped
/// buffer of `warp`'s device.
fn dispatch_records(warp: &WarpHarness, groups: &[u32], step: u32) -> ID3D12Resource {
    let total = groups.len() * step as usize;
    let (buffer, ptr, _) = warp.shared_buffer(total as u64);
    let mut bytes = vec![0xffu8; total];
    for (i, &g) in groups.iter().enumerate() {
        for (w, word) in [g, 1, 1].into_iter().enumerate() {
            let at = i * step as usize + w * 4;
            bytes[at..at + 4].copy_from_slice(&word.to_le_bytes());
        }
    }
    // SAFETY: the mapping holds `total` bytes.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, total) };
    buffer
}

/// Two windows in one list, as `crate::draw` records them: each clamps
/// its records ahead, then one execution per record reads the scratch
/// buffer with no barrier between them; the second clamp moves the
/// scratch buffer straight from arguments back to unordered access.
/// Every record runs once, with the group count it asked for.
#[test]
fn warp_window_executions_read_their_records_with_no_barrier_between() {
    let Some(mut warp) = WarpHarness::new() else {
        return;
    };
    const KIND_DISPATCH: u32 = 2;
    // The title names 12 bytes and keeps its records 32 apart.
    const STRIDE: u32 = 12;
    const STEP: u32 = 32;
    let windows: [&[u32]; 2] = [&[1, 2, 3, 4], &[10, 11, 12, 13]];
    let sources: Vec<ID3D12Resource> =
        windows.iter().map(|g| dispatch_records(&warp, g, STEP)).collect();
    let (_budget_buf, budget_ptr, budget_gpu) = warp.shared_buffer(256);
    let (_hits_buf, hits_ptr, hits_gpu) = warp.shared_buffer(256);
    let dst_buf = warp.default_uav(u64::from(STEP) * 4);
    let sig = warp.signature(KIND_DISPATCH, STRIDE);
    // SAFETY: mapped buffers of these sizes.
    unsafe {
        std::ptr::write_bytes(budget_ptr, 0, 256);
        std::ptr::write_bytes(hits_ptr, 0, 256);
    }
    let mut state = D3D12_RESOURCE_STATE_COMMON;
    for (groups, src) in windows.iter().zip(&sources) {
        assert!(record_clamp_as(
            &warp.clamp,
            &warp.list,
            (&dst_buf, state),
            budget_gpu,
            (src, 0),
            None,
            (KIND_DISPATCH, STEP, groups.len() as u32),
            true,
        ));
        state = D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT;
        // SAFETY: an open list; the worker's root signature and
        // pipeline; the scratch buffer is readable as arguments.
        unsafe {
            warp.list.SetComputeRootSignature(&warp.worker.root);
            warp.list.SetPipelineState(&warp.worker.pso);
            warp.list.SetComputeRootUnorderedAccessView(0, hits_gpu);
            for i in 0..groups.len() as u64 {
                warp.list.ExecuteIndirect(&sig, 1, &dst_buf, i * u64::from(STEP), None, 0);
            }
        }
    }
    warp.submit_and_wait();
    // SAFETY: the work is done; mapped buffers.
    let (hits, spent) = unsafe {
        (
            (hits_ptr as *const u32).read_volatile(),
            (budget_ptr as *const u32).read_volatile(),
        )
    };
    let expected: u32 = windows.iter().flat_map(|g| g.iter()).sum();
    assert_eq!(hits, expected, "every record of both windows runs once");
    assert_eq!(spent, expected * 64, "and is charged what it asked for");
}

/// The windows of `warp_window_executions_read_their_records_with_no_barrier_between`
/// through a host list (`bound_ahead`, the list's tracked scratch state,
/// `Host::execute`), twice: on the first recording the scratch buffer
/// starts common, on the second (after the reset) it starts common
/// again. With the debug layer on (`VICTORY_D3D12_DEBUG=1` in a
/// diagnostics build) no barrier names a state the buffer is not in.
#[test]
fn host_list_window_executions_need_no_barrier_of_their_own() {
    let Some(host) = super::host() else {
        return;
    };
    // What earlier tests left in the debug layer's queue, if it is on.
    let _ = host.log_messages();
    let Ok(list) = host.new_list() else {
        return;
    };
    let worker = compile_cs(&host.device, WORKER_CS).expect("worker shader must compile");
    const KIND_DISPATCH: u32 = 2;
    const STRIDE: u32 = 12;
    const STEP: u32 = 32;
    let signature = {
        let arg = D3D12_INDIRECT_ARGUMENT_DESC {
            Type: D3D12_INDIRECT_ARGUMENT_TYPE(KIND_DISPATCH as i32),
            ..Default::default()
        };
        let desc = D3D12_COMMAND_SIGNATURE_DESC {
            ByteStride: STRIDE,
            NumArgumentDescs: 1,
            pArgumentDescs: &arg,
            NodeMask: 0,
        };
        let mut sig: Option<ID3D12CommandSignature> = None;
        // SAFETY: a valid single-argument command signature description.
        unsafe {
            host.device
                .CreateCommandSignature(&desc, None::<&ID3D12RootSignature>, &mut sig)
                .unwrap();
        }
        sig.unwrap()
    };
    let windows: [&[u32]; 2] = [&[1, 2, 3, 4], &[10, 11, 12, 13]];
    let mut sources = Vec::new();
    for groups in windows {
        let total = groups.len() * STEP as usize;
        let Some((buffer, ptr)) = host.shared_buffer(total as u64) else {
            return;
        };
        let mut bytes = vec![0xffu8; total];
        for (i, &g) in groups.iter().enumerate() {
            for (w, word) in [g, 1, 1].into_iter().enumerate() {
                let at = i * STEP as usize + w * 4;
                bytes[at..at + 4].copy_from_slice(&word.to_le_bytes());
            }
        }
        // SAFETY: the mapping holds `total` bytes.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, total) };
        sources.push(buffer);
    }
    let Some((hits_buf, hits_ptr)) = host.shared_buffer(256) else {
        return;
    };
    let expected: u32 = windows.iter().flat_map(|g| g.iter()).sum();
    // SAFETY: a live buffer.
    let hits_gpu = unsafe { hits_buf.GetGPUVirtualAddress() };
    for _ in 0..2 {
        // SAFETY: the mapping holds 256 bytes; nothing runs.
        unsafe { std::ptr::write_bytes(hits_ptr, 0, 256) };
        for (groups, src) in windows.iter().zip(&sources) {
            let spec = (KIND_DISPATCH, STEP, groups.len() as u32);
            let scratch = bound_ahead(&list, (src, 0), spec, true).unwrap();
            assert_eq!(list.indirect_state(&scratch), D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT);
            // SAFETY: an open list; the worker's root signature and
            // pipeline; buffers the test holds until the list has run.
            unsafe {
                list.list.SetComputeRootSignature(&worker.root);
                list.list.SetPipelineState(&worker.pso);
                list.list.SetComputeRootUnorderedAccessView(0, hits_gpu);
                for i in 0..groups.len() as u64 {
                    let at = i * u64::from(STEP);
                    list.list.ExecuteIndirect(&signature, 1, &scratch, at, None, 0);
                }
            }
        }
        list.close();
        // With the debug layer on: nothing it objects to was recorded.
        // Read before the submission, which moves the messages to the log.
        assert_eq!(host.log_messages(), None, "the debug layer found an error");
        host.execute(&[&list]);
        list.reset();
        // SAFETY: the list has run; a mapped buffer.
        let hits = unsafe { (hits_ptr as *const u32).read_volatile() };
        assert_eq!(hits, expected, "every record of both windows runs once");
    }
}

/// A command signature of one argument of `kind` on `device`.
fn one_argument(device: &ID3D12Device, kind: u32, stride: u32) -> ID3D12CommandSignature {
    let arg = D3D12_INDIRECT_ARGUMENT_DESC {
        Type: D3D12_INDIRECT_ARGUMENT_TYPE(kind as i32),
        ..Default::default()
    };
    let desc = D3D12_COMMAND_SIGNATURE_DESC {
        ByteStride: stride,
        NumArgumentDescs: 1,
        pArgumentDescs: &arg,
        NodeMask: 0,
    };
    let mut sig: Option<ID3D12CommandSignature> = None;
    // SAFETY: a valid single-argument command signature description.
    unsafe {
        device.CreateCommandSignature(&desc, None::<&ID3D12RootSignature>, &mut sig).unwrap();
    }
    sig.unwrap()
}

/// An AMD or NVIDIA card runs every group of an indirect dispatch of more than
/// 65,535, each under its own number: the title's tile lists
/// ([`widest`]), clamped one by one and in a batch. Others are not asked.
#[test]
fn card_runs_wide_indirect_dispatches() {
    const CS: &str = r#"
#define RS "UAV(u0)"
RWByteAddressBuffer seen : register(u0);
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main(uint3 group : SV_GroupID, uint3 thread : SV_DispatchThreadID) {
uint was;
seen.InterlockedAdd(0, 1, was);
seen.InterlockedMax(4, group.x, was);
seen.InterlockedMax(8, thread.x, was);
seen.InterlockedAdd(16 + group.x * 4, 1, was);
}
"#;
    let Some(mut gpu) = WarpHarness::on(false) else {
        return;
    };
    if !wide_card(&gpu.device) || widest(true) == 65_535 {
        return;
    }
    let worker = compile_cs(&gpu.device, CS).expect("the worker must compile");
    let pass = make_from(&gpu.device, batch::SOURCE).expect("the batched clamp must compile");
    let sig = gpu.signature(2, 12);
    for asked in [67_440u32, 115_200, 1 << 20, (1 << 20) + 1] {
        let runs = if asked > 1 << 20 { 65_535 } else { asked };
        for batched in [false, true] {
            let (src, src_ptr, src_gpu) = gpu.shared_buffer(1024);
            let (_budget, budget_ptr, budget_gpu) = gpu.shared_buffer(256);
            let (_table, table_ptr, table_gpu) = gpu.shared_buffer(batch::TABLE);
            let size = 16 + (4 << 20) + 16;
            let seen = gpu.default_uav(size);
            let (back, back_ptr, _) = gpu.shared_buffer(size);
            let dst = gpu.default_uav(64 << 10);
            // SAFETY: mapped buffers, which nothing reads yet; an open
            // list and live buffers.
            unsafe {
                std::ptr::write_bytes(budget_ptr, 0, 256);
                for (w, word) in [asked, 1, 1].into_iter().enumerate() {
                    src_ptr.cast::<u32>().add(w).write_volatile(word);
                }
                if batched {
                    let mut ids = [0u64; batch::SOURCES];
                    ids[0] = 1;
                    batch::record(&pass, &gpu.list, (&dst, D3D12_RESOURCE_STATE_COMMON), budget_gpu, [src_gpu; batch::SOURCES], table_gpu, true);
                    assert_eq!(batch::Table::new(table_ptr, 0, ids).place(1, 0, 2), Some(0));
                } else {
                    let to = (&dst, D3D12_RESOURCE_STATE_COMMON);
                    assert!(record_clamp_as(&gpu.clamp, &gpu.list, to, budget_gpu, (&src, 0), None, (2, 12, 1), false));
                }
                gpu.list.SetComputeRootSignature(&worker.root);
                gpu.list.SetPipelineState(&worker.pso);
                gpu.list.SetComputeRootUnorderedAccessView(0, seen.GetGPUVirtualAddress());
                gpu.list.ExecuteIndirect(&sig, 1, &dst, 0, None, 0);
                crate::barstat::rb(&gpu.list, &[uav_barrier()]);
                crate::barstat::rb(&gpu.list, &[transition(&seen, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                gpu.list.CopyBufferRegion(&back, 0, &seen, 0, size);
            }
            gpu.submit_and_wait();
            // SAFETY: the list has run; mapped words.
            let word = |i: usize| unsafe { back_ptr.cast::<u32>().add(i).read_volatile() };
            assert_eq!([word(0), word(1), word(2)], [runs, runs - 1, runs - 1], "asked for {asked}, batched {batched}");
            let wrong = (0..runs as usize).find(|&g| word(4 + g) != 1);
            assert_eq!((wrong, word(4 + runs as usize)), (None, 0), "every group once, asked for {asked}");
        }
    }
}

/// Exercises all 16 source buffers (`t0..t15`) across draw, indexed,
/// dispatch, and mesh kinds on both the single-wave (`<= 32`) and
/// multi-wave (`> 32`) paths of the SM 6.0 batched clamp on hardware.
#[test]
fn card_batch_16_sources_all_kinds() {
    let Some(mut gpu) = WarpHarness::on(false) else {
        return;
    };
    let pass = make_from(&gpu.device, batch::SOURCE).expect("SM 6.0 batch clamp must compile");
    let mut src_bufs = Vec::with_capacity(batch::SOURCES);
    let mut src_gpus = [0u64; batch::SOURCES];
    let mut ids = [0u64; batch::SOURCES];
    for s in 0..batch::SOURCES {
        let (buf, ptr, va) = gpu.shared_buffer(4096);
        // SAFETY: 4 KiB mapped upload buffer; fill 4 records (kinds 0, 1, 2, 10) at 32-byte stride.
        unsafe {
            let base = ptr.cast::<u32>();
            // kind 0 (draw, 4 words): vertex_count, instance_count, start_vertex, start_instance
            let d0 = [100 + s as u32, 2, s as u32, 7];
            for (w, &val) in d0.iter().enumerate() {
                base.add(w).write_volatile(val);
            }
            // kind 1 (indexed, 5 words) at offset 32
            let d1 = [200 + s as u32, 3, 10 + s as u32, 20, 30];
            for (w, &val) in d1.iter().enumerate() {
                base.add(8 + w).write_volatile(val);
            }
            // kind 2 (dispatch, 3 words) at offset 64
            let d2 = [4 + s as u32, 2, 1];
            for (w, &val) in d2.iter().enumerate() {
                base.add(16 + w).write_volatile(val);
            }
            // kind 10 (mesh, 3 words, console supplies X only) at offset 96
            let d3 = [16 + s as u32, 0, 0];
            for (w, &val) in d3.iter().enumerate() {
                base.add(24 + w).write_volatile(val);
            }
        }
        src_bufs.push(buf);
        src_gpus[s] = va;
        ids[s] = (s + 1) as u64;
    }
    let (_budget, budget_ptr, budget_gpu) = gpu.shared_buffer(256);
    let (_table, table_ptr, table_gpu) = gpu.shared_buffer(batch::TABLE);
    let dst = gpu.default_uav(64 << 10);
    let (back, back_ptr, _) = gpu.shared_buffer(64 << 10);
    for &count_mode in &[16usize, 64usize] {
        // SAFETY: mapped buffers; GPU idle.
        unsafe { std::ptr::write_bytes(budget_ptr, 0, 256) };
        // SAFETY: `table_ptr` is `batch::TABLE` mapped upload bytes.
        let mut table = unsafe { batch::Table::new(table_ptr, 0, ids) };
        let mut expected: Vec<(u64, Vec<u32>)> = Vec::new();
        for j in 0..count_mode {
            let s = j % batch::SOURCES;
            let (kind, off, exp) = match j % 4 {
                0 => (0u32, 0u64, vec![100 + s as u32, 2, s as u32, 7]),
                1 => (1u32, 32u64, vec![200 + s as u32, 3, 10 + s as u32, 20, 30]),
                2 => (2u32, 64u64, vec![4 + s as u32, 2, 1]),
                _ => (10u32, 96u64, vec![16 + s as u32, 1, 1]),
            };
            let at = table.place(ids[s], off, kind).expect("place job");
            expected.push((at, exp));
        }
        batch::record(&pass, &gpu.list, (&dst, D3D12_RESOURCE_STATE_COMMON), budget_gpu, src_gpus, table_gpu, true);
        // SAFETY: copy clamped output back to readback buffer.
        unsafe {
            crate::barstat::rb(&gpu.list, &[transition(&dst, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            gpu.list.CopyBufferRegion(&back, 0, &dst, 0, (count_mode as u64) * u64::from(batch::SLOT));
            crate::barstat::rb(&gpu.list, &[transition(&dst, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)]);
        }
        gpu.submit_and_wait();
        for (idx, (at, exp)) in expected.iter().enumerate() {
            // SAFETY: GPU finished copying into `back_ptr`.
            let got: Vec<u32> = (0..exp.len())
                .map(|w| unsafe { back_ptr.cast::<u32>().add((*at as usize) / 4 + w).read_volatile() })
                .collect();
            assert_eq!(got, *exp, "count_mode={count_mode} job={idx} at={at}");
        }
    }
    drop(src_bufs);
}

/// What a batch's table says of records added to it: one job per
/// record, charged for every execution that reads it, and none for what
/// the pass cannot read.
#[test]
fn batch_tables() {
    use batch::{JOBS, SLOT, TABLE, TIMES, Table, job};
    let mut memory = vec![0xffff_ffffu32; TABLE as usize / 4 + 1];
    // SAFETY: the vector holds the table and outlives its use.
    let mut ids = [0u64; batch::SOURCES];
    ids[0] = 7;
    ids[1] = 9;
    let mut t = unsafe { Table::new(memory.as_mut_ptr().cast(), 4096, ids) };
    assert_eq!(t.place(7, 64, 10), Some(4096));
    assert_eq!(t.place(9, 64, 10), Some(4096 + u64::from(SLOT)));
    assert_eq!(t.place(7, 64, 2), Some(4096 + 2 * u64::from(SLOT)), "another kind is another record");
    // The same record again: the same place, charged twice.
    assert_eq!(t.place(9, 64, 10), Some(4096 + u64::from(SLOT)));
    assert_eq!(&memory[..4], [3, 0xffff_ffff, 0xffff_ffff, 0xffff_ffff]);
    assert_eq!(memory[4..8], [job(0, 10, 1), 64, 4096, 0]);
    assert_eq!(memory[8..12], [job(1, 10, 2), 64, 4096 + SLOT, 0]);
    assert_eq!(job(1, 10, 2), 1 | 10 << 4 | 3 << 8 | 2 << 16);
    // Not a copy of the pass, not on 4 bytes, past 32 bits, not a kind.
    for (id, offset, kind) in [(8, 64, 10), (7, 66, 10), (7, 1 << 32, 10), (7, u64::from(u32::MAX) & !3, 10), (7, 64, 3)] {
        assert_eq!(t.place(id, offset, kind), None);
    }
    // Read more often than one job may be charged for: another job.
    for _ in 1..TIMES {
        assert_eq!(t.place(7, 64, 10), Some(4096));
    }
    assert_eq!(t.place(7, 64, 10), Some(4096 + 3 * u64::from(SLOT)));
    assert_eq!(t.place(7, 64, 10), Some(4096 + 3 * u64::from(SLOT)));
    for i in 4..u64::from(JOBS) {
        assert_eq!(t.place(7, 1024 + 16 * i, 0), Some(4096 + i * u64::from(SLOT)));
    }
    assert_eq!(t.place(7, 1024, 1), None, "full");
    assert_eq!(t.place(7, 1024 + 16 * 5, 0), Some(4096 + 5 * u64::from(SLOT)));
    assert_eq!((memory[0], memory[TABLE as usize / 4]), (JOBS, 0xffff_ffff));
}

/// A batch clamps records exactly as the clamp of one execution does, of
/// any kind, sensible or not; they are added to its table after the pass
/// was recorded; it charges each as often as it is read.
#[test]
fn warp_batch_clamps_as_the_clamp_of_one_does() {
    let Some(mut warp) = WarpHarness::new() else {
        return;
    };
    let pass = make_from(&warp.device, batch::SOURCE).expect("the batched clamp must compile on WARP");
    let kinds = [0u32, 1, 2, 10];
    let values = [0u32, 1, 3, 100, 65_535, 65_536, 1 << 20, (1 << 23) - 1, 1 << 23, 1 << 24, (1 << 26) + 1, u32::MAX];
    // Every kind with many records, in two sources.
    let mut records: Vec<(u32, [u32; 5])> = Vec::new();
    for kind in kinds {
        for (i, a) in values.into_iter().enumerate() {
            for (k, b) in values.into_iter().enumerate() {
                records.push((kind, [a, b, values[(i * 3 + k) % 4], 77, 0xABCD]));
            }
        }
    }
    // In passes of so few that the budget holds whatever one asks for,
    // and one pass of them all, which it does not.
    let (src, src_ptr, src_gpu) = warp.shared_buffer(64 << 10);
    let (_other, other_ptr, other_gpu) = warp.shared_buffer(64 << 10);
    for (i, (_, words)) in records.iter().enumerate() {
        for (w, word) in words.iter().enumerate() {
            // SAFETY: 400 records of 32 bytes in 64 KiB.
            unsafe {
                src_ptr.cast::<u32>().add(i * 8 + w).write_volatile(*word);
                other_ptr.cast::<u32>().add(i * 8 + w).write_volatile(*word);
            }
        }
    }
    let (_budget, budget_ptr, budget_gpu) = warp.shared_buffer(256);
    let (back, back_ptr, _) = warp.shared_buffer(64 << 10);
    let dst = warp.default_uav(64 << 10);
    let (_table, table_ptr, table_gpu) = warp.shared_buffer(batch::TABLE);
    for (i, (kind, input)) in records.iter().enumerate().step_by(3) {
        let offset = i as u64 * 32;
        let words = batch::words(*kind).unwrap();
        let stride = words * 4;
        let read = |p: *mut u8| -> Vec<u32> {
            // SAFETY: the mapping holds more.
            (0..words as usize).map(|w| unsafe { p.cast::<u32>().add(w).read_volatile() }).collect()
        };
        let mut seen = Vec::new();
        for batched in [false, true] {
            // SAFETY: mapped buffers; nothing runs.
            unsafe { std::ptr::write_bytes(budget_ptr, 0, 256) };
            if batched {
                let mut srcs = [src_gpu; batch::SOURCES];
                srcs[1] = other_gpu;
                let mut ids = [0u64; batch::SOURCES];
                ids[0] = 1;
                ids[1] = 2;
                batch::record(&pass, &warp.list, (&dst, D3D12_RESOURCE_STATE_COMMON), budget_gpu, srcs, table_gpu, true);
                // SAFETY: the mapped table; the list has not run.
                let mut table = unsafe { batch::Table::new(table_ptr, 0, ids) };
                assert_eq!(table.place(1 + i as u64 % 2, offset, *kind), Some(0));
            } else {
                assert!(record_clamp_as(
                    &warp.clamp,
                    &warp.list,
                    (&dst, D3D12_RESOURCE_STATE_COMMON),
                    budget_gpu,
                    (&src, offset),
                    None,
                    (*kind, stride, 1),
                    false,
                ));
            }
            // SAFETY: an open list; the records are readable as arguments.
            unsafe {
                crate::barstat::rb(&warp.list, &[transition(&dst, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                warp.list.CopyBufferRegion(&back, 0, &dst, 0, u64::from(stride));
                crate::barstat::rb(&warp.list, &[transition(&dst, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)]);
            }
            warp.submit_and_wait();
            // SAFETY: the list has run; mapped words.
            let budget: Vec<u32> = (0..3).map(|k| unsafe { budget_ptr.cast::<u32>().add(k).read_volatile() }).collect();
            seen.push((read(back_ptr), budget));
        }
        if *kind == 10 && input[0] <= 65535 {
            assert_eq!(seen[1].0, [input[0], 1, 1]);
            assert_eq!(seen[1].1[0], input[0] * 128);
        }
        assert_eq!(seen[0], seen[1], "record {i} of kind {kind}: {input:?}");
    }
}

/// Records past the list's budget come out empty, and one read by many
/// executions is charged for each.
#[test]
fn warp_batch_charges_every_execution() {
    let Some(mut warp) = WarpHarness::new() else {
        return;
    };
    let pass = make_from(&warp.device, batch::SOURCE).expect("the batched clamp must compile on WARP");
    const BUDGET: u32 = 1 << 27;
    // 2^26 vertices each, as much as a draw is let run: two fill it.
    for (times, records, filled) in [(1u32, 3u64, 2usize), (2, 1, 1), (1, 1, 1), (3, 1, 0)] {
        let (_src, src_ptr, src_gpu) = warp.shared_buffer(64 << 10);
        let (_budget, budget_ptr, budget_gpu) = warp.shared_buffer(256);
        let (back, back_ptr, _) = warp.shared_buffer(1024);
        let (_table, table_ptr, table_gpu) = warp.shared_buffer(batch::TABLE);
        let dst = warp.default_uav(64 << 10);
        // SAFETY: mapped buffers, which the list has not read yet.
        let mut table = unsafe {
            std::ptr::write_bytes(budget_ptr, 0, 256);
            for r in 0..records {
                for (w, word) in [1u32 << 22, 16, 5, 6].into_iter().enumerate() {
                    src_ptr.cast::<u32>().add(r as usize * 4 + w).write_volatile(word);
                }
            }
            let mut ids = [0u64; batch::SOURCES];
            ids[0] = 1;
            batch::Table::new(table_ptr, 0, ids)
        };
        for _ in 0..times {
            for r in 0..records {
                assert_eq!(table.place(1, r * 16, 0), Some(r * u64::from(batch::SLOT)));
            }
        }
        unsafe { warp.list.ResourceBarrier(&[transition(&_budget, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]); }
        batch::record(&pass, &warp.list, (&dst, D3D12_RESOURCE_STATE_COMMON), budget_gpu, [src_gpu; batch::SOURCES], table_gpu, true);
        // SAFETY: an open list; the records are readable as arguments.
        unsafe {
            crate::barstat::rb(&warp.list, &[
                transition(&dst, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, D3D12_RESOURCE_STATE_COPY_SOURCE),
                transition(&_budget, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE),
            ]);
            warp.list.CopyBufferRegion(&back, 0, &dst, 0, 256);
            warp.list.CopyBufferRegion(&back, 512, &_budget, 0, 4);
        }
        warp.submit_and_wait();
        // SAFETY: the list has run; mapped words.
        let (spent, out): (u32, Vec<u32>) = unsafe {
            (
                back_ptr.byte_add(512).cast::<u32>().read_volatile(),
                (0..records as usize).map(|r| back_ptr.cast::<u32>().add(r * batch::SLOT as usize / 4).read_volatile()).collect(),
            )
        };
        assert_eq!(out.iter().filter(|&&v| v == 1 << 22).count(), filled, "{times} times {records}: {out:?}");
        assert!(out.iter().all(|&v| v == 0 || v == 1 << 22));
        // Each record's job charges 2^26 for every execution, in order:
        // one that does not fit takes the rest with `REST`, else nothing.
        let rest = super::rest() != 0;
        let expected = (0..records).fold(0u32, |at, _| {
            let cost = (1u32 << 26) * times;
            if BUDGET - at >= cost {
                at + cost
            } else if rest {
                BUDGET
            } else {
                at
            }
        });
        assert_eq!(spent, expected, "{times} times {records}");
    }
}

/// With `VICTORY_INDIRECT_REST=1` (`REST` enabled), an execution whose
/// cost exceeds the remaining budget is rejected (`filled == 0`) and
/// consumes the rest of the budget (`spent == BUDGET`).
#[test]
fn warp_batch_saturates_budget_when_rest_is_enabled() {
    let Some(mut warp) = WarpHarness::new() else {
        return;
    };
    let mut source = batch::SOURCE.to_string(); source = source.replace("REST ?", "true ?");
    let pass = make_from(&warp.device, &source).expect("the batched clamp with REST=1 must compile on WARP");
    const BUDGET: u32 = 1 << 27;
    for (times, records, filled) in [(1u32, 3u64, 2usize), (2, 1, 1), (1, 1, 1), (3, 1, 0)] {
        let (_src, src_ptr, src_gpu) = warp.shared_buffer(64 << 10);
        let (_budget, budget_ptr, budget_gpu) = warp.shared_buffer(256);
        let (back, back_ptr, _) = warp.shared_buffer(1024);
        let (_table, table_ptr, table_gpu) = warp.shared_buffer(batch::TABLE);
        let dst = warp.default_uav(64 << 10);
        // SAFETY: mapped buffers, which the list has not read yet.
        let mut table = unsafe {
            std::ptr::write_bytes(budget_ptr, 0, 256);
            std::ptr::write_bytes(back_ptr, 0, 1024);
            let mut ids = [0u64; batch::SOURCES];
            ids[0] = 1;
            batch::Table::new(table_ptr, 0, ids)
        };
        unsafe {
            for r in 0..records {
                for (w, word) in [1u32 << 22, 16, 5, 6].into_iter().enumerate() {
                    src_ptr.cast::<u32>().add(r as usize * 4 + w).write_volatile(word);
                }
            }
        }
        for _ in 0..times {
            for r in 0..records {
                assert_eq!(table.place(1, r * 16, 0), Some(r * u64::from(batch::SLOT)));
            }
        }
        unsafe { warp.list.ResourceBarrier(&[transition(&_budget, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]); }
        batch::record(&pass, &warp.list, (&dst, D3D12_RESOURCE_STATE_COMMON), budget_gpu, [src_gpu; batch::SOURCES], table_gpu, true);
        // SAFETY: an open list; the records are readable as arguments.
        unsafe {
            warp.list.ResourceBarrier(&[
                transition(&dst, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, D3D12_RESOURCE_STATE_COPY_SOURCE),
                transition(&_budget, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE),
            ]);
            warp.list.CopyBufferRegion(&back, 0, &dst, 0, 256);
            warp.list.CopyBufferRegion(&back, 512, &_budget, 0, 4);
        }
        warp.submit_and_wait();
        // SAFETY: the list has run; mapped words.
        let (spent, out): (u32, Vec<u32>) = unsafe {
            (
                back_ptr.byte_add(512).cast::<u32>().read_volatile(),
                (0..records as usize).map(|r| back_ptr.cast::<u32>().add(r * batch::SLOT as usize / 4).read_volatile()).collect(),
            )
        };
        assert_eq!(out.iter().filter(|&&v| v == 1 << 22).count(), filled, "{times} times {records}: {out:?}");
        assert!(out.iter().all(|&v| v == 0 || v == 1 << 22));
        assert_eq!(spent, BUDGET.min((1 << 26) * times * records as u32));
    }
}

/// Two batches through a host list, twice (the second recording finds
/// the scratch buffer as the first one's end left it): executions with
/// nothing between them read what they asked for, of two source buffers,
/// the second batch while the first one's places are still read. With
/// the debug layer on no barrier names a state the buffer is not in.
#[test]
fn host_list_batches() {
    let Some(host) = super::host() else {
        return;
    };
    let _ = host.log_messages();
    let Ok(list) = host.new_list() else {
        return;
    };
    let worker = compile_cs(&host.device, WORKER_CS).expect("worker shader must compile");
    let signature = one_argument(&host.device, 2, 12);
    let mut sources = Vec::new();
    for first in [1u32, 100] {
        let Some((buffer, ptr)) = host.shared_buffer(1024) else {
            return;
        };
        for i in 0..16u32 {
            for (w, word) in [first + i, 1, 1].into_iter().enumerate() {
                // SAFETY: inside the mapping.
                unsafe { ptr.cast::<u32>().add(i as usize * 8 + w).write_volatile(word) };
            }
        }
        sources.push(buffer);
    }
    let Some((hits_buf, hits_ptr)) = host.shared_buffer(256) else {
        return;
    };
    // SAFETY: a live buffer.
    let hits_gpu = unsafe { hits_buf.GetGPUVirtualAddress() };
    for _ in 0..2 {
        // SAFETY: the mapping holds 256 bytes; nothing runs.
        unsafe { std::ptr::write_bytes(hits_ptr, 0, 256) };
        let mut expected = 0;
        // More batches than one scratch buffer holds.
        for k in 0..12u32 {
            let (mut table, scratch) =
                open_batch(&list, (1, &sources[0]), &[(1, sources[0].clone()), (2, sources[1].clone())], true).unwrap();
            // SAFETY: an open list; the worker's root signature and
            // pipeline; buffers the test holds until the list has run.
            unsafe {
                list.list.SetComputeRootSignature(&worker.root);
                list.list.SetPipelineState(&worker.pso);
                list.list.SetComputeRootUnorderedAccessView(0, hits_gpu);
            }
            for (id, record) in [(1u64, 3 + k % 4), (2, 5), (1, 0), (2, 5)] {
                let at = table.place(id, u64::from(record) * 32, 2).unwrap();
                // SAFETY: as above.
                unsafe { list.list.ExecuteIndirect(&signature, 1, &scratch, at, None, 0) };
                expected += record + if id == 1 { 1 } else { 100 };
            }
        }
        list.close();
        assert_eq!(host.log_messages(), None, "the debug layer found an error");
        host.execute(&[&list]);
        list.reset();
        // SAFETY: the list has run; a mapped buffer.
        let hits = unsafe { (hits_ptr as *const u32).read_volatile() };
        assert_eq!(hits, expected, "every execution runs what it asked for");
    }
}

/// What clamps of a frame cost on the card one by one and in batches
/// (ignored: a measurement): 2,355 executions of an empty dispatch, in
/// 49 lists' worth of runs, as in the captured frame.
#[test]
#[ignore]
fn batch_costs() {
    let Some(mut gpu) = WarpHarness::on(false) else {
        return;
    };
    const EXECUTIONS: u32 = 2355;
    let pass = make_from(&gpu.device, batch::SOURCE).expect("the batched clamp must compile");
    let sig = gpu.signature(2, 12);
    let groups: Vec<u32> = vec![1; 2048];
    let src = dispatch_records(&gpu, &groups, 32);
    // SAFETY: a live buffer.
    let src_gpu = unsafe { src.GetGPUVirtualAddress() };
    let budget = gpu.default_uav(256);
    let hits = gpu.default_uav(256);
    // SAFETY: live buffers.
    let (budget_gpu, hits_gpu) = unsafe { (budget.GetGPUVirtualAddress(), hits.GetGPUVirtualAddress()) };
    let (_tables, tables_ptr, tables_gpu) = gpu.shared_buffer(batch::TABLE * 2400);
    let dst = gpu.default_uav(4 << 20);
    for run in [0u32, 2355 / 49, 5, 1] {
        let mut best = f64::MAX;
        for _ in 0..6 {
            let mut state = D3D12_RESOURCE_STATE_COMMON;
            let mut table = batch::Table::default();
            for i in 0..EXECUTIONS {
                if run == 0 {
                    assert!(record_clamp_as(&gpu.clamp, &gpu.list, (&dst, state), budget_gpu, (&src, u64::from(i % 2048) * 32), None, (2, 12, 1), false));
                } else if i % run == 0 {
                    let k = u64::from(i / run) * batch::TABLE;
                    batch::record(&pass, &gpu.list, (&dst, state), budget_gpu, [src_gpu; batch::SOURCES], tables_gpu + k, true);
                    // SAFETY: the mapped table; the list has not run.
                    let mut ids = [0u64; batch::SOURCES];
                    ids[0] = 1;
                    table = unsafe { batch::Table::new(tables_ptr.add(k as usize), 0, ids) };
                }
                state = D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT;
                let at = if run == 0 { 0 } else { table.place(1, u64::from(i % 2048) * 32, 2).unwrap() };
                // SAFETY: an open list; live buffers.
                unsafe {
                    if run == 0 || i % run == 0 {
                        gpu.list.SetComputeRootSignature(&gpu.worker.root);
                        gpu.list.SetPipelineState(&gpu.worker.pso);
                        gpu.list.SetComputeRootUnorderedAccessView(0, hits_gpu);
                    }
                    gpu.list.ExecuteIndirect(&sig, 1, &dst, at, None, 0);
                }
            }
            let t = std::time::Instant::now();
            gpu.submit_and_wait();
            best = best.min(t.elapsed().as_secs_f64() * 1e3);
        }
        let what = if run == 0 { "each clamped on its own".to_owned() } else { format!("a batch every {run}") };
        println!("{EXECUTIONS} indirect dispatches, {what}: {best:.2} ms");
    }
}

#[test]
fn wide_indirect_dispatch_splits_into_six_contiguous_non_overlapping_segments() {
    use victory_shader::RootType;
    use victory_shader::emit::{USER_GROUP_BASE, UserData};

    // Locates `USER_GROUP_BASE` via `RootType::Other(USER_GROUP_BASE)`.
    let ud = [
        UserData { index: 0, slot: 0, root: RootType::Constants, dword: 0 },
        UserData { index: 7, slot: 0, root: RootType::Other(USER_GROUP_BASE), dword: 0 },
    ];
    assert_eq!(user_group_base_dword(&ud), Some(7));
    assert_eq!(user_group_base_dword(&ud[..1]), None);

    // 2K tile-class dispatch: 115,200 groups -> 65,535 + 49,665 + 4 empty tail segments.
    let segs_2k = split_dispatch_x(115_200, 1, 1);
    assert_eq!(segs_2k[0], (0, 65_535, 1, 1));
    assert_eq!(segs_2k[1], (65_535, 49_665, 1, 1));
    for (k, &(base, sx, sy, sz)) in segs_2k.iter().enumerate().skip(2) {
        assert_eq!((base, sx, sy, sz), (k as u32 * 65_535, 0, 0, 0));
    }

    // 4K tile-class dispatch: 259,200 groups -> 3 full + 1 partial (62,595) + 2 empty.
    let segs_4k = split_dispatch_x(259_200, 2, 3);
    let mut covered = 0u32;
    for (k, &(base, sx, sy, sz)) in segs_4k.iter().enumerate() {
        assert_eq!(base, k as u32 * MAX_DISPATCH_X);
        assert!(sx <= MAX_DISPATCH_X);
        if sx > 0 {
            assert_eq!(base, covered, "segments must be contiguous without gaps or overlap");
            assert_eq!((sy, sz), (2, 3));
            covered += sx;
        } else {
            assert_eq!((sy, sz), (0, 0));
        }
    }
    assert_eq!(covered, 259_200);

    // Zero Y or Z produces all-empty segments.
    for &(_, sx, sy, sz) in &split_dispatch_x(100_000, 0, 1) {
        assert_eq!((sx, sy, sz), (0, 0, 0));
    }

    // `batch::Table::place` reserves 3 consecutive 32B slots (96B) for `SPLIT_DISPATCH_KIND`.
    let mut backing = vec![0u8; batch::TABLE as usize];
    let mut ids = [0u64; batch::SOURCES];
    ids[0] = 42;
    // SAFETY: `backing` is `batch::TABLE` bytes and stays alive for `table`.
    let mut table = unsafe { batch::Table::new(backing.as_mut_ptr(), 0, ids) };
    let a = table.place(42, 0, SPLIT_DISPATCH_KIND).unwrap();
    let b = table.place(42, 12, 2).unwrap();
    assert_eq!(a, 0);
    assert_eq!(b, u64::from(3 * batch::SLOT));
    // Re-requesting the same split job deduplicates and returns the same 96B offset.
    assert_eq!(table.place(42, 0, SPLIT_DISPATCH_KIND), Some(0));
}

#[test]
fn needs_indirect_split_skips_wide_cards_unless_wide_disabled() {
    // Wide cards (NVIDIA / AMD) run native wide indirect dispatches unless opted out.
    assert!(!needs_indirect_split(true, None));
    assert!(!needs_indirect_split(true, Some("1")));
    assert!(!needs_indirect_split(true, Some("force")));
    assert!(needs_indirect_split(true, Some("0")));

    // Non-wide cards split into 6 segments unless forced wide.
    assert!(needs_indirect_split(false, None));
    assert!(needs_indirect_split(false, Some("1")));
    assert!(needs_indirect_split(false, Some("0")));
    assert!(!needs_indirect_split(false, Some("force")));
}
