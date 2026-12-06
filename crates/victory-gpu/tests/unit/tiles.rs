use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Interface, s};

use super::*;
use crate::host::{compile, transition, warp_adapter};

const SIDE: u32 = 1024;
const LEVELS: u16 = 11;

/// Two views of one texture read at the same place and level: the
/// first as the layer makes it for a texture whose level 0 has no
/// memory, the second as the title asked.
const LOOK: &str = r#"
#define RS "DescriptorTable(SRV(t0, numDescriptors = 2)), UAV(u0), StaticSampler(s0, filter = FILTER_MIN_MAG_MIP_POINT)"
Texture2D<float4> clamped : register(t0);
Texture2D<float4> whole : register(t1);
SamplerState nearest : register(s0);
RWByteAddressBuffer words : register(u0);
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void look() {
float4 a = clamped.SampleLevel(nearest, float2(0.3, 0.3), 0);
float4 b = whole.SampleLevel(nearest, float2(0.3, 0.3), 0);
words.Store(0, (uint)(a.x * 255.0 + 0.5));
words.Store(4, (uint)(b.x * 255.0 + 0.5));
}
"#;

/// Where each level of a texture lies in a buffer of all of them: its
/// place, its rows, the bytes of a row that are the level's own, and
/// the buffer's bytes.
struct Laid {
    footprints: Vec<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>,
    rows: Vec<u32>,
    wide: Vec<u64>,
    total: u64,
}

struct Rig {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    event: HANDLE,
    submitted: u64,
    /// The debug layer's messages, if Windows has the layer.
    messages: Option<ID3D12InfoQueue>,
    /// What the test is doing, for the message when it stops.
    step: &'static str,
    /// On the card, not on the software adapter.
    card: bool,
}

impl Rig {
    /// The software adapter, or the default one with
    /// `VICTORY_TILES_TEST_CARD=1`; `None` without one, without tiled
    /// resources of tier 2, or on the card without the debug layer.
    fn new() -> Option<Rig> {
        // SAFETY: plain object creation on a device of our own.
        unsafe {
            let card = std::env::var_os("VICTORY_TILES_TEST_CARD").is_some_and(|v| v == "1");
            // The debug layer, before the device is made: a call that
            // is not well formed is then refused and named by the
            // runtime, not handed to the driver.
            let mut layer: Option<ID3D12Debug> = None;
            let layered = D3D12GetDebugInterface(&mut layer).is_ok() && layer.is_some();
            layer.iter().for_each(|l| l.EnableDebugLayer());
            if card && !layered {
                eprintln!("no D3D12 debug layer (Windows optional feature \"Graphics Tools\"): not run on the card without it");
                return None;
            }
            let mut device: Option<ID3D12Device> = None;
            if card {
                D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device).ok()?;
            } else {
                let adapter = warp_adapter().ok()?;
                D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).ok()?;
            }
            let device = device?;
            let messages = device.cast::<ID3D12InfoQueue>().ok();
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
            device
                .CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS,
                    (&raw mut options).cast(),
                    size_of_val(&options) as u32,
                )
                .ok()?;
            eprintln!(
                "levels on demand, {}: tiled resources tier {}, debug layer {}",
                if card { "ON THE CARD" } else { "on the software adapter" },
                options.TiledResourcesTier.0,
                if messages.is_some() { "on" } else { "not installed" }
            );
            if options.TiledResourcesTier.0 < 2 {
                return None;
            }
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .ok()?;
            let allocator: ID3D12CommandAllocator =
                device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).ok()?;
            let list: ID3D12GraphicsCommandList = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                .ok()?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
            let event = CreateEventW(None, false, false, None).ok()?;
            Some(Rig {
                device,
                queue,
                allocator,
                list,
                fence,
                event,
                submitted: 0,
                messages,
                step: "making the device",
                card,
            })
        }
    }

    /// Prints what the debug layer said since the last call; the first
    /// error among it (as `host.rs` `log_messages` reads them).
    fn said(&self) -> Option<String> {
        let queue = self.messages.as_ref()?;
        let mut first_error = None;
        // SAFETY: each message is read into a buffer of the size the
        // queue reports, then the queue is emptied.
        unsafe {
            for i in 0..queue.GetNumStoredMessages() {
                let mut size = 0;
                if queue.GetMessage(i, None, &mut size).is_err() || size == 0 {
                    continue;
                }
                let mut buffer = vec![0u64; size.div_ceil(8)];
                let message = buffer.as_mut_ptr().cast::<D3D12_MESSAGE>();
                if queue.GetMessage(i, Some(message), &mut size).is_ok() {
                    let m = &*message;
                    let text = std::slice::from_raw_parts(m.pDescription, m.DescriptionByteLength);
                    let text = String::from_utf8_lossy(text);
                    let text = text.trim_end_matches('\0');
                    eprintln!("D3D12 says (severity {}, id {}): {text}", m.Severity.0, m.ID.0);
                    if m.Severity.0 <= D3D12_MESSAGE_SEVERITY_ERROR.0 && first_error.is_none() {
                        first_error = Some(text.to_owned());
                    }
                }
            }
            queue.ClearStoredMessages();
        }
        first_error
    }

    /// Stops the test, naming the step, if the device is lost or the
    /// debug layer reported an error: nothing more is sent after it.
    fn check(&self, what: &str) {
        let error = self.said();
        // SAFETY: a plain query.
        let removed = unsafe { self.device.GetDeviceRemovedReason() };
        assert!(removed.is_ok(), "{}, {what}: the device is lost: {removed:?}", self.step);
        assert!(error.is_none(), "{}, {what}: the debug layer reports an error: {}", self.step, error.unwrap_or_default());
    }

    /// Gives tiles as a submission would, and stops if the mapping
    /// call was refused.
    fn give(&self, tiled: &Tiled, texture: &ID3D12Resource, levels: u32) {
        tiled.give_on(&self.queue, &self.device, texture, levels, levels);
        self.check("tiles given");
    }

    /// Records with `record`, runs the list behind what is already on
    /// the queue (tile mappings among it), waits for the card and
    /// opens the list again.
    fn run(&mut self, record: impl FnOnce(&ID3D12GraphicsCommandList)) {
        record(&self.list);
        self.submitted += 1;
        // SAFETY: our list, queue and fence; the allocator is reset
        // only after the card finished everything recorded from it.
        unsafe {
            self.list.Close().unwrap();
            let run: ID3D12CommandList = self.list.cast().unwrap();
            self.queue.ExecuteCommandLists(&[Some(run)]);
            self.queue.Signal(&self.fence, self.submitted).unwrap();
            self.fence.SetEventOnCompletion(self.submitted, self.event).unwrap();
            // Never without end: a step is a few copies of a few
            // megabytes. On the card the limit stays under Windows' own
            // two seconds; the software adapter, which compiles its
            // shader on first use and resets nothing, gets longer.
            let limit = if self.card { 1500 } else { 20_000 };
            let waited = WaitForSingleObject(self.event, limit);
            self.check("a submission");
            assert!(
                waited == WAIT_OBJECT_0,
                "{}: a submission did not finish within {limit} ms; stopped before another is sent",
                self.step
            );
            self.allocator.Reset().unwrap();
            self.list.Reset(&self.allocator, None).unwrap();
        }
    }

    fn buffer(&self, kind: D3D12_HEAP_TYPE, flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES, bytes: u64) -> ID3D12Resource {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: kind,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: flags,
            ..Default::default()
        };
        let mut out: Option<ID3D12Resource> = None;
        // SAFETY: plain buffer creation.
        unsafe {
            self.device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut out)
                .unwrap();
        }
        out.unwrap()
    }

    /// A square texture description of `side` texels and `levels`
    /// levels; `reserved`: in the layout a texture without memory of
    /// its own must have.
    fn desc(format: DXGI_FORMAT, side: u32, levels: u16, reserved: bool) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(side),
            Height: side,
            DepthOrArraySize: 1,
            MipLevels: levels,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: if reserved { D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE } else { D3D12_TEXTURE_LAYOUT_UNKNOWN },
            ..Default::default()
        }
    }

    /// A texture without memory, in the state copies into it need, and
    /// how the card cuts it.
    fn reserved(&self, desc: &D3D12_RESOURCE_DESC) -> (ID3D12Resource, Tiled) {
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: plain creation; a texture that is no target has no clear value.
        let asked = unsafe {
            self.device
                .CreateReservedResource(desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut made)
        };
        // The layer's reason first, if it refused.
        self.check("a texture without memory made");
        asked.expect("a reserved texture");
        let texture = made.expect("a reserved texture");
        let tiled = Tiled::make(&self.device, &texture, u32::from(desc.MipLevels)).expect("the card says how it cuts the texture");
        (texture, tiled)
    }

    fn footprints(&self, desc: &D3D12_RESOURCE_DESC) -> Laid {
        let levels = usize::from(desc.MipLevels);
        let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); levels];
        let mut rows = vec![0u32; levels];
        let mut wide = vec![0u64; levels];
        let mut total = 0u64;
        // SAFETY: outputs for `levels` subresources.
        unsafe {
            self.device.GetCopyableFootprints(
                desc,
                0,
                levels as u32,
                0,
                Some(footprints.as_mut_ptr()),
                Some(rows.as_mut_ptr()),
                Some(wide.as_mut_ptr()),
                Some(&mut total),
            );
        }
        Laid {
            footprints,
            rows,
            wide,
            total,
        }
    }

    /// An upload buffer of `total` bytes in which the bytes of each
    /// level are `byte(level)`.
    fn filled(&self, layout: &Laid, byte: impl Fn(usize) -> u8) -> ID3D12Resource {
        let (footprints, rows) = (&layout.footprints, &layout.rows);
        let upload = self.buffer(D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ, layout.total);
        // SAFETY: the buffer is `total` bytes; each level's rows lie inside it.
        unsafe {
            let mut data = std::ptr::null_mut();
            upload.Map(0, None, Some(&mut data)).unwrap();
            for (level, f) in footprints.iter().enumerate() {
                let len = rows[level] as usize * f.Footprint.RowPitch as usize;
                std::slice::from_raw_parts_mut(data.cast::<u8>().add(f.Offset as usize), len).fill(byte(level));
            }
            upload.Unmap(0, None);
        }
        upload
    }

    /// Copies every level of `texture` from `upload`, then every level
    /// back, and gives for each level the first sixteen bytes read of
    /// its first row and of the row and column half way (another tile
    /// of a level of several).
    fn round_trip(
        &mut self,
        texture: &ID3D12Resource,
        layout: &Laid,
        upload: Option<&ID3D12Resource>,
    ) -> Vec<[Vec<u8>; 2]> {
        let (footprints, rows) = (&layout.footprints, &layout.rows);
        let back = self.buffer(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST, layout.total);
        self.run(|list| {
            // SAFETY: an open list; the texture and buffers outlive the run.
            unsafe {
                if let Some(upload) = upload {
                    for (level, f) in footprints.iter().enumerate() {
                        list.CopyTextureRegion(&sub(texture, level as u32), 0, 0, 0, &placed(upload, *f), None);
                    }
                }
                crate::barstat::rb(list, &[transition(texture, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                for (level, f) in footprints.iter().enumerate() {
                    list.CopyTextureRegion(&placed(&back, *f), 0, 0, 0, &sub(texture, level as u32), None);
                }
                crate::barstat::rb(list, &[transition(texture, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST)]);
            }
        });
        let mut read = Vec::new();
        // SAFETY: a read-back buffer of `total` bytes the finished list copied into.
        unsafe {
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data)).unwrap();
            for (level, f) in footprints.iter().enumerate() {
                let pitch = f.Footprint.RowPitch as usize;
                let len = rows[level] as usize * pitch;
                let bytes = std::slice::from_raw_parts(data.cast::<u8>().cast_const().add(f.Offset as usize), len);
                // The bytes of a row that are the level's own (its
                // blocks or texels; the rest of the pitch is padding).
                let own = layout.wide[level] as usize;
                let wide = own.min(len).min(16);
                let first = bytes[..wide].to_vec();
                let middle = (rows[level] as usize / 2) * pitch + ((own / 2) & !15);
                let far = if rows[level] >= 2 && own >= 32 && middle + wide <= len {
                    bytes[middle..middle + wide].to_vec()
                } else {
                    first.clone()
                };
                read.push([first, far]);
            }
            back.Unmap(0, None);
        }
        read
    }
}

fn sub(texture: &ID3D12Resource, index: u32) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: index },
    }
}

fn placed(buffer: &ID3D12Resource, footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(buffer) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
    }
}

fn all(bytes: &[Vec<u8>; 2], want: u8) -> bool {
    bytes.iter().all(|part| part.iter().all(|&b| b == want))
}

/// The levels from `first` on, a bit a level.
fn from_level(first: u32) -> u32 {
    (u32::MAX << first) & ((1 << u32::from(LEVELS)) - 1)
}

/// (i) Levels arrive one by one: after each step every level with
/// tiles reads back its own bytes and every level without reads zeros.
fn levels_arrive(rig: &mut Rig, format: DXGI_FORMAT) {
    rig.step = if format == DXGI_FORMAT_BC7_UNORM { "step 1, levels arrive (BC7)" } else { "step 1, levels arrive (BC3)" };
    let desc = Rig::desc(format, SIDE, LEVELS, true);
    let (texture, tiled) = rig.reserved(&desc);
    // (The card packs the levels smaller than a tile into shared
    // tiles; the software adapter may give each its own.)
    eprintln!(
        "format {}: {} levels with tiles of their own ({:?} tiles), {} tiles for the packed ones",
        format.0,
        tiled.standard.len(),
        tiled.standard,
        tiled.packed
    );
    assert!(!rig.card || tiled.packed > 0, "on the card a 1024 texture has levels smaller than a tile");
    let layout = rig.footprints(&desc);
    let upload = rig.filled(&layout, |level| level as u8 + 1);
    for first in [3u32, 1, 0] {
        // Ahead of the list on the queue, as at a submission.
        rig.give(&tiled, &texture, from_level(first));
        let read = rig.round_trip(&texture, &layout, Some(&upload));
        for (level, bytes) in read.iter().enumerate() {
            let want = if tiled.has_tiles(level as u32) { level as u8 + 1 } else { 0 };
            assert!(all(bytes, want), "format {} from level {first}: level {level} reads {bytes:?}, wanted {want}", format.0);
        }
    }
    assert!(tiled.whole());
    assert_eq!(tiled.first_shown(), Some(0));
}

/// (ii) A copy on the card into a level without tiles is dropped; the
/// same copy in a list that runs after the level was given lands.
fn a_card_copy_lands_after_the_give(rig: &mut Rig) {
    rig.step = "step 2, a copy on the card into a level without tiles";
    let format = DXGI_FORMAT_BC7_UNORM;
    let desc = Rig::desc(format, SIDE, LEVELS, true);
    let (texture, tiled) = rig.reserved(&desc);
    let layout = rig.footprints(&desc);
    // The last level with tiles of its own, and a texture of its size
    // with every byte 0x5a to copy from.
    let level = tiled.standard.len() as u32 - 1;
    let source_desc = Rig::desc(format, SIDE >> level, 1, false);
    let source_layout = rig.footprints(&source_desc);
    let source_bytes = rig.filled(&source_layout, |_| 0x5a);
    let mut made: Option<ID3D12Resource> = None;
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    // SAFETY: plain texture creation.
    unsafe {
        rig.device
            .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &source_desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut made)
            .unwrap();
    }
    let source = made.unwrap();
    rig.run(|list| {
        // SAFETY: an open list and live resources.
        unsafe {
            list.CopyTextureRegion(&sub(&source, 0), 0, 0, 0, &placed(&source_bytes, source_layout.footprints[0]), None);
            crate::barstat::rb(list, &[transition(&source, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            // No tiles yet: this copy goes nowhere.
            list.CopyTextureRegion(&sub(&texture, level), 0, 0, 0, &sub(&source, 0), None);
        }
    });
    let before = rig.round_trip(&texture, &layout, None);
    assert!(all(&before[level as usize], 0), "a copy into a level without tiles left {:?}", before[level as usize]);
    // As `texture.rs` `card_writes` has it: the give at the list's
    // submission, the copy in the list.
    assert_ne!(tiled.claim(tiled.with_level(level)), 0, "the level is new");
    rig.give(&tiled, &texture, tiled.with_level(level));
    rig.run(|list| {
        // SAFETY: as above.
        unsafe { list.CopyTextureRegion(&sub(&texture, level), 0, 0, 0, &sub(&source, 0), None) };
    });
    let after = rig.round_trip(&texture, &layout, None);
    assert!(all(&after[level as usize], 0x5a), "the copy after the give left {:?}", after[level as usize]);
    assert_eq!(tiled.claim(tiled.with_level(level)), 0, "claimed once");
}

/// (iii) Tiles a texture gave back go to the next one, which reads
/// what was written into it and zeros where it has no tiles; what a
/// level given and not written reads is printed (the reason no level
/// is given outside a list that writes it).
fn a_reused_tile_reads_as_written(rig: &mut Rig) {
    rig.step = "step 3, a reused tile";
    let desc = Rig::desc(DXGI_FORMAT_BC7_UNORM, SIDE, LEVELS, true);
    let layout = rig.footprints(&desc);
    let (first, first_tiles) = rig.reserved(&desc);
    let level = first_tiles.standard.len() as u32 - 1;
    rig.give(&first_tiles, &first, 1 << level);
    let upload = rig.filled(&layout, |_| 0xa5);
    let read = rig.round_trip(&first, &layout, Some(&upload));
    assert!(all(&read[level as usize], 0xa5));
    let runs = first_tiles.given.lock().unwrap().runs.clone();
    drop(first_tiles);
    drop(first);
    let (second, second_tiles) = rig.reserved(&desc);
    rig.give(&second_tiles, &second, 1 << level);
    let reused = second_tiles.given.lock().unwrap().runs == runs;
    let unwritten = rig.round_trip(&second, &layout, None);
    eprintln!(
        "a level given tiles and not written reads {:?} (its tiles are the first texture's: {reused})",
        &unwritten[level as usize][0][..4]
    );
    let upload = rig.filled(&layout, |_| 0x3c);
    let read = rig.round_trip(&second, &layout, Some(&upload));
    assert!(all(&read[level as usize], 0x3c), "the reused level reads {:?}", read[level as usize]);
    assert!(all(&read[0], 0), "level 0 has no tiles and reads {:?}", read[0]);
}

/// (iv) A level whose tiles come from several runs of the heap (single
/// free tiles between taken ones) reads as written in every tile.
fn a_level_on_several_ranges(rig: &mut Rig) {
    rig.step = "step 4, a level on several ranges of the heap";
    // Three single tiles; the first and the last go back, the middle
    // one stays taken.
    let singles: Vec<_> = (0..3).map(|_| take(&rig.device, 1).expect("a tile")).collect();
    give_back(singles[0].1, &singles[0].2);
    give_back(singles[2].1, &singles[2].2);
    let desc = Rig::desc(DXGI_FORMAT_BC7_UNORM, SIDE, LEVELS, true);
    let layout = rig.footprints(&desc);
    let (texture, tiled) = rig.reserved(&desc);
    // Level 1 of a 1024 texture: four tiles.
    assert!(tiled.standard.len() > 1 && tiled.standard[1] >= 2);
    rig.give(&tiled, &texture, 1 << 1);
    let runs = tiled.given.lock().unwrap().runs.len();
    eprintln!("level 1 ({} tiles) was mapped on {runs} ranges", tiled.standard[1]);
    assert!(runs >= 2, "the single free tiles were not used first");
    let upload = rig.filled(&layout, |_| 0x77);
    let read = rig.round_trip(&texture, &layout, Some(&upload));
    assert!(all(&read[1], 0x77), "level 1 reads {:?}", read[1]);
    give_back(singles[1].1, &singles[1].2);
}

/// (v) Sample LOD 0 through the adjusted and original views. Level 0
/// has no tiles. A minimum LOD inside the resident range should select
/// the same resource level through either view.
fn sample_resident_views(rig: &mut Rig, min_lod: f32) -> Option<[u32; 2]> {
    rig.step = "step 5, the view from the first level with tiles";
    let cs = compile(LOOK, s!("look"), s!("cs_5_1")).ok()?;
    let format = DXGI_FORMAT_R8G8B8A8_UNORM;
    let desc = Rig::desc(format, SIDE, LEVELS, true);
    let layout = rig.footprints(&desc);
    let (texture, tiled) = rig.reserved(&desc);
    // Every level but the largest; each level's bytes are sixteen
    // times its number plus one.
    rig.give(&tiled, &texture, from_level(1));
    assert_eq!(tiled.first_shown(), Some(1));
    let upload = rig.filled(&layout, |level| (level as u8 + 1) * 16);
    rig.round_trip(&texture, &layout, Some(&upload));
    // SAFETY: plain object creation; the views are made in a heap
    // that lives to the end of the function, of a live texture.
    let (root, pipeline, views, words, back) = unsafe {
        let root: ID3D12RootSignature = rig.device.CreateRootSignature(0, &cs[..]).ok()?;
        let pipeline: ID3D12PipelineState = rig
            .device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: cs.as_ptr().cast(),
                    BytecodeLength: cs.len(),
                },
                ..Default::default()
            })
            .ok()?;
        let views: ID3D12DescriptorHeap = rig
            .device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 2,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .ok()?;
        let as_asked = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: 5768,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: u32::MAX,
                    PlaneSlice: 0,
                    ResourceMinLODClamp: min_lod,
                },
            },
        };
        let mut shown = as_asked;
        show_from(&mut shown, tiled.first_shown()?, u32::from(LEVELS));
        assert_eq!(shown.Anonymous.Texture2D.MostDetailedMip, 1);
        let step = rig.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let mut at = views.GetCPUDescriptorHandleForHeapStart();
        rig.device.CreateShaderResourceView(&texture, Some(&raw const shown), at);
        at.ptr += step;
        rig.device.CreateShaderResourceView(&texture, Some(&raw const as_asked), at);
        let words = rig.buffer(
            D3D12_HEAP_TYPE_DEFAULT,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            256,
        );
        let back = rig.buffer(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST, 256);
        (root, pipeline, views, words, back)
    };
    // Before the one dispatch: the pipeline and both views are sound.
    rig.check("the pipeline and the views made");
    rig.run(|list| {
        // SAFETY: an open list and live objects.
        unsafe {
            crate::barstat::rb(list, &[transition(&texture, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);
            list.SetDescriptorHeaps(&[Some(views.clone())]);
            list.SetComputeRootSignature(&root);
            list.SetPipelineState(&pipeline);
            list.SetComputeRootDescriptorTable(0, views.GetGPUDescriptorHandleForHeapStart());
            list.SetComputeRootUnorderedAccessView(1, words.GetGPUVirtualAddress());
            list.Dispatch(1, 1, 1);
            crate::barstat::rb(list, &[transition(&words, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            list.CopyBufferRegion(&back, 0, &words, 0, 16);
        }
    });
    // SAFETY: a read-back buffer the finished list copied sixteen bytes into.
    let read = unsafe {
        let mut data = std::ptr::null_mut();
        let range = D3D12_RANGE { Begin: 0, End: 16 };
        back.Map(0, Some(&range), Some(&mut data)).unwrap();
        let read = data.cast::<[u32; 2]>().read();
        back.Unmap(0, None);
        read
    };
    eprintln!("sample at LOD 0, minimum {min_lod}: adjusted and original {read:?}");
    Some(read)
}

fn a_full_card_keeps_new_levels_waiting(rig: &mut Rig) {
    rig.step = "step 6, no room on the card: held levels wait, and get their tiles when asked again";
    let desc = Rig::desc(DXGI_FORMAT_BC7_UNORM, SIDE, LEVELS, true);
    let (texture, tiled) = rig.reserved(&desc);
    let layout = rig.footprints(&desc);
    let upload = rig.filled(&layout, |level| level as u8 + 1);
    let read_as_given = |rig: &mut Rig, what: &str| {
        let read = rig.round_trip(&texture, &layout, Some(&upload));
        for (level, bytes) in read.iter().enumerate() {
            let want = if tiled.has_tiles(level as u32) { level as u8 + 1 } else { 0 };
            assert!(all(bytes, want), "{what}: level {level} reads {bytes:?}, wanted {want}");
        }
    };
    // No room: nothing is given, the held levels are said to wait,
    // nothing is shown, every level reads zeros.
    let (changed, waiting) = tiled.uploaded_on(&rig.queue, &rig.device, &texture, from_level(3), false);
    rig.check("an upload without room");
    assert!(!changed && waiting, "without room: changed {changed}, waiting {waiting}");
    assert_eq!(tiled.given_bytes(), 0, "without room no tile is given");
    assert_eq!(tiled.first_shown(), None);
    read_as_given(rig, "without room");
    // Asked again with room: the same levels get theirs.
    let (changed, waiting) = tiled.uploaded_on(&rig.queue, &rig.device, &texture, from_level(3), true);
    rig.check("the upload again, with room");
    assert!(changed && !waiting, "with room: changed {changed}, waiting {waiting}");
    assert!(tiled.has_tiles(3) && !tiled.has_tiles(2));
    assert_eq!(tiled.first_shown(), Some(3));
    read_as_given(rig, "with room");
    // More levels held and no room again: the ones that have tiles
    // are brought up to date, the new ones wait, the view stays.
    let before = tiled.given_bytes();
    let (changed, waiting) = tiled.uploaded_on(&rig.queue, &rig.device, &texture, from_level(1), false);
    rig.check("more levels held, without room");
    assert!(!changed && waiting, "more levels without room: changed {changed}, waiting {waiting}");
    assert_eq!(tiled.given_bytes(), before);
    assert_eq!(tiled.first_shown(), Some(3));
    read_as_given(rig, "more levels without room");
    // The card's own write is not kept waiting, and brings only its
    // own level: level 1 still waits although it is held.
    assert_eq!(tiled.claim(1 << 0), 1 << 0);
    let changed = tiled.card_wrote_on(&rig.queue, &rig.device, &texture, 1 << 0);
    rig.check("the card's own write, without room");
    assert!(changed && tiled.has_tiles(0) && !tiled.has_tiles(1) && !tiled.has_tiles(2));
    assert_eq!(tiled.first_shown(), Some(0));
    assert_eq!(tiled.claim(1 << 0), 0, "a level with tiles is not claimed again");
    // With room everything held gets its tiles.
    let (_, waiting) = tiled.uploaded_on(&rig.queue, &rig.device, &texture, from_level(1), true);
    rig.check("the last upload, with room");
    assert!(!waiting && tiled.whole());
    read_as_given(rig, "everything given");
}

fn a_claim_given_up_is_made_again(rig: &mut Rig) {
    rig.step = "step 7, a claim whose zeros never landed is given up";
    let desc = Rig::desc(DXGI_FORMAT_BC7_UNORM, SIDE, LEVELS, true);
    let (_texture, tiled) = rig.reserved(&desc);
    let level = tiled.with_level(2);
    assert_eq!(tiled.claim(level), level, "the level is new");
    assert_eq!(tiled.claim(level), 0, "claimed once");
    // The list that claimed it was reset without being submitted.
    tiled.unclaim(level);
    assert_eq!(tiled.claim(level), level, "claimed again after it was given up");
    // The small levels the card packs together are claimed together.
    let small = tiled.with_level(u32::from(LEVELS) - 1);
    assert!(!rig.card || small.count_ones() > 1, "on the card a 1024 texture has several levels in one tile");
    assert_eq!(tiled.claim(1 << (u32::from(LEVELS) - 1)), 1 << (u32::from(LEVELS) - 1));
    tiled.unclaim(small);
    assert_eq!(tiled.claim(small), small);
}

/// On the software adapter unless `VICTORY_TILES_TEST_CARD=1`.
#[test]
#[ignore = "on the card: run it by name with --ignored --nocapture"]
fn levels_on_demand_on_the_card() {
    let Some(mut rig) = Rig::new() else {
        eprintln!("no adapter with tiled resources of tier 2, or no debug layer for a run on the card; skipped");
        return;
    };
    rig.check("the device made");
    levels_arrive(&mut rig, DXGI_FORMAT_BC7_UNORM);
    levels_arrive(&mut rig, DXGI_FORMAT_BC3_UNORM);
    a_card_copy_lands_after_the_give(&mut rig);
    a_reused_tile_reads_as_written(&mut rig);
    a_level_on_several_ranges(&mut rig);
    a_full_card_keeps_new_levels_waiting(&mut rig);
    a_claim_given_up_is_made_again(&mut rig);
    for (min_lod, expected) in [(0.0, [32, 0]), (3.0, [64, 64])] {
        let Some(read) = sample_resident_views(&mut rig, min_lod) else {
            eprintln!("the view test's shader or objects could not be made; that part was skipped");
            break;
        };
        assert_eq!(read, expected, "resource minimum LOD {min_lod}");
    }
    rig.step = "the end";
    rig.check("every step done");
    eprintln!(
        "all steps passed {}",
        if rig.card { "ON THE CARD" } else { "on the software adapter; VICTORY_TILES_TEST_CARD=1 is the run on the card" }
    );
    let s: Vec<u64> = STATS.iter().map(|s| s.load(Ordering::Relaxed)).collect();
    eprintln!(
        "{} calls of UpdateTileMappings took {} microseconds in all ({} a call); the pool's heaps {} MB, {} given back",
        s[6],
        s[7],
        s[7] / s[6].max(1),
        s[3] >> 20,
        s[8]
    );
}

#[test]
fn floor_saturates_instead_of_wrapping() {
    assert_eq!(parse_floor(None), 1 << 20);
    assert_eq!(parse_floor(Some("0")), 64 << 10);
    assert_eq!(parse_floor(Some("2048")), 2048 << 10);
    assert_eq!(parse_floor(Some(&(1u64 << 54).to_string())), u64::MAX);
    assert_eq!(parse_floor(Some(&u64::MAX.to_string())), u64::MAX);
}

#[test]
fn show_from_preserves_resource_min_lod_for_2d_and_2d_array() {
    let mut srv2d = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: 5768,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 12,
                PlaneSlice: 0,
                ResourceMinLODClamp: 3.5,
            },
        },
    };
    show_from(&mut srv2d, 3, 11);
    // SAFETY: `ViewDimension` is `TEXTURE2D`.
    let v2d = unsafe { srv2d.Anonymous.Texture2D };
    assert_eq!(v2d.MostDetailedMip, 3);
    // Clamped to remaining levels (11 - 3 = 8), not 12 - 3 = 9.
    assert_eq!(v2d.MipLevels, 8);
    assert_eq!(v2d.ResourceMinLODClamp, 3.5);

    let mut srv_arr = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
        Shader4ComponentMapping: 5768,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2DArray: D3D12_TEX2D_ARRAY_SRV {
                MostDetailedMip: 0,
                MipLevels: 6,
                FirstArraySlice: 0,
                ArraySize: 1,
                PlaneSlice: 0,
                ResourceMinLODClamp: 1.5,
            },
        },
    };
    show_from(&mut srv_arr, 2, 11);
    // SAFETY: `ViewDimension` is `TEXTURE2DARRAY`.
    let varr = unsafe { srv_arr.Anonymous.Texture2DArray };
    assert_eq!(varr.MostDetailedMip, 2);
    assert_eq!(varr.MipLevels, 4);
    assert_eq!(varr.ResourceMinLODClamp, 1.5);
}

#[test]
fn card_wrote_failure_does_not_poison_card_mask() {
    let Some(host) = host() else {
        return;
    };
    // A dummy live resource (never mapped because `take()` rejects `HEAP_TILES + 1`).
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let desc = Rig::desc(DXGI_FORMAT_R8G8B8A8_UNORM, 64, 2, false);
    let mut tex: Option<ID3D12Resource> = None;
    // SAFETY: plain texture creation on the host device.
    unsafe {
        host.device
            .CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut tex,
            )
            .unwrap();
    }
    let tex = tex.unwrap();
    STATS[0].fetch_add(1, Ordering::Relaxed);
    STATS[1].fetch_add(TILE, Ordering::Relaxed);
    let mut tiled = Tiled {
        // Level 0 demands > HEAP_TILES so `take()` fails deterministically.
        standard: vec![HEAP_TILES + 1, 1],
        packed: 0,
        levels: 2,
        full: TILE,
        given: Mutex::new(Given {
            levels: vec![false, false],
            packed: false,
            runs: Vec::new(),
        }),
        shown: AtomicU32::new(u32::MAX),
        held: AtomicU32::new(0),
        card: AtomicU32::new(0),
        claimed: AtomicU32::new(0),
    };
    assert_eq!(tiled.claim(1 << 0), 1 << 0);
    let changed = tiled.card_wrote_on(host.queue(), &host.device, &tex, 1 << 0);
    assert!(!changed);
    assert_eq!(tiled.card.load(Ordering::Relaxed), 0, "failed tile allocation must not poison `card`");
    assert_eq!(tiled.first_shown(), None);
    assert_eq!(tiled.claim(1 << 0), 1 << 0, "failed level must be unclaimed");
    // Even if level 0 later becomes allocatable, an upload with `room == false`
    // that does not hold level 0 must not treat level 0 as card-owned.
    tiled.standard[0] = 1;
    let (changed, waiting) = tiled.uploaded_on(host.queue(), &host.device, &tex, 1 << 1, false);
    assert!(!changed && waiting);
    assert!(!tiled.has_tiles(0));
    assert_eq!(tiled.given_bytes(), 0);
}
