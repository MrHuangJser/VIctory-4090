//! Console-to-host D3D12 descriptor view translation (`srv_desc`, `uav_desc`,
//! `buffer_srv*`, `buffer_uav*`, `make_twinned*`, `SharedSrvCache`, `null_for`,
//! and `Copied` batch mirror helpers).
//!
//! Extracted cleanly from `descriptor/host.rs` (Phase 2 of
//! `docs/module-decomposition-plan.md`) with zero behaviour change.

use super::*;

/// Slots of this thread's own in heaps the card does not see, two of views
/// and two of samplers (`which` 0 or 1): descriptors are made there and
/// copied whole into the heaps it does see. Made in place they are seen half
/// written: an RX 7900 XTX saw a texture of no size in 4 % of its reads of
/// slots whose views a thread made over and over (the driver clears the
/// descriptor and fills it step by step), and none in 8,500 million with the
/// same descriptors copied, three times as fast
/// (`indirect::tests::descriptors_written_under_readers`). Title threads and
/// our passes rewrite slots while submissions run whose shaders pick them;
/// three device losses of 2026-11-25 (play-1125-0203, n02, n03) were reads of
/// memory no view names. `VICTORY_VIEW_COPY=0`: made in place, as before.
pub(super) fn staged(sampler: bool, which: u32) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
    /// Threads at a time that have slots; more make views in place.
    const THREADS: u32 = 4096;
    struct Stage {
        starts: [usize; 2],
        steps: [usize; 2],
        _heaps: [ID3D12DescriptorHeap; 2],
    }
    // SAFETY: descriptor heaps are free-threaded; each thread has slots of
    // its own.
    unsafe impl Send for Stage {}
    // SAFETY: as above.
    unsafe impl Sync for Stage {}
    static STAGE: std::sync::OnceLock<Option<Stage>> = std::sync::OnceLock::new();
    /// Places given back, and how many were ever given out.
    static PLACES: Mutex<(Vec<u32>, u32)> = Mutex::new((Vec::new(), 0));
    struct Place(Option<u32>);
    impl Drop for Place {
        fn drop(&mut self) {
            if let Some(place) = self.0 {
                PLACES.lock().unwrap_or_else(|e| e.into_inner()).0.push(place);
            }
        }
    }
    thread_local! {
        static PLACE: Place = {
            let mut places = PLACES.lock().unwrap_or_else(|e| e.into_inner());
            Place(places.0.pop().or_else(|| {
                (places.1 < THREADS).then(|| {
                    places.1 += 1;
                    places.1 - 1
                })
            }))
        };
    }
    let stage = STAGE
        .get_or_init(|| {
            if std::env::var_os("VICTORY_VIEW_COPY").is_some_and(|v| v == "0") {
                return None;
            }
            let host = host()?;
            let make = |kind: D3D12_DESCRIPTOR_HEAP_TYPE| -> Option<ID3D12DescriptorHeap> {
                // SAFETY: plain heap creation.
                unsafe {
                    host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: kind,
                        NumDescriptors: 2 * THREADS,
                        ..Default::default()
                    })
                }
                .inspect_err(|e| tracing::warn!(error = %e, "no heap to make views in: they are made in place"))
                .ok()
            };
            let kinds = [D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER];
            let heaps = [make(kinds[0])?, make(kinds[1])?];
            // SAFETY: live heaps, plain queries.
            let (starts, steps) = unsafe {
                (
                    [0, 1].map(|i: usize| heaps[i].GetCPUDescriptorHandleForHeapStart().ptr),
                    kinds.map(|kind| host.device.GetDescriptorHandleIncrementSize(kind) as usize),
                )
            };
            Some(Stage { starts, steps, _heaps: heaps })
        })
        .as_ref()?;
    // (A thread that is ending has none any more.)
    let place = PLACE.try_with(|p| p.0).ok().flatten()?;
    let kind = usize::from(sampler);
    Some(D3D12_CPU_DESCRIPTOR_HANDLE {
        ptr: stage.starts[kind] + (2 * place + which) as usize * stage.steps[kind],
    })
}

/// Thread-local 128-slot CPU-only CBV/SRV/UAV staging heap (64 main + 64 twin)
/// for [`HostHeap::constant_slots_batch`], allowing up to 64 contiguous slots to
/// coalesce into one `CopyDescriptorsSimple` call.
pub(super) fn staged_batch(sampler: bool) -> Option<(usize, usize)> {
    if sampler || std::env::var_os("VICTORY_VIEW_COPY").is_some_and(|v| v == "0") {
        return None;
    }
    struct LocalBatch {
        start: usize,
        step: usize,
        _heap: ID3D12DescriptorHeap,
    }
    thread_local! {
        static BATCH: std::cell::OnceCell<Option<LocalBatch>> = const { std::cell::OnceCell::new() };
    }
    BATCH
        .try_with(|cell| {
            cell.get_or_init(|| {
                let host = host()?;
                // SAFETY: plain CPU-only descriptor heap owned by this thread.
                let heap: ID3D12DescriptorHeap = unsafe {
                    host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: PendingTableCopies::CHUNK,
                        ..Default::default()
                    })
                }
                .ok()?;
                // SAFETY: live heap, plain queries.
                let (start, step) = unsafe {
                    (
                        heap.GetCPUDescriptorHandleForHeapStart().ptr,
                        host.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize,
                    )
                };
                Some(LocalBatch { start, step, _heap: heap })
            })
            .as_ref()
            .map(|b| (b.start, b.step))
        })
        .ok()
        .flatten()
}

/// Logs `what` the first time it happens.
macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

/// A view description from its words, with the format as the host has it.
pub(super) fn srv_desc(words: &[u32; 10]) -> D3D12_SHADER_RESOURCE_VIEW_DESC {
    let mut words = *words;
    words[0] = crate::resource::pc_format(words[0]);
    // SAFETY: 40 bytes in the host's layout.
    unsafe {
        std::ptr::from_ref(&words)
            .cast::<D3D12_SHADER_RESOURCE_VIEW_DESC>()
            .read_unaligned()
    }
}

pub(crate) fn uav_desc(words: &[u32; 10]) -> D3D12_UNORDERED_ACCESS_VIEW_DESC {
    let mut words = *words;
    words[0] = crate::resource::pc_format(words[0]);
    // SAFETY: 40 bytes in the host's layout.
    unsafe {
        std::ptr::from_ref(&words)
            .cast::<D3D12_UNORDERED_ACCESS_VIEW_DESC>()
            .read_unaligned()
    }
}

/// A buffer view of title memory at `address` on its host copy: the first
/// element moves by the copy's offset.
/// Bytes per element of a buffer view.
pub(super) fn element_size(desc: &D3D12_SHADER_RESOURCE_VIEW_DESC) -> u64 {
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { desc.Anonymous.Buffer };
    if buffer.StructureByteStride > 0 {
        u64::from(buffer.StructureByteStride)
    } else if buffer.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0 {
        4
    } else {
        crate::resource::element(desc.Format.0 as u32).map_or(0, |(bytes, _)| bytes)
    }
}

/// The title memory a buffer shader or unordered access view reads: its
/// address and length.
pub(crate) fn buffer_range(view: &View) -> Option<(u64, u64)> {
    let (base, words): (u64, &[u32; 10]) = match view {
        View::Shader(r, Some(desc)) => (
            crate::resource::buffer_bytes(*r as crate::object::This)?.0 as u64,
            desc,
        ),
        View::Placed(false, resource, desc) if resource[0] == 1 => (
            u64::from(desc[10]) | u64::from(desc[11]) << 32,
            desc[..10].try_into().ok()?,
        ),
        View::Unordered(r, _, Some(desc)) => {
            let base = crate::resource::buffer_bytes(*r as crate::object::This)?.0 as u64;
            return unordered_range(base, desc);
        }
        View::Placed(true, resource, desc) if resource[0] == 1 => {
            let base = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            return unordered_range(base, desc[..10].try_into().ok()?);
        }
        _ => return None,
    };
    let desc = srv_desc(words);
    let element = element_size(&desc);
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { desc.Anonymous.Buffer };
    let address = base.checked_add(buffer.FirstElement.checked_mul(element)?)?;
    Some((address, u64::from(buffer.NumElements) * element))
}

/// Console TLAS GPU VA for an RTAS SRV view, or `None` for any other view
/// and whenever hardware RT (`VICTORY_HW_RT=1`) is off: the slots and list
/// views that follow a TLAS are kept only for it.
pub(super) fn tlas_view_va(view: &View) -> Option<u64> {
    const STRUCTURE: u32 = D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE.0 as u32;
    if !crate::hwrt::requested() {
        return None;
    }
    match view {
        View::Shader(_, Some(desc)) if desc[1] == STRUCTURE => {
            Some(u64::from(desc[4]) | u64::from(desc[5]) << 32)
        }
        _ => None,
    }
}

/// The guest address where a constant buffer or buffer view starts,
/// or the location stored in a ray-tracing acceleration-structure SRV.
pub(crate) fn view_address(view: &View) -> Option<u64> {
    const STRUCTURE: u32 = D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE.0 as u32;
    let words = match view {
        View::Constant(address, _) => return Some(*address),
        View::Shader(_, Some(desc)) if desc[1] == STRUCTURE => &desc[..],
        View::Placed(false, _, desc) if desc[1] == STRUCTURE => &desc[..10],
        View::Shader(_, Some(desc)) | View::Unordered(_, _, Some(desc)) if desc[1] != 1 => return None,
        _ => return buffer_range(view).map(|range| range.0),
    };
    let address = u64::from(words[4]) | u64::from(words[5]) << 32;
    (address != 0).then_some(address)
}

/// Zero-copy [`view_address`] for inline `PLACED` records decoded directly from
/// `SHAPE_PAGES`, avoiding 128-byte `View::Placed` stack copies on `SLOT_TLAS`
/// and `memory_ready` lookups.
#[inline]
pub(crate) fn placed_view_address(
    unordered: bool,
    is_buffer: bool,
    address: u64,
    desc10: &[u32; 10],
) -> Option<u64> {
    const STRUCTURE: u32 = D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE.0 as u32;
    if !unordered && desc10[1] == STRUCTURE {
        let va = u64::from(desc10[4]) | u64::from(desc10[5]) << 32;
        return (va != 0).then_some(va);
    }
    if !is_buffer {
        return None;
    }
    if unordered {
        return unordered_range(address, desc10).map(|range| range.0);
    }
    let desc = srv_desc(desc10);
    let element = element_size(&desc);
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { desc.Anonymous.Buffer };
    address.checked_add(buffer.FirstElement.checked_mul(element)?)
}

/// The title memory the host slot of buffer view `view` is made on
/// (address, bytes): the whole buffer the view is of, which is what
/// [`make`] finds the host copy by. [`buffer_range`] is the part of it the
/// view reads.
pub(crate) fn buffer_extent(view: &View) -> Option<(u64, u64)> {
    match view {
        View::Shader(r, Some(_)) | View::Unordered(r, _, Some(_)) => {
            let (data, len) = crate::resource::buffer_bytes(*r as crate::object::This)?;
            Some((data as u64, len))
        }
        View::Placed(_, resource, desc) if resource[0] == 1 => Some((
            u64::from(desc[10]) | u64::from(desc[11]) << 32,
            u64::from(resource[4]) | u64::from(resource[5]) << 32,
        )),
        _ => None,
    }
}

/// The host copy buffer view `view` reads, and the title range (address,
/// bytes) it reads there; `None` for other views and empty ranges.
///
/// The copy is the one the view's slot shows: [`make`] finds it by the
/// whole buffer the view is of ([`buffer_extent`]). Looked up by the range
/// the view reads, as it was, the copy is another one wherever the two
/// lookups differ: for memory outside buffer objects, a view of a part of a
/// buffer that crosses a window line (the buffer's window is two cells, the
/// part's one), and for buffer objects, a part that also lies in a smaller
/// buffer object. The slot then showed a copy nothing brought up to date,
/// and what shaders wrote through it was looked for in the other copy.
/// The host copy backing `View::Constant(address, size)`: the window holding
/// `address`, or a 256-byte-aligned [`crate::shadow::exact`] copy on hosts
/// without raw CBV twins (`!twin_raw`) whenever `address` is not 256-byte
/// aligned or `constant_bytes(size)` extends past the window's 256-byte tail.
pub(super) fn constant_home(address: u64, size: u32, twin_raw: bool) -> Option<std::sync::Arc<crate::shadow::Shadow>> {
    if address == 0 || size == 0 {
        return None;
    }
    let shadow = crate::shadow::find(address, u64::from(size))?;
    if twin_raw {
        return Some(shadow);
    }
    let want = u64::from(constant_bytes(size));
    let offset = shadow.offset(address);
    let room = shadow.width().saturating_sub(offset);
    if (shadow.gpu(address) % 256 != 0 || (room & !255) < want)
        && let Some(exact) = crate::shadow::exact_suballoc(address, want)
    {
        return Some(exact);
    }
    Some(shadow)
}

pub(crate) fn buffer_copy(view: &View) -> Option<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)> {
    if let &View::Constant(address, size) = view {
        let twin_raw = victory_shader::emit::raw_views() != 0 && crate::port_cbv::on();
        let shadow = constant_home(address, size, twin_raw)?;
        return Some((shadow, address, u64::from(size).min(64 << 10)));
    }
    let (address, len) = buffer_range(view)?;
    if len == 0 {
        return None;
    }
    let is_uav = view_is_uav(view);
    if let Some((base, width)) = buffer_extent(view)
        // (The console is lax: a view may begin past its buffer's end.)
        && address >= base
        && address - base < width.max(1)
        && let Some(shadow) = crate::shadow::find(base, width)
    {
        return Some((view_home(shadow, address, len, view_elements(view)?, is_uav), address, len));
    }
    let shadow = crate::shadow::find(address, len)?;
    Some((view_home(shadow, address, len, view_elements(view)?, is_uav), address, len))
}

/// [`buffer_range`] of an unordered access view of memory at `base`.
pub(super) fn unordered_range(base: u64, words: &[u32; 10]) -> Option<(u64, u64)> {
    let desc = uav_desc(words);
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { desc.Anonymous.Buffer };
    let element = if buffer.StructureByteStride > 0 {
        u64::from(buffer.StructureByteStride)
    } else if buffer.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0 {
        4
    } else {
        crate::resource::element(desc.Format.0 as u32)?.0
    };
    let address = base.checked_add(buffer.FirstElement.checked_mul(element)?)?;
    Some((address, u64::from(buffer.NumElements) * element))
}

/// The host resource a slot made by [`make`] views, if any.
pub(super) type Kept = Option<ID3D12Resource>;

/// A structured buffer view (`first`, `count` elements of `stride` bytes,
/// `offset` bytes into its host copy) as a raw view of the same bytes:
/// its first dword and its dwords. Translated shaders read untyped buffers
/// as raw bytes at `element * stride + offset` (the stride from the
/// used-resource entry, or from the table by heap slot for a buffer picked
/// by index), and a raw read through a structured view gives zeros on
/// NVIDIA (reported upstream with PR #193; structured reads through raw
/// views were right there). So the host's view is raw whenever it can be:
/// the bytes must start on 16 (the host's raw view alignment) and be whole
/// dwords. A view that cannot stays structured.
pub(super) fn raw_window(offset: u64, first: u64, count: u32, stride: u32) -> Option<(u64, u32)> {
    if stride == 0 {
        return None;
    }
    let start = first.checked_mul(u64::from(stride))?.checked_add(offset)?;
    let bytes = u64::from(count) * u64::from(stride);
    (start % 16 == 0 && bytes % 4 == 0)
        .then(|| u32::try_from(bytes / 4).ok().map(|dwords| (start / 4, dwords)))
        .flatten()
}

/// Whether the host accepts a buffer view with these fields of a buffer of
/// `width` bytes. It removes the device for one it does not (view creation
/// returns nothing), and the console is laxer: the title's heap holds
/// views past their memory's end, of no elements, of typeless formats
/// without the raw flag, with strides the host has no structured buffers
/// for. Since every buffer view of the heap is made for shaders that pick
/// them by index, one such view ended the run (2026-11-24, run 10).
pub(super) fn buffer_view_ok(format: DXGI_FORMAT, first: u64, count: u32, stride: u32, raw: bool, width: u64, uav: bool) -> bool {
    use crate::resource::family;
    let f = format.0 as u32;
    let element = if raw {
        // raw: R32 typeless, counted in dwords, starting on 16 bytes
        if format != DXGI_FORMAT_R32_TYPELESS || stride != 0 || !first.is_multiple_of(4) {
            return false;
        }
        4
    } else if stride > 0 {
        // structured: no format, a stride the host takes
        if format != DXGI_FORMAT_UNKNOWN || stride > 2048 || !stride.is_multiple_of(4) {
            return false;
        }
        u64::from(stride)
    } else {
        // typed: a format with a size that is not typeless
        let typeless = family(f) == f && family(f + 1) == f;
        match crate::resource::element(f) {
            Some((bytes, 1)) if f != 0 && !typeless && bytes > 0 => bytes,
            _ => return false,
        }
    };
    count > 0
        && first
            .checked_add(u64::from(count))
            .and_then(|end| end.checked_mul(element))
            .is_some_and(|end| end <= width)
        && (raw || stride > 0 || {
            let required = if uav {
                D3D12_FORMAT_SUPPORT1_BUFFER | D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW
            } else {
                D3D12_FORMAT_SUPPORT1_BUFFER
            };
            buffer_format_support(format).0 & required.0 == required.0
        })
}

/// Typed buffer views need the device's format support as well as a legal
/// byte range. In particular, sRGB and depth formats have an element size
/// but no buffer support; some buffer formats support SRVs but not UAVs.
pub(super) fn buffer_format_support(format: DXGI_FORMAT) -> D3D12_FORMAT_SUPPORT1 {
    // All formats whose size `resource::element` knows fit here. Each is
    // queried once for the process's host device, with no lock afterwards.
    static FORMATS: [std::sync::OnceLock<D3D12_FORMAT_SUPPORT1>; 256] =
        [const { std::sync::OnceLock::new() }; 256];
    let Some(slot) = FORMATS.get(format.0 as usize) else {
        return D3D12_FORMAT_SUPPORT1_NONE;
    };
    *slot.get_or_init(|| {
        let Some(host) = host() else {
            return D3D12_FORMAT_SUPPORT1_NONE;
        };
        let mut support = D3D12_FEATURE_DATA_FORMAT_SUPPORT {
            Format: format,
            ..Default::default()
        };
        // SAFETY: a plain query into our own structure.
        let asked = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_FORMAT_SUPPORT,
                (&raw mut support).cast(),
                size_of_val(&support) as u32,
            )
        };
        if asked.is_ok() {
            support.Support1
        } else {
            D3D12_FORMAT_SUPPORT1_NONE
        }
    })
}

/// Raw twins ([`raw_twins`]) made since the last frame line, and those of them that
/// do not begin on 16 bytes, as a raw view must ([`move_raw`]), and those of
/// these that could not be moved there (null).
pub(crate) static TWINS: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Moves the raw view at `at`, a slot of our heaps the card does not see,
/// which shows `bytes` from `start` on (GPU address), `by` bytes on: for a
/// twin whose view begins between two multiples of 16, where the host makes
/// no raw view. An AMD descriptor of a raw buffer is its address (48 bits),
/// its bytes and flags; only one that says just that is changed, and only
/// where what the handle points at is the descriptor. False: not moved.
pub(crate) fn move_raw(at: D3D12_CPU_DESCRIPTOR_HANDLE, start: u64, bytes: u32, by: u32) -> bool {
    // (Off dwords too, as the typed view it stands for begins there: a view
    // of 16 bit values at an odd one.)
    if by >= bytes {
        return false;
    }
    let mut words = [0u8; 16];
    if !crate::host::read_into(at.ptr as *const u8, &mut words) {
        return false;
    }
    let word = |i: usize| u32::from_le_bytes([words[4 * i], words[4 * i + 1], words[4 * i + 2], words[4 * i + 3]]);
    let address = u64::from(word(0)) | u64::from(word(1)) << 32;
    if address != start || word(2) != bytes || start >> 48 != 0 {
        return false;
    }
    let moved = start + u64::from(by);
    // SAFETY: this thread's own slot (it has slots of its own: the caller
    // asks only for those), read just now.
    unsafe {
        let words = at.ptr as *mut u32;
        words.write(moved as u32);
        words.add(1).write((moved >> 32) as u32);
        words.add(2).write(bytes - by);
    }
    true
}

/// The bytes a buffer view the host takes ([`buffer_view_ok`]) shows as a raw
/// view (first dword, dwords, and the bytes past that dword it begins: a raw
/// view begins on 16 bytes); of a buffer of `width` bytes.
pub(super) fn twin_window(format: DXGI_FORMAT, first: u64, count: u32, stride: u32, raw: bool, width: u64) -> Option<(u64, u32, u32)> {
    use std::sync::atomic::Ordering::Relaxed;
    TWINS[0].fetch_add(1, Relaxed);
    let element = if raw {
        4
    } else if stride > 0 {
        u64::from(stride)
    } else {
        crate::resource::element(format.0 as u32).map_or(0, |(bytes, _)| bytes)
    };
    let (start, end) = (first * element, ((first + u64::from(count)) * element).next_multiple_of(4));
    let end = end.min(width & !3);
    let from = start & !15;
    if end <= start {
        return None;
    }
    let dwords = u32::try_from((end - from) / 4).ok()?;
    if from != start {
        TWINS[1].fetch_add(1, Relaxed);
    }
    Some((from / 4, dwords, (start - from) as u32))
}

pub(super) fn buffer_srv_pinned(
    address: u64,
    len: u64,
    desc: D3D12_SHADER_RESOURCE_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
) -> Option<(Kept, Option<std::sync::Arc<crate::shadow::Shadow>>)> {
    let (shadow, _, _) = buffer_srv_copy(address, len, desc, at, twin)?;
    let kept = Some(shadow.buffer.clone());
    let pin = shadow.is_exact_slab().then_some(shadow);
    Some((kept, pin))
}

pub(super) fn buffer_srv_copy(
    address: u64,
    len: u64,
    desc: D3D12_SHADER_RESOURCE_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
) -> Option<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)> {
    let shadow = crate::shadow::find(address, len)?;
    let (exact_override, start, view_len) =
        buffer_srv_copy_with_shadow(&shadow, address, len, desc, at, twin)?;
    Some((exact_override.unwrap_or(shadow), start, view_len))
}

/// Builds a buffer SRV at `at` (and optional `twin`) against an already-resolved
/// `&Shadow`, returning `Some((exact_override, start, view_len))` without cloning
/// `Arc<Shadow>` on the 96% non-exact fast path.
pub(super) fn buffer_srv_copy_with_shadow(
    base_shadow: &crate::shadow::Shadow,
    address: u64,
    _len: u64,
    mut desc: D3D12_SHADER_RESOURCE_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
) -> Option<(Option<std::sync::Arc<crate::shadow::Shadow>>, u64, u64)> {
    let mut offset = base_shadow.offset(address);
    let unit = element_size(&desc);
    // SAFETY: a buffer view's union member.
    let own = unsafe { &mut desc.Anonymous.Buffer };
    let start = address + own.FirstElement * unit;
    let view_len = u64::from(own.NumElements) * unit;
    let kind = (own.StructureByteStride, own.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0, desc.Format.0 as u32);
    let exact_override = view_home_exact(base_shadow, start, view_len, kind, false);
    let shadow: &crate::shadow::Shadow = if let Some(ref home) = exact_override {
        // Its own bytes: it begins at `home.offset(start)` (0 for dedicated,
        // slab bias for suballocated read-only exact copies).
        offset = home.offset(start);
        own.FirstElement = 0;
        home
    } else {
        base_shadow
    };
    // A structured view as a raw view of the same bytes (see `raw_window`).
    // SAFETY: a buffer view's union member.
    let structured = unsafe { desc.Anonymous.Buffer };
    let window = (desc.Format == DXGI_FORMAT_UNKNOWN)
        .then(|| raw_window(offset, structured.FirstElement, structured.NumElements, structured.StructureByteStride))
        .flatten();
    if let Some((first, count)) = window {
        desc.Format = DXGI_FORMAT_R32_TYPELESS;
        desc.Anonymous.Buffer = D3D12_BUFFER_SRV {
            FirstElement: first,
            NumElements: count,
            StructureByteStride: 0,
            Flags: D3D12_BUFFER_SRV_FLAG_RAW,
        };
    }
    let element = element_size(&desc);
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { &mut desc.Anonymous.Buffer };
    if window.is_none() {
        if element == 0 || !offset.is_multiple_of(element) {
            once!(
                offset,
                element,
                "buffer view not on an element of its host copy"
            );
            return None;
        }
        buffer.FirstElement += offset / element;
    }
    let (first, count, stride) = (buffer.FirstElement, buffer.NumElements, buffer.StructureByteStride);
    let raw = buffer.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0;
    let width = shadow.width();
    if !buffer_view_ok(desc.Format, first, count, stride, raw, width, false) {
        REFUSED_VIEWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        once!(
            format = desc.Format.0,
            first,
            count,
            stride,
            raw,
            width,
            "buffer view the host would refuse left null"
        );
        return None;
    }
    // The console has no component mapping; one the host does not know is the default's.
    if desc.Shader4ComponentMapping != D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING {
        desc.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    }
    let host = host()?;
    // SAFETY: a live buffer and a slot of our heap.
    unsafe {
        host.device
            .CreateShaderResourceView(&shadow.buffer, Some(&desc), at)
    };
    if let Some(twin) = twin {
        let window = twin_window(desc.Format, first, count, stride, raw, width);
        if let Some((first, count, by)) = window {
            desc.Format = DXGI_FORMAT_R32_TYPELESS;
            desc.Anonymous.Buffer = D3D12_BUFFER_SRV {
                FirstElement: first,
                NumElements: count,
                StructureByteStride: 0,
                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
            };
            // SAFETY: a live buffer and a slot of our heap.
            let start = unsafe {
                host.device
                    .CreateShaderResourceView(&shadow.buffer, Some(&desc), twin);
                shadow.buffer.GetGPUVirtualAddress() + first * 4
            };
            if by > 0 && !(staged(false, 1).is_some_and(|s| s.ptr == twin.ptr) && move_raw(twin, start, count.saturating_mul(4), by)) {
                TWINS[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                null_buffer_view(twin);
            }
        } else {
            null_buffer_view(twin);
        }
    }
    Some((exact_override, start, view_len))
}

/// An unordered access view of title buffer memory at `address` (`len`
/// bytes) on its host copy, as [`buffer_srv`]; false if the copy cannot be
/// written by shaders (upload memory).
/// shortcut: what shaders write stays in the host copy; title memory (and
/// so the CPU, and copies run on the CPU) does not see it.
pub(super) fn buffer_uav(
    address: u64,
    len: u64,
    desc: D3D12_UNORDERED_ACCESS_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
) -> Option<Kept> {
    let (shadow, _, _) = buffer_uav_copy(address, len, desc, at, twin)?;
    Some(Some(shadow.buffer.clone()))
}

pub(super) fn buffer_uav_copy(
    address: u64,
    len: u64,
    desc: D3D12_UNORDERED_ACCESS_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
) -> Option<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)> {
    let shadow = crate::shadow::find(address, len)?;
    let (exact_override, start, view_len) =
        buffer_uav_copy_with_shadow(&shadow, address, len, desc, at, twin)?;
    Some((exact_override.unwrap_or(shadow), start, view_len))
}

/// Builds a buffer UAV at `at` (and optional `twin`) against an already-resolved
/// `&Shadow`, returning `Some((exact_override, start, view_len))` without cloning
/// `Arc<Shadow>` on the non-exact fast path.
pub(super) fn buffer_uav_copy_with_shadow(
    base_shadow: &crate::shadow::Shadow,
    address: u64,
    _len: u64,
    mut desc: D3D12_UNORDERED_ACCESS_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
) -> Option<(Option<std::sync::Arc<crate::shadow::Shadow>>, u64, u64)> {
    let unit = {
        // SAFETY: a buffer view's union member.
        let b = unsafe { desc.Anonymous.Buffer };
        if b.StructureByteStride > 0 {
            u64::from(b.StructureByteStride)
        } else if b.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0 {
            4
        } else {
            crate::resource::element(desc.Format.0 as u32).map_or(0, |(bytes, _)| bytes)
        }
    };
    // SAFETY: a buffer view's union member.
    let own = unsafe { &mut desc.Anonymous.Buffer };
    let start = address + own.FirstElement * unit;
    let view_len = u64::from(own.NumElements) * unit;
    let kind = (own.StructureByteStride, own.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0, desc.Format.0 as u32);
    let mut address = address;
    let exact_override = view_home_exact(base_shadow, start, view_len, kind, true);
    let shadow: &crate::shadow::Shadow = if let Some(ref home) = exact_override {
        // Its own bytes: it begins where they do.
        address = start;
        own.FirstElement = 0;
        home
    } else {
        base_shadow
    };
    if !shadow.allow_uav() {
        once!("unordered access to a buffer whose host copy shaders cannot write");
        return None;
    }
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { &mut desc.Anonymous.Buffer };
    let element = if buffer.StructureByteStride > 0 {
        u64::from(buffer.StructureByteStride)
    } else if buffer.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0 {
        4
    } else {
        crate::resource::element(desc.Format.0 as u32).map_or(0, |(bytes, _)| bytes)
    };
    let offset = shadow.offset(address);
    // A structured view as a raw view of the same bytes (see `raw_window`).
    let window = (desc.Format == DXGI_FORMAT_UNKNOWN)
        .then(|| raw_window(offset, buffer.FirstElement, buffer.NumElements, buffer.StructureByteStride))
        .flatten();
    if let Some((first, count)) = window {
        buffer.FirstElement = first;
        buffer.NumElements = count;
        buffer.StructureByteStride = 0;
        buffer.Flags = D3D12_BUFFER_UAV_FLAG_RAW;
    } else {
        if element == 0 || !offset.is_multiple_of(element) {
            once!(offset, element, "unordered buffer view not on an element of its host copy");
            return None;
        }
        buffer.FirstElement += offset / element;
    }
    buffer.CounterOffsetInBytes = 0;
    let (first, count, stride) = (buffer.FirstElement, buffer.NumElements, buffer.StructureByteStride);
    let raw = buffer.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0;
    if window.is_some() {
        // (Left out at first: every structured unordered access view was then
        // refused by `buffer_view_ok` and left null, runs 15 and 16.)
        desc.Format = DXGI_FORMAT_R32_TYPELESS;
    }
    let width = shadow.width();
    if !buffer_view_ok(desc.Format, first, count, stride, raw, width, true) {
        REFUSED_VIEWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        once!(
            format = desc.Format.0,
            first,
            count,
            stride,
            raw,
            width,
            "unordered buffer view the host would refuse left null"
        );
        return None;
    }
    let host = host()?;
    // SAFETY: a live buffer and a slot of our heap.
    unsafe {
        host.device
            .CreateUnorderedAccessView(&shadow.buffer, None::<&ID3D12Resource>, Some(&desc), at)
    };
    if let Some(twin) = twin {
        let window = twin_window(desc.Format, first, count, stride, raw, width);
        if let Some((first, count, by)) = window {
            desc.Format = DXGI_FORMAT_R32_TYPELESS;
            desc.Anonymous.Buffer = D3D12_BUFFER_UAV {
                FirstElement: first,
                NumElements: count,
                StructureByteStride: 0,
                CounterOffsetInBytes: 0,
                Flags: D3D12_BUFFER_UAV_FLAG_RAW,
            };
            // SAFETY: a live buffer and a slot of our heap.
            let start = unsafe {
                host.device
                    .CreateUnorderedAccessView(&shadow.buffer, None::<&ID3D12Resource>, Some(&desc), twin);
                shadow.buffer.GetGPUVirtualAddress() + first * 4
            };
            if by > 0 && !(staged(false, 1).is_some_and(|s| s.ptr == twin.ptr) && move_raw(twin, start, count.saturating_mul(4), by)) {
                TWINS[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                null_buffer_view(twin);
            }
        } else {
            null_buffer_view(twin);
        }
    }
    Some((exact_override, start, view_len))
}

/// Whether the host can make a shader (or unordered access) view of
/// `texture` in `format` (none: the texture's own). The console allows any
/// view; the host refuses (and removes the device for) views without the
/// resource's permission, of typed depth, and in another format than a
/// typed resource's. A view of a typed texture in another format of its
/// family takes the texture's format.
/// shortcut: such a view (sRGB of UNORM, say) reads without its
/// conversion; cast with castable formats if colors come out wrong.
pub(super) fn fits(
    texture: &ID3D12Resource,
    mut format: Option<&mut DXGI_FORMAT>,
    unordered: bool,
    castable_r9g9b9e5: bool,
) -> bool {
    use crate::resource::{DEPTH_FORMATS, family};
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    let allowed = if unordered {
        d.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 != 0
    } else {
        d.Flags.0 & D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE.0 == 0
    };
    let own = d.Format.0 as u32;
    if !allowed || DEPTH_FORMATS.iter().any(|&(typed, _)| typed == own) {
        if unordered {
            crate::resource::DEPTH_UNORDERED[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        once!(
            unordered,
            format = own,
            flags = d.Flags.0,
            "view the host does not allow"
        );
        return false;
    }
    // Every family has more than one format, its typeless one first.
    let typeless = family(own) == own && family(own + 1) == own;
    if let Some(format) = format.as_deref_mut()
        && unordered
        && let Some(&(_, linear)) = crate::resource::SRGB
            .iter()
            .find(|&&(s, _)| s == format.0 as u32)
    {
        format.0 = linear as i32;
    }
    let view = format.as_ref().map_or(0, |f| f.0 as u32);
    if view == 0 {
        return !typeless;
    }
    // Relaxed format casting: `R32_UINT`/`R32_TYPELESS` UAV textures created
    // with `pCastableFormats` including `R9G9B9E5_SHAREDEXP` (67) accept direct
    // `R9G9B9E5_SHAREDEXP` SRVs without overwriting the view format.
    if castable_r9g9b9e5 && !unordered && view == 67 && matches!(own, 39 | 42) {
        return true;
    }
    // A view of a target whose format the host refuses, in the title's
    // format: in the stand-in the host copy has.
    if view != own && crate::resource::target_format(view) == own {
        if let Some(format) = format {
            *format = d.Format;
        }
        return true;
    }
    if family(view) != family(own) {
        once!(view, own, "view format of another family");
        return false;
    }
    if let Some(format) = format
        && !typeless
    {
        crate::resource::note_cast(
            if unordered { "unordered access" } else { "shader resource" },
            own,
            view,
        );
        *format = d.Format;
    }
    true
}

/// The title's unordered access view of a depth texture, as a view of the
/// texture's colour twin `twin` ([`crate::resource::Twin`]): the same mip
/// and slices, in the colour format of the twin's family for a depth or
/// typeless format (R16_UNORM for 16-bit depth, R32_FLOAT for 32-bit; the
/// bits are the same). Without a description: mip 0 of every slice.
/// The twin of a stencil plane (R8) stands for the views of that plane
/// only, which become R8_UINT views of its one plane; `None` for a view of
/// the depth plane, which the twin does not stand for. The depth plane has
/// a twin of its own, viewed as a depth texture's without stencil: a view
/// in the format of the depth plane of a depth-stencil format (21, 46)
/// takes the twin's colour format too.
pub(super) fn twin_uav(
    twin: &ID3D12Resource,
    desc: Option<&D3D12_UNORDERED_ACCESS_VIEW_DESC>,
) -> Option<D3D12_UNORDERED_ACCESS_VIEW_DESC> {
    // SAFETY: a live resource.
    let d = unsafe { twin.GetDesc() };
    let mut desc = desc.cloned().unwrap_or_else(|| {
        let mut all = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        if d.DepthOrArraySize > 1 {
            all.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2DARRAY;
            all.Anonymous.Texture2DArray = D3D12_TEX2D_ARRAY_UAV {
                ArraySize: u32::from(d.DepthOrArraySize),
                ..Default::default()
            };
        }
        all
    });
    // A stencil plane's twin (R8 typeless, 60): the title's view is of the
    // stencil plane if it names plane 1 or a stencil view format (22, 47).
    if d.Format.0 == 60 {
        let mut plane = 0;
        match desc.ViewDimension {
            D3D12_UAV_DIMENSION_TEXTURE2D => {
                // SAFETY: the member the dimension names.
                let mut view = unsafe { desc.Anonymous.Texture2D };
                plane = std::mem::take(&mut view.PlaneSlice);
                desc.Anonymous.Texture2D = view;
            }
            D3D12_UAV_DIMENSION_TEXTURE2DARRAY => {
                // SAFETY: the member the dimension names.
                let mut view = unsafe { desc.Anonymous.Texture2DArray };
                plane = std::mem::take(&mut view.PlaneSlice);
                desc.Anonymous.Texture2DArray = view;
            }
            _ => {}
        }
        if plane != 1 && !matches!(desc.Format.0, 22 | 47) {
            return None;
        }
        desc.Format.0 = 62;
        return Some(desc);
    }
    // None, typeless and depth formats (R16: 0, 53, 55; R32: 0, 39, 40),
    // and those of a depth-stencil format's depth plane (19 to 21, 44 to
    // 46), for the twin of such a plane.
    desc.Format.0 = match (desc.Format.0, d.Format.0) {
        (0 | 53 | 55 | 19..=21 | 44..=46, 53) => 56,
        (0 | 39 | 40 | 19..=21 | 44..=46, 39) => 41,
        (other, _) => other,
    };
    Some(desc)
}

/// The bytes of the host's constant buffer view for a title's of `size`:
/// whole 256s, and at most the 64 KiB a shader can index. The host removes
/// the device for a larger view, and the title's heap holds such sizes in
/// slots it does not use.
pub(super) fn constant_bytes(size: u32) -> u32 {
    const LARGEST: u32 = 64 << 10;
    size.min(LARGEST).next_multiple_of(256)
}

/// Host CBV and raw-SRV descriptions for a constant buffer of `size` bytes at
/// `gpu` inside a buffer starting at `base` of `width` bytes (`None`: `gpu` is
/// out of `[base, base + width)` or not 16-byte aligned).
pub(super) fn constant_descs(
    base: u64,
    width: u64,
    gpu: u64,
    size: u32,
) -> Option<(D3D12_CONSTANT_BUFFER_VIEW_DESC, Option<D3D12_SHADER_RESOURCE_VIEW_DESC>)> {
    let offset = gpu.checked_sub(base).filter(|&o| o < width && crate::port_cbv::raw_ok(o))?;
    let room = width - offset;
    let want = u64::from(constant_bytes(size));
    let cbv_size = want.min(room & !255) as u32;
    let cbv = if gpu.is_multiple_of(256) && cbv_size > 0 {
        D3D12_CONSTANT_BUFFER_VIEW_DESC {
            BufferLocation: gpu,
            SizeInBytes: cbv_size,
        }
    } else {
        D3D12_CONSTANT_BUFFER_VIEW_DESC::default()
    };
    let bytes = want.min(room) & !3;
    let raw = (bytes > 0).then_some(D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV {
                FirstElement: offset / 4,
                NumElements: (bytes / 4) as u32,
                StructureByteStride: 0,
                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
            },
        },
    });
    Some((cbv, raw))
}

/// Renderer port 5 ([`crate::port_cbv`]): the constant buffer of `size` bytes
/// at `gpu` of `buffer` as a constant buffer view at `at` where it can be (on
/// 256 bytes; else a null one) and a raw view of its bytes at `twin`, which
/// translated shaders read. `false` (nothing made): not on 16 bytes.
pub(super) fn constant_twinned(
    buffer: &ID3D12Resource,
    gpu: u64,
    size: u32,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: D3D12_CPU_DESCRIPTOR_HANDLE,
) -> bool {
    let Some(host) = host() else { return false };
    // SAFETY: a live buffer.
    let (base, width) = unsafe { (buffer.GetGPUVirtualAddress(), buffer.GetDesc().Width) };
    let Some((cbv, raw)) = constant_descs(base, width, gpu, size) else {
        return false;
    };
    // SAFETY: slots of our heaps; the ranges lie in the live buffer.
    unsafe {
        host.device.CreateConstantBufferView(Some(&cbv), at);
        match raw {
            Some(raw) => host.device.CreateShaderResourceView(buffer, Some(&raw), twin),
            None => null_buffer_view(twin),
        }
    }
    crate::port_cbv::twinned();
    true
}

/// Makes the host descriptor for `view` at `at`: the host resource it
/// views, or `None` if it cannot.
pub(super) fn make(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) -> Option<Kept> {
    make_twinned(view, at, None)
}

/// Process-wide 16-shard `RwLock` CPU-only SRV cache for repeated
/// `View::Shader(resource, desc)` object texture views (`sync_heaps` and
/// `list::thin`). Stores zero `ID3D12Resource` handles (never pins VRAM) and
/// resets each shard lazily on frame advance. Keyed by
/// `(resource, desc, copy.serial, first_shown)` so ABA and mip-streaming
/// mismatches are impossible.
pub(super) struct SharedSrvCache {
    pub(super) _heap: ID3D12DescriptorHeap,
    pub(super) start: usize,
    pub(super) step: usize,
    pub(super) shards: [SrvShard; Self::SHARDS],
}

pub(super) type SrvCacheKey = (usize, Option<[u32; 10]>, u64, u32);
pub(super) type SrvCacheMap = std::collections::HashMap<
    SrvCacheKey,
    u32,
    std::hash::BuildHasherDefault<crate::descriptor::FxHasher>,
>;

pub(super) struct SrvShardState {
    pub(super) frame: u64,
    pub(super) next: u32,
    pub(super) map: SrvCacheMap,
}

#[repr(align(64))]
pub(super) struct SrvShard(std::sync::RwLock<SrvShardState>);

// SAFETY: CPU-only descriptor heap partitioned into `SHARDS` disjoint regions;
// every access to shard `s` holds `shards[s]`'s `RwLock`.
unsafe impl Send for SharedSrvCache {}
// SAFETY: as above.
unsafe impl Sync for SharedSrvCache {}

impl SharedSrvCache {
    pub(super) const SHARDS: usize = 16;
    pub(super) const SHARD_SLOTS: u32 = 512;

    pub(super) fn new(host: &crate::host::Host) -> Option<Self> {
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        // SAFETY: plain non-shader-visible CPU descriptor heap creation.
        let heap: ID3D12DescriptorHeap = unsafe {
            host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: kind,
                NumDescriptors: Self::SHARDS as u32 * Self::SHARD_SLOTS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                NodeMask: 0,
            })
        }
        .ok()?;
        // SAFETY: live heap, plain queries.
        let (start, step) = unsafe {
            (
                heap.GetCPUDescriptorHandleForHeapStart().ptr,
                host.device.GetDescriptorHandleIncrementSize(kind) as usize,
            )
        };
        let shards = std::array::from_fn(|_| {
            SrvShard(std::sync::RwLock::new(SrvShardState {
                frame: u64::MAX,
                next: 0,
                map: SrvCacheMap::with_capacity_and_hasher(64, Default::default()),
            }))
        });
        Some(Self { _heap: heap, start, step, shards })
    }

    #[inline]
    pub(super) fn shard_index(resource: usize) -> usize {
        (resource.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 60) & (Self::SHARDS - 1)
    }

    #[inline]
    pub(super) fn slot(&self, shard: usize, idx: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.start + (shard * Self::SHARD_SLOTS as usize + idx as usize) * self.step,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn copy_or_create(
        &self,
        device: &ID3D12Device,
        resource: crate::object::This,
        copy: &crate::resource::HostTexture,
        desc: &Option<[u32; 10]>,
        first_shown: u32,
        frame: u64,
        dst: D3D12_CPU_DESCRIPTOR_HANDLE,
    ) -> CachedSrv {
        let res_id = resource as usize;
        let s_idx = Self::shard_index(res_id);
        let cache_key = (res_id, *desc, copy.serial, first_shown);
        {
            let shard = self.shards[s_idx].0.read().unwrap_or_else(|e| e.into_inner());
            if shard.frame == frame
                && let Some(&idx) = shard.map.get(&cache_key)
            {
                let src = self.slot(s_idx, idx);
                // SAFETY: `src` stays immutable while this shard's read guard is held.
                unsafe {
                    device.CopyDescriptorsSimple(1, dst, src, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
                }
                return CachedSrv::Copied;
            }
            if shard.frame != u64::MAX && frame < shard.frame {
                return CachedSrv::Bypass;
            }
        }
        let mut shard = self.shards[s_idx].0.write().unwrap_or_else(|e| e.into_inner());
        if shard.frame != frame {
            if shard.frame != u64::MAX && frame < shard.frame {
                return CachedSrv::Bypass;
            }
            shard.frame = frame;
            shard.next = 0;
            shard.map.clear();
        }
        if let Some(&idx) = shard.map.get(&cache_key) {
            let src = self.slot(s_idx, idx);
            // SAFETY: holding this shard's write guard; `src` is live.
            unsafe {
                device.CopyDescriptorsSimple(1, dst, src, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
            }
            return CachedSrv::Copied;
        }
        if shard.next >= Self::SHARD_SLOTS {
            return CachedSrv::Bypass;
        }
        let idx = shard.next;
        let handle = self.slot(s_idx, idx);
        if !make_object_texture_srv(device, resource, copy, desc, first_shown, handle) {
            return CachedSrv::Refused;
        }
        shard.next = idx + 1;
        shard.map.insert(cache_key, idx);
        // SAFETY: `handle` was just populated under this shard's write guard.
        unsafe {
            device.CopyDescriptorsSimple(1, dst, handle, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
        }
        CachedSrv::Copied
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CachedSrv {
    Copied,
    Refused,
    Bypass,
}

pub(super) fn shared_srv_cache() -> Option<&'static SharedSrvCache> {
    static COPY_ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*COPY_ON.get_or_init(|| std::env::var_os("VICTORY_VIEW_COPY").is_none_or(|v| v != "0")) {
        return None;
    }
    static CACHE: std::sync::OnceLock<Option<SharedSrvCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| host().and_then(SharedSrvCache::new)).as_ref()
}

pub(super) fn make_object_texture_srv(
    device: &ID3D12Device,
    resource: crate::object::This,
    copy: &crate::resource::HostTexture,
    desc: &Option<[u32; 10]>,
    first_shown: u32,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) -> bool {
    let texture = &copy.texture;
    let mut desc = desc.as_ref().map(srv_desc);
    if copy.castable_r9g9b9e5
        && crate::resource::texture_format(resource) == Some(67)
    {
        match &mut desc {
            Some(d) if d.Format == DXGI_FORMAT_UNKNOWN => {
                d.Format = DXGI_FORMAT_R9G9B9E5_SHAREDEXP;
            }
            None => {
                // SAFETY: a live texture.
                let td = unsafe { texture.GetDesc() };
                let mut d = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R9G9B9E5_SHAREDEXP,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    ..Default::default()
                };
                match td.Dimension {
                    D3D12_RESOURCE_DIMENSION_TEXTURE3D => {
                        d.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE3D;
                        d.Anonymous.Texture3D = D3D12_TEX3D_SRV {
                            MipLevels: u32::from(td.MipLevels),
                            ..Default::default()
                        };
                    }
                    D3D12_RESOURCE_DIMENSION_TEXTURE2D if td.DepthOrArraySize > 1 => {
                        d.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2DARRAY;
                        d.Anonymous.Texture2DArray = D3D12_TEX2D_ARRAY_SRV {
                            MipLevels: u32::from(td.MipLevels),
                            ArraySize: u32::from(td.DepthOrArraySize),
                            ..Default::default()
                        };
                    }
                    _ => {
                        d.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D;
                        d.Anonymous.Texture2D = D3D12_TEX2D_SRV {
                            MipLevels: u32::from(td.MipLevels),
                            ..Default::default()
                        };
                    }
                }
                desc = Some(d);
            }
            _ => {}
        }
    }
    if !fits(texture, desc.as_mut().map(|d| &mut d.Format), false, copy.castable_r9g9b9e5) {
        return false;
    }
    if first_shown > 0 {
        // SAFETY: a live resource.
        let own = unsafe { texture.GetDesc() };
        let whole = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: own.Format,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: 5768,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: u32::MAX,
                    PlaneSlice: 0,
                    ResourceMinLODClamp: 0.0,
                },
            },
        };
        crate::tiles::show_from(desc.get_or_insert(whole), first_shown, u32::from(own.MipLevels));
    }
    if copy.base > 0
        && let Some(desc) = &mut desc
    {
        from_base(desc, copy.base);
    }
    // SAFETY: a live texture and a slot of our heap.
    unsafe {
        device.CreateShaderResourceView(
            texture,
            desc.as_ref().map(std::ptr::from_ref),
            at,
        )
    };
    true
}

pub(super) type BufCopy = (std::sync::Arc<crate::shadow::Shadow>, u64, u64);

/// As [`make_twinned`], returning `(kept, buf_copy)` for `ListViews` so buffer
/// views skip a second `shadow::find` + `view_home` (`buffer_copy`) and avoid
/// cloning `shadow.buffer` (`AddRef`/`Release`) when `buf_copy` already holds
/// the `Arc<Shadow>` owning `shadow.buffer`.
pub(super) fn make_twinned_listed(
    view: &View,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
) -> Option<(Kept, Option<BufCopy>)> {
    let finish_buf = |base: u64, width: u64, (shadow, start, view_len): BufCopy| -> (Kept, Option<BufCopy>) {
        if view_len > 0 && start >= base && start - base < width.max(1) {
            (None, Some((shadow, start, view_len)))
        } else {
            let kept = Some(shadow.buffer.clone());
            let bc = if view_len > 0 { buffer_copy(view) } else { None };
            (kept, bc)
        }
    };
    match view {
        View::Placed(unordered, resource, desc) if resource[0] == 1 => {
            let len = u64::from(resource[4]) | u64::from(resource[5]) << 32;
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            let words: &[u32; 10] = desc[..10].try_into().unwrap_or(&[0; 10]);
            if len == 0 {
                return None;
            }
            let copy = if *unordered {
                buffer_uav_copy(address, len, uav_desc(words), at, twin)?
            } else {
                buffer_srv_copy(address, len, srv_desc(words), at, twin)?
            };
            Some(finish_buf(address, len, copy))
        }
        View::Shader(resource, Some(desc))
            if crate::resource::host_copy(*resource as crate::object::This).is_none() =>
        {
            if let Some((data, len)) = crate::resource::buffer_bytes(*resource as crate::object::This) {
                let copy = buffer_srv_copy(data as u64, len, srv_desc(desc), at, twin)?;
                return Some(finish_buf(data as u64, len, copy));
            }
            make_twinned(view, at, twin).map(|k| (k, None))
        }
        View::Unordered(resource, _, Some(desc))
            if crate::resource::host_resource(*resource as crate::object::This).is_none() =>
        {
            if let Some((data, len)) = crate::resource::buffer_bytes(*resource as crate::object::This) {
                let copy = buffer_uav_copy(data as u64, len, uav_desc(desc), at, twin)?;
                return Some(finish_buf(data as u64, len, copy));
            }
            None
        }
        _ => make_twinned(view, at, twin).map(|k| (k, None)),
    }
}

/// [`make`]; `twin`: where the raw twin of a buffer view goes
/// ([`raw_twins`]; a constant buffer's is the same view again, other views
/// have none).
pub(super) fn make_twinned(
    view: &View,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
) -> Option<Kept> {
    make_twinned_pinned(view, at, twin).map(|(kept, _)| kept)
}

/// As [`make_twinned`], also returning the `Arc<Shadow>` when the view is
/// backed by a suballocated [`crate::shadow::exact_suballoc`] slab slot so
/// static descriptor slots can pin it in [`HostHeap::slab_pins`].
pub(super) fn make_twinned_pinned(
    view: &View,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
) -> Option<(Kept, Option<std::sync::Arc<crate::shadow::Shadow>>)> {
    let host = host()?;
    let device = &host.device;
    match view {
        &View::Constant(address, size) => {
            if address == 0 || size == 0 {
                return None;
            }
            let use_twin = twin.filter(|_| crate::port_cbv::on());
            let shadow = constant_home(address, size, use_twin.is_some())?;
            let gpu = shadow.gpu(address);
            if let Some(twin) = use_twin {
                // Renderer port 5: shaders read constant buffers as raw bytes
                // through the twin; a constant buffer view there would be read
                // raw, with no end on AMD.
                let ok = constant_twinned(&shadow.buffer, gpu, size, at, twin);
                let kept = Some(shadow.buffer.clone());
                let pin = shadow.is_exact_slab().then_some(shadow);
                return ok.then_some((kept, pin));
            }
            let offset = shadow.offset(address);
            let room = shadow.width().saturating_sub(offset);
            let cbv_size = u64::from(constant_bytes(size)).min(room & !255) as u32;
            if gpu % 256 != 0 || cbv_size == 0 {
                once!(
                    address = format_args!("{address:#x}"),
                    cbv_size,
                    "constant buffer not 256-byte aligned on the host"
                );
                return None;
            }
            if heap_cbv_as_raw() {
                let raw = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_SRV {
                            FirstElement: offset / 4,
                            NumElements: cbv_size / 4,
                            StructureByteStride: 0,
                            Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                        },
                    },
                };
                // SAFETY: slot of our heap; `offset` is 256-byte (hence 16-byte)
                // aligned and `[offset, offset + cbv_size)` lies in `shadow.buffer`.
                unsafe { device.CreateShaderResourceView(&shadow.buffer, Some(&raw), at) };
            } else {
                let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
                    BufferLocation: gpu,
                    SizeInBytes: cbv_size,
                };
                // SAFETY: slots of our heap; the range lies in the host copy.
                unsafe {
                    device.CreateConstantBufferView(Some(&desc), at);
                    if let Some(twin) = twin {
                        device.CreateConstantBufferView(Some(&desc), twin);
                    }
                }
            }
            let kept = Some(shadow.buffer.clone());
            let pin = shadow.is_exact_slab().then_some(shadow);
            Some((kept, pin))
        }
        View::Shader(resource, desc) => {
            let resource = *resource as crate::object::This;
            if let Some(copy) = crate::resource::host_copy(resource) {
                // Ensure any in-flight `EnqueueMakeResident` paging fence on this
                // texture's underlying heap/resource has settled before publishing
                // its view into the live shader-visible bindless heap.
                crate::residency::settle_raw(copy.pageable_raw());
                let texture = &copy.texture;
                // The title's views of textures with a stencil plane, as it
                // describes them (format, dimension, component mapping, a
                // pad, then first level, levels, plane): each distinct one
                // once. They say how its shaders read the stencil plane
                // (the lighting takes each pixel's material class and its
                // "inside a room" bit from it).
                #[cfg(feature = "diagnostics")]
                {
                    // SAFETY: a live resource.
                    let own = unsafe { texture.GetDesc() }.Format.0;
                    if matches!(own, 19..=22 | 44..=47) {
                        static SEEN: Mutex<Vec<(i32, Option<[u32; 10]>)>> = Mutex::new(Vec::new());
                        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
                        if seen.len() < 64 && !seen.contains(&(own, *desc)) {
                            seen.push((own, *desc));
                            tracing::info!(
                                ?resource,
                                texture_format = own,
                                view = ?desc,
                                "shader view of a depth-stencil texture"
                            );
                        }
                    }
                }
                let first_shown = crate::resource::first_shown(resource).unwrap_or(0);
                if let Some(cache) = shared_srv_cache() {
                    let frame = crate::frame::current();
                    match cache.copy_or_create(device, resource, &copy, desc, first_shown, frame, at) {
                        CachedSrv::Copied => return Some((Some(texture.clone()), None)),
                        CachedSrv::Refused => return None,
                        CachedSrv::Bypass => {}
                    }
                }
                if !make_object_texture_srv(device, resource, &copy, desc, first_shown, at) {
                    return None;
                }
                Some((Some(texture.clone()), None))
            } else if let (Some((data, len)), Some(desc)) =
                (crate::resource::buffer_bytes(resource), desc)
            {
                buffer_srv_pinned(data as u64, len, srv_desc(desc), at, twin)
            } else if let Some(desc) = desc
                && desc[1] == D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE.0 as u32
                && crate::hwrt::active()
            {
                let console_tlas_va = u64::from(desc[4]) | u64::from(desc[5]) << 32;
                if let Some((host_va, kept)) = crate::hwrt::tlas_for_descriptor(console_tlas_va) {
                    let host_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: DXGI_FORMAT_UNKNOWN,
                        ViewDimension: D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE,
                        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                            RaytracingAccelerationStructure:
                                D3D12_RAYTRACING_ACCELERATION_STRUCTURE_SRV { Location: host_va },
                        },
                    };
                    // SAFETY: valid descriptor slot and host TLAS address.
                    unsafe {
                        device.CreateShaderResourceView(
                            None::<&ID3D12Resource>,
                            Some(&host_desc),
                            at,
                        );
                    }
                    Some((Some(kept), None))
                } else {
                    None
                }
            } else {
                None
            }
        }
        View::Unordered(resource, _counter, desc) => {
            let resource = *resource as crate::object::This;
            if let Some(copy) = crate::resource::host_copy(resource) {
                crate::residency::settle_raw(copy.pageable_raw());
            }
            let Some(texture) = crate::resource::host_resource(resource) else {
                return match (crate::resource::buffer_bytes(resource), desc) {
                    (Some((data, len)), Some(desc)) => {
                        buffer_uav(data as u64, len, uav_desc(desc), at, twin).map(|k| (k, None))
                    }
                    _ => None,
                };
            };
            // The first such views of depth textures are logged as the
            // title describes them (format, dimension, then mip, slices and
            // plane): they say which planes shaders write, and as what.
            if crate::resource::depth_and_unordered(resource) {
                static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 512 {
                    tracing::info!(
                        ?resource,
                        view = ?desc,
                        "unordered access view of a depth texture"
                    );
                }
            }
            let mut desc = desc.as_ref().map(uav_desc);
            // A depth texture's unordered access is its colour twin's: the
            // host gives a depth texture none.
            let twin = crate::resource::twin_resource(resource)
                .and_then(|twin| Some((twin, twin_uav(twin, desc.as_ref())?)))
                // A view of the depth plane of a texture with a stencil
                // plane: of that plane's own twin.
                .or_else(|| {
                    let twin = crate::resource::twin_plane_resource(resource)?;
                    Some((twin, twin_uav(twin, desc.as_ref())?))
                });
            let texture = match twin {
                Some((twin, view)) => {
                    desc = Some(view);
                    twin
                }
                None => texture,
            };
            if !fits(texture, desc.as_mut().map(|d| &mut d.Format), true, false) {
                return None;
            }
            // SAFETY: a live texture and a slot of our heap.
            unsafe {
                device.CreateUnorderedAccessView(
                    texture,
                    None::<&ID3D12Resource>,
                    desc.as_ref().map(std::ptr::from_ref),
                    at,
                )
            };
            Some((Some(texture.clone()), None))
        }
        View::Sampler(words) => {
            // SAFETY: 13 words in the host's layout.
            let desc = unsafe {
                std::ptr::from_ref(words)
                    .cast::<D3D12_SAMPLER_DESC>()
                    .read_unaligned()
            };
            let cmp = desc.ComparisonFunc.0;
            let filter = desc.Filter.0 as u32;
            // `#4160`: D3D12 selects comparison sampling strictly via filter
            // reduction bits (`(filter >> 7) & 3 == 1`); ordinary filters can
            // carry an unused `ComparisonFunc` without being comparison samplers.
            if (2..=7).contains(&cmp) && (!crate::sampler::is_comparison_filter(filter) || (filter & 0x7f) == 0) {
                static WARNED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                if WARNED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 16 {
                    tracing::warn!(
                        filter = format_args!("{filter:#x}"),
                        cmp,
                        "View::Sampler has ComparisonFunc in 2..=7 with non-comparison or point filter"
                    );
                }
            }
            let desc = crate::sampler::filtered(desc);
            // SAFETY: a slot of our sampler heap.
            unsafe { device.CreateSampler(&desc, at) };
            Some((None, None))
        }
        View::ConsoleSampler(words) => {
            let desc = crate::sampler::filtered(crate::sampler::console(
                words,
                crate::sampler::aniso_point_mip(device),
            ));
            // SAFETY: a slot of our sampler heap.
            unsafe { device.CreateSampler(&desc, at) };
            Some((None, None))
        }
        View::Placed(unordered, resource, desc) => {
            if let Some(view) = placed_texture(view) {
                return make(&view, at).map(|k| (k, None));
            }
            const BUFFER: u32 = 1;
            if resource[0] != BUFFER {
                let at = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                if *unordered || at != 0 {
                    // shortcut: unordered access to a texture the title placed
                    // itself is not mirrored; give it a resource as shader
                    // views of such textures get when a dispatch writes one.
                    // Each texture is said once (the first 64), with how many times
                    // such a view was asked for so far: what shaders write through
                    // them is lost.
                    static SAID: Mutex<std::collections::BTreeSet<u64>> = Mutex::new(std::collections::BTreeSet::new());
                    static TIMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                    let times = TIMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
                    if (said.len() < 64 && said.insert(at)) || times.is_power_of_two() {
                        tracing::warn!(
                            address = format_args!("{at:#x}"),
                            unordered = *unordered,
                            times,
                            "placed texture view not mirrored (null): resource {resource:?}, view {:?}",
                            &desc[..10]
                        );
                    }
                }
                return None;
            }
            // The resource description's width, after the alignment.
            let len = u64::from(resource[4]) | u64::from(resource[5]) << 32;
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            let words: &[u32; 10] = desc[..10].try_into().unwrap_or(&[0; 10]);
            // An empty title buffer: nothing to view, and no host copy to
            // look for (#70: such views were in flight at device removals).
            if len == 0 {
                return None;
            }
            if *unordered {
                buffer_uav(address, len, uav_desc(words), at, twin).map(|k| (k, None))
            } else {
                buffer_srv_pinned(address, len, srv_desc(words), at, twin)
            }
        }
    }
}

/// The view `desc` of a texture, of a host copy of its levels from `base`
/// on (`crate::resource::held_only`). What it shows of larger ones, if any,
/// is left out.
pub(super) fn from_base(desc: &mut D3D12_SHADER_RESOURCE_VIEW_DESC, base: u32) {
    if desc.ViewDimension != D3D12_SRV_DIMENSION_TEXTURE2D {
        return;
    }
    // SAFETY: the member its dimension says.
    let t = unsafe { &mut desc.Anonymous.Texture2D };
    let lost = base.saturating_sub(t.MostDetailedMip);
    t.MostDetailedMip = t.MostDetailedMip.saturating_sub(base);
    if t.MipLevels != u32::MAX {
        t.MipLevels = t.MipLevels.saturating_sub(lost).max(1);
    }
    t.ResourceMinLODClamp = (t.ResourceMinLODClamp - base as f32).max(0.0);
}

/// Writes of a slot with another view of the placed texture it showed,
/// since the start: the slot kept showing the old view.
pub(crate) static KEPT_VIEWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What the texture view a slot is written with has to do with the one it
/// shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kin {
    /// A view of the same placed texture ([`same_placed_texture`]).
    Same,
    /// A texture of the same description placed elsewhere (moved, or one of
    /// its kind).
    Moved,
    /// One of the same format and shape in another size: the same texture
    /// with more or fewer levels, as a title streams it.
    Sized,
    /// A view of the same dimension, of another texture.
    Other,
    /// A view no shader that reads the one can read.
    None,
}

impl Kin {
    /// Whether the slot goes on showing what it shows, by [`keep_shown`].
    pub(super) fn kept(self, keep: u8) -> bool {
        match self {
            Kin::Same => true,
            Kin::Moved | Kin::Sized => keep >= 1,
            Kin::Other => keep >= 2,
            Kin::None => false,
        }
    }
}

/// [`Kin`] of the view `old`, which a slot shows, and `new`.
pub(super) fn kin(old: &View, new: &View) -> Kin {
    if same_placed_texture(old, new) {
        return Kin::Same;
    }
    if let (View::Placed(false, a, from), View::Placed(false, b, to)) = (old, new) {
        if a[0] == 1 || b[0] == 1 || from[1] != to[1] {
            return Kin::None;
        }
        // (Width, 64 bits, height, depth and levels, format: words 4 to 8.)
        if a[0] == b[0] && a[2..13] == b[2..13] {
            return Kin::Moved;
        }
        let (wide, high) = ([a[4], b[4]].map(u64::from), [a[6], b[6]].map(u64::from));
        return if from[0] == to[0] && a[0] == b[0] && wide[0] * high[1] == wide[1] * high[0] {
            Kin::Sized
        } else {
            Kin::Other
        };
    }
    let dimension = |view: &View| match view {
        View::Placed(false, resource, desc) if resource[0] != 1 => desc[1],
        View::Shader(r, Some(desc)) if crate::resource::buffer_bytes(*r as crate::object::This).is_none() => desc[1],
        _ => 0,
    };
    match (dimension(old), dimension(new)) {
        (0, _) | (_, 0) => Kin::None,
        (a, b) if a == b => Kin::Other,
        _ => Kin::None,
    }
}

/// Whether a slot that is written with a view of another texture goes on
/// showing the one it shows until the new one is made and its upload has run
/// (`VICTORY_KEEP_SHOWN`): 0: never, it reads as zeros, then as the neutral
/// texture; 1: one of the same kind in another place or size; 2: any of the
/// same dimension; `checked`: as 1, except that a texture of the same
/// description placed elsewhere ([`Kin::Moved`]) is kept only when both
/// memories begin and end with the same 4 KiB.
pub(super) fn keep_shown() -> u8 {
    #[cfg(any(feature = "diagnostics", feature = "ab"))]
    if let Some(on) = crate::ab::pick("VICTORY_KEEP_SHOWN") {
        return if on { 2 } else { 0 };
    }
    static KEEP: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *KEEP.get_or_init(|| std::env::var("VICTORY_KEEP_SHOWN").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(1))
}

/// `VICTORY_KEEP_SHOWN=checked`: as 1, except that a slot written with a
/// texture of the same description placed elsewhere ([`Kin::Moved`]) goes on
/// showing the old one only where both memories begin and end with the same
/// bytes, i.e. the title moved the texture. Otherwise it shows the neutral
/// texture until the new one's upload has run.
///
/// Why: "the same kind elsewhere" also matches a streamer reusing a slot for
/// a different texture of the same size and format (e.g. an albedo where a
/// mask or another character's map was), which renders rainbow-noise texels on
/// the surface until the upload lands.
pub(super) fn keep_checked() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_KEEP_SHOWN").is_ok_and(|v| v.trim() == "checked"))
}

/// Since the start, under `VICTORY_KEEP_SHOWN=checked`: `[0]` moved slots
/// whose memories began and ended alike (kept), `[1]` moved slots whose
/// memories differed or were unreadable (shown neutral).
pub(super) static CHECKED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Whether `old` stays in a slot rewritten with `new` until `new`'s upload
/// runs ([`keep_shown`], [`keep_checked`]).
pub(super) fn kept_meanwhile(old: &View, new: &View) -> bool {
    match kin(old, new) {
        Kin::Same => true,
        Kin::Moved if keep_checked() => {
            let same = moved_whole(old, new);
            CHECKED[usize::from(!same)].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            same
        }
        kin => kin.kept(keep_shown()),
    }
}

/// Whether the memories of two placed texture views of one description begin
/// and end with the same bytes (4 KiB each end; title memory read as the
/// texture pass reads it). False where either cannot be read.
pub(super) fn moved_whole(old: &View, new: &View) -> bool {
    let (View::Placed(false, resource, from), View::Placed(false, _, to)) = (old, new) else {
        return false;
    };
    let at = |d: &[u32]| u64::from(d[10]) | u64::from(d[11]) << 32;
    let Some(bytes) = crate::resource::placed_bytes(resource) else {
        return false;
    };
    same_ends(at(from), at(to), bytes, |at, out| crate::host::read_into(at as *const u8, out))
}

/// Whether `[a, a + bytes)` and `[b, b + bytes)` hold the same first and last
/// 4 KiB (all of them under 8 KiB), read by `read` (false: unreadable).
pub(super) fn same_ends(a: u64, b: u64, bytes: u64, read: impl Fn(u64, &mut [u8]) -> bool) -> bool {
    const END: u64 = 4096;
    if a == 0 || b == 0 || bytes == 0 {
        return false;
    }
    let ends = if bytes <= 2 * END { vec![(0, bytes)] } else { vec![(0, END), (bytes - END, END)] };
    let (mut x, mut y) = (vec![0u8; END as usize * 2], vec![0u8; END as usize * 2]);
    ends.into_iter().all(|(offset, len)| {
        let len = len as usize;
        read(a + offset, &mut x[..len]) && read(b + offset, &mut y[..len]) && x[..len] == y[..len]
    })
}

/// Slots that showed a texture and were written with a view of another,
/// since the start, by [`Kin`] (moved, sized, other, none), and those of
/// them that kept what they showed.
pub(super) static REWRITTEN: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

pub(super) fn rewritten(kin: Kin, kept: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    let class = match kin {
        Kin::Moved | Kin::Same => 0,
        Kin::Sized => 1,
        Kin::Other => 2,
        Kin::None => 3,
    };
    REWRITTEN[class].fetch_add(1, Relaxed);
    REWRITTEN[4].fetch_add(u64::from(kept), Relaxed);
    let n: u64 = REWRITTEN[..4].iter().map(|n| n.load(Relaxed)).sum();
    if n.is_multiple_of(5000) {
        tracing::info!(
            "slots that showed a texture and were written with another, since the start: {} of the same kind elsewhere, {} of another size, {} others, {} of another dimension; {} of them kept what they showed meanwhile (VICTORY_KEEP_SHOWN); moved ones checked: {} with the same bytes kept, {} with other bytes shown neutral (VICTORY_KEEP_SHOWN=checked)",
            REWRITTEN[0].load(Relaxed),
            REWRITTEN[1].load(Relaxed),
            REWRITTEN[2].load(Relaxed),
            REWRITTEN[3].load(Relaxed),
            REWRITTEN[4].load(Relaxed),
            CHECKED[0].load(Relaxed),
            CHECKED[1].load(Relaxed)
        );
    }
}

/// Diagnostics: whether a texture that a slot showed until its new one came
/// holds the new one's bytes (the title moved it), by the bytes their host
/// copies were filled from: equal, different, not known.
#[cfg(feature = "diagnostics")]
pub(super) fn same_bytes(old: u64, new: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    static SEEN: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];
    let view = |key: u64| view_at(key as u32, (key >> 32) as u32);
    let (Some(old), Some(new)) = (view(old), view(new)) else {
        return;
    };
    let held = |view: &View| {
        let View::Placed(false, resource, desc) = view else {
            return None;
        };
        let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
        crate::resource::texture_held(crate::resource::texture_at_made(address, resource)?)
    };
    let class = match kin(&old, &new) {
        Kin::Moved => 0,
        Kin::Same | Kin::None => return,
        _ => 3,
    };
    let which = match (held(&old), held(&new)) {
        (Some(a), Some(b)) if a == b => 0,
        (Some(a), Some(b)) if a.0 == b.0 => 1,
        _ => 2,
    };
    SEEN[class + which].fetch_add(1, Relaxed);
    let n: u64 = SEEN.iter().map(|n| n.load(Relaxed)).sum();
    if n.is_multiple_of(1000) {
        let seen: Vec<u64> = SEEN.iter().map(|n| n.load(Relaxed)).collect();
        tracing::info!(
            "slots that went on showing another texture until the new one came, since the start: of one of the same kind elsewhere {} had the new one's bytes, {} others, {} not known; of others {}, {}, {}",
            seen[0], seen[1], seen[2], seen[3], seen[4], seen[5]
        );
    }
}

/// For `crate::popwatch`, since the start: slots made null as they were
/// written with another texture, such that kept the old one, slots given the
/// neutral texture, slots made null as their memory was another's.
#[cfg(feature = "diagnostics")]
pub(crate) fn pop_causes() -> [u64; 4] {
    use std::sync::atomic::Ordering::Relaxed;
    let all: u64 = REWRITTEN[..4].iter().map(|n| n.load(Relaxed)).sum();
    let kept = REWRITTEN[4].load(Relaxed);
    [all.saturating_sub(kept), kept, LATE[3].load(Relaxed), STALE[0].load(Relaxed)]
}

/// The records last seen of a heap, held ([`HostHeap::copied_begin`]).
pub(crate) struct Copied<'a> {
    pub(super) at: *mut u8,
    pub(super) len: usize,
    pub(super) step: usize,
    pub(super) _held: std::sync::MutexGuard<'a, Vec<u8>>,
}

// SAFETY: the bytes are reached through `changes` alone, whose callers take
// parts apart from one another; the guard stays with the thread that has it.
unsafe impl Sync for Copied<'_> {}

impl Copied<'_> {
    /// The slots of `records` (as the title has them now, from slot `first`
    /// on) that are not the ones last seen, which they are from here on.
    /// (`records`: as the caller read them, through the kernel, which fails on
    /// a page the title unmapped meanwhile where a read in place would fault:
    /// the title unmaps heap pages too.)
    ///
    /// # Safety
    /// No other call beside this one has any of these slots.
    pub(crate) unsafe fn changes(&self, first: u32, records: &[u8], out: &mut Vec<u32>) {
        let at = first as usize * self.step;
        let end = (at + records.len()).min(self.len);
        if at >= end {
            return;
        }
        // SAFETY: within the records held; the caller's slots alone.
        let last = unsafe { std::slice::from_raw_parts_mut(self.at.add(at), end - at) };
        changed_records(last, &records[..end - at], self.step, first, out);
    }

    /// As [`Copied::changes`] for the `count` records of title memory at
    /// `title` (slot `first` on), 32 bytes each, read where they are, each
    /// once ([`crate::safecopy::changed`]); `bits` is room. False when a page
    /// of them could not be read: those before it are done, the others
    /// stay as last seen.
    ///
    /// # Safety
    /// As [`Copied::changes`]; `title` is title memory (read by a copy that
    /// fails where a page is not there).
    pub(crate) unsafe fn changes_in_place(&self, first: u32, title: *const u8, count: usize, bits: &mut Vec<u64>, out: &mut Vec<u32>) -> bool {
        let at = first as usize * self.step;
        let count = count.min(self.len.saturating_sub(at) / 32);
        if self.step != 32 || count == 0 {
            return true;
        }
        bits.clear();
        bits.resize(count.div_ceil(64), 0);
        // SAFETY: within the records held; the caller's slots alone.
        let whole = unsafe { crate::safecopy::changed(title, self.at.add(at), count, bits) };
        for (n, &word) in bits.iter().enumerate() {
            let mut word = word;
            while word != 0 {
                out.push(first + (n * 64) as u32 + word.trailing_zeros());
                word &= word - 1;
            }
        }
        whole
    }

    /// The `count` records last seen from slot `first` on (fewer where the
    /// heap ends).
    ///
    /// # Safety
    /// As [`Copied::changes`]: no other call beside this one has any of
    /// these slots.
    pub(crate) unsafe fn seen(&self, first: u32, count: usize) -> &[u8] {
        let at = (first as usize * self.step).min(self.len);
        let len = (count * self.step).min(self.len - at);
        // SAFETY: within the records held; the caller's slots alone.
        unsafe { std::slice::from_raw_parts(self.at.add(at), len) }
    }
}

/// AVX2 4×32-byte (128B) SIMD scanner for 32-byte view descriptor records:
/// compares 4 records per iteration with `vpxor`/`vpor`/`vptest` and updates
/// only differing records from already-loaded `ymm` registers without `memcmp`
/// or `memcpy` call overhead.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn changed_records_32_avx2(last: &mut [u8], records: &[u8], first: u32, out: &mut Vec<u32>) {
    use std::arch::x86_64::*;

    let total = last.len().min(records.len()) / 32;
    let mut dst = last.as_mut_ptr();
    let mut src = records.as_ptr();
    let mut slot = 0usize;
    let vec_end = total & !3;

    while slot < vec_end {
        // SAFETY: `slot + 4 <= total`, so `[0..128)` is in-bounds of both `dst` and `src`.
        unsafe {
            let n0 = _mm256_loadu_si256(src.cast::<__m256i>());
            let n1 = _mm256_loadu_si256(src.add(32).cast::<__m256i>());
            let n2 = _mm256_loadu_si256(src.add(64).cast::<__m256i>());
            let n3 = _mm256_loadu_si256(src.add(96).cast::<__m256i>());
            let x0 = _mm256_xor_si256(n0, _mm256_loadu_si256(dst.cast::<__m256i>()));
            let x1 = _mm256_xor_si256(n1, _mm256_loadu_si256(dst.add(32).cast::<__m256i>()));
            let x2 = _mm256_xor_si256(n2, _mm256_loadu_si256(dst.add(64).cast::<__m256i>()));
            let x3 = _mm256_xor_si256(n3, _mm256_loadu_si256(dst.add(96).cast::<__m256i>()));
            let any = _mm256_or_si256(_mm256_or_si256(x0, x1), _mm256_or_si256(x2, x3));
            if _mm256_testz_si256(any, any) == 0 {
                if _mm256_testz_si256(x0, x0) == 0 {
                    _mm256_storeu_si256(dst.cast::<__m256i>(), n0);
                    out.push(first + slot as u32);
                }
                if _mm256_testz_si256(x1, x1) == 0 {
                    _mm256_storeu_si256(dst.add(32).cast::<__m256i>(), n1);
                    out.push(first + (slot + 1) as u32);
                }
                if _mm256_testz_si256(x2, x2) == 0 {
                    _mm256_storeu_si256(dst.add(64).cast::<__m256i>(), n2);
                    out.push(first + (slot + 2) as u32);
                }
                if _mm256_testz_si256(x3, x3) == 0 {
                    _mm256_storeu_si256(dst.add(96).cast::<__m256i>(), n3);
                    out.push(first + (slot + 3) as u32);
                }
            }
            dst = dst.add(128);
            src = src.add(128);
        }
        slot += 4;
    }

    while slot < total {
        // SAFETY: `slot < total`, so `[0..32)` is in-bounds of both `dst` and `src`.
        unsafe {
            let n = _mm256_loadu_si256(src.cast::<__m256i>());
            let x = _mm256_xor_si256(n, _mm256_loadu_si256(dst.cast::<__m256i>()));
            if _mm256_testz_si256(x, x) == 0 {
                _mm256_storeu_si256(dst.cast::<__m256i>(), n);
                out.push(first + slot as u32);
            }
            dst = dst.add(32);
            src = src.add(32);
        }
        slot += 1;
    }
}

/// The records (`step` bytes each, the first is slot `first`) that differ
/// between `last` and `records` (of one length) go into `out` and `last`.
/// Most of a changed page is as it was: 32-byte view records use an AVX2
/// 128-byte-at-a-time scan on x86-64, falling back to 16-record blocks.
pub(super) fn changed_records(last: &mut [u8], records: &[u8], step: usize, first: u32, out: &mut Vec<u32>) {
    #[cfg(target_arch = "x86_64")]
    if step == 32 && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: runtime `avx2` check succeeded.
        unsafe { changed_records_32_avx2(last, records, first, out) };
        return;
    }
    const AT_A_TIME: usize = 16;
    let block = AT_A_TIME * step;
    for (b, (old, new)) in last.chunks_mut(block).zip(records.chunks(block)).enumerate() {
        if old == new {
            continue;
        }
        for (n, (old, new)) in old.chunks_exact_mut(step).zip(new.chunks_exact(step)).enumerate() {
            if old != new {
                old.copy_from_slice(new);
                out.push(first + (b * AT_A_TIME + n) as u32);
            }
        }
    }
}

/// Whether both are shader views of one texture the title placed in
/// memory: the same address and the same resource description, whatever
/// part of it each shows.
pub(super) fn same_placed_texture(a: &View, b: &View) -> bool {
    match (a, b) {
        (View::Placed(false, resource, desc), View::Placed(false, other, other_desc)) => {
            // (Words 1 and 13 are the filler of the description's layout, not
            // part of what a texture is: `crate::resource::texture_at`.)
            let same = |from: usize, to: usize| resource[from..to] == other[from..to];
            resource[0] != 1 && resource[0] == other[0] && same(2, 13) && desc[10..12] == other_desc[10..12]
        }
        _ => false,
    }
}

/// A shader view of a texture the title placed in memory itself, as a view
/// of the resource made for that memory (on first use).
pub(crate) fn placed_texture(view: &View) -> Option<View> {
    const BUFFER: u32 = 1;
    let View::Placed(false, resource, desc) = view else {
        return None;
    };
    if resource[0] == BUFFER {
        return None;
    }
    let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
    let texture = crate::resource::texture_at(address, resource)?;
    crate::resource::want_level(texture, crate::resource::first_mip(desc));
    Some(View::Shader(texture as usize, desc[..10].try_into().ok()))
}

/// A null view of the kind `view` is, for a slot whose view the host
/// cannot make: unordered access (to a buffer or a 2D texture) or a shader
/// view. Writes to it are dropped, reads give zeros.
pub(super) fn null_for(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    if let Some(src) = cached_null_for(view) {
        // SAFETY: `at` is a slot of our heap and `src` is an immutable CPU null descriptor.
        unsafe {
            host.device
                .CopyDescriptorsSimple(1, at, src, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
        };
        return;
    }
    let is_buffer = |r: &usize| crate::resource::buffer_bytes(*r as crate::object::This).is_some();
    // Unordered views: whether a buffer, and the title's view dimension.
    let (buffer, dimension) = match view {
        View::Unordered(r, _, desc) => (
            is_buffer(r) || desc.is_some_and(|d| d[1] == 1),
            desc.map(|d| d[1]),
        ),
        View::Placed(true, resource, desc) => (resource[0] == 1, Some(desc[1])),
        // Shader views of buffers read nothing through a null buffer view:
        // a null 2D view where the shader expects a buffer is a mismatch
        // the hardware does not survive in general (GPU-based validation
        // reports it). Typed buffer SRVs get a typed null SRV; raw/structured
        // buffer SRVs get a raw (`R32_TYPELESS | RAW`) null SRV.
        View::Shader(r, desc) if is_buffer(r) || desc.is_some_and(|d| d[1] == 1) => {
            if matches!(view_elements(view), Some((0, false, f)) if f != 0 && f != 39) {
                return null_typed_buffer_view(at);
            }
            return null_buffer_view(at);
        }
        View::Placed(false, resource, _) if resource[0] == 1 => {
            if matches!(view_elements(view), Some((0, false, f)) if f != 0 && f != 39) {
                return null_typed_buffer_view(at);
            }
            return null_buffer_view(at);
        }
        // Textures: a null view of the title's dimension (1D, arrays, 3D,
        // cubes), not always 2D.
        View::Shader(_, Some(desc)) => return null_like(desc, at),
        View::Placed(false, _, desc) => {
            return null_like(desc[..10].try_into().unwrap_or(&[0; 10]), at);
        }
        View::Constant(..) => {
            if heap_cbv_as_raw() {
                return null_buffer_view(at);
            }
            let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC::default();
            // SAFETY: a slot of our heap; a zero location makes a null view.
            return unsafe { host.device.CreateConstantBufferView(Some(&desc), at) };
        }
        _ => return null_view(at),
    };
    let desc = if buffer {
        let typed = matches!(view_elements(view), Some((0, false, f)) if f != 0 && f != 39);
        if typed {
            D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_UINT,
                ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                ..Default::default()
            }
        } else {
            D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_UAV {
                        NumElements: 1,
                        Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                        ..Default::default()
                    },
                },
            }
        }
    } else {
        null_uav_desc(dimension)
    };
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device.CreateUnorderedAccessView(
            None::<&ID3D12Resource>,
            None::<&ID3D12Resource>,
            Some(&desc),
            at,
        )
    };
}

/// A null texture UAV of the title's view dimension (1D, 1D or 2D arrays,
/// 3D), 2D if it names none: a 2D null view where the shader writes a 3D
/// texture is a mismatch GPU-based validation reports (the world's wind
/// field, CS_CopyWindFieldBeforeUpdateWithSmooth, 2026-11-24).
pub(super) fn null_uav_desc(dimension: Option<u32>) -> D3D12_UNORDERED_ACCESS_VIEW_DESC {
    let mut desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R32_UINT,
        ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
        ..Default::default()
    };
    match dimension.map(|d| D3D12_UAV_DIMENSION(d as i32)) {
        Some(D3D12_UAV_DIMENSION_TEXTURE1D) => {
            desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE1D;
        }
        Some(D3D12_UAV_DIMENSION_TEXTURE1DARRAY) => {
            desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE1DARRAY;
            desc.Anonymous.Texture1DArray = D3D12_TEX1D_ARRAY_UAV {
                ArraySize: 1,
                ..Default::default()
            };
        }
        Some(D3D12_UAV_DIMENSION_TEXTURE2DARRAY) => {
            desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2DARRAY;
            desc.Anonymous.Texture2DArray = D3D12_TEX2D_ARRAY_UAV {
                ArraySize: 1,
                ..Default::default()
            };
        }
        Some(D3D12_UAV_DIMENSION_TEXTURE3D) => {
            desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE3D;
            desc.Anonymous.Texture3D = D3D12_TEX3D_UAV {
                WSize: u32::MAX,
                ..Default::default()
            };
        }
        _ => {}
    }
    desc
}

/// A typed buffer view that reads zeros (`R32_UINT`, non-raw, for typed buffer
/// SRVs that could not be materialized or are deferred).
pub(super) fn null_typed_buffer_view(at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_UINT,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV {
                NumElements: 1,
                ..Default::default()
            },
        },
    };
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe { host.device.CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), at) };
}

/// A buffer view that reads zeros (raw, as translated shaders mostly read
/// buffers).
pub(super) fn null_buffer_view(at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV {
                NumElements: 1,
                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                ..Default::default()
            },
        },
    };
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device
            .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), at)
    };
}

/// A texture view that reads zeros with the dimension (and mip and array
/// counts) of the title's description `words`; 2D if it names none.
pub(super) fn null_like(words: &[u32; 10], at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    const TEXTURES: std::ops::RangeInclusive<u32> = 2..=10;
    if !TEXTURES.contains(&words[1]) {
        return null_view(at);
    }
    let Some(host) = host() else { return };
    // One mip, one slice or cube, plane 0: fields a null view still checks.
    let mut w = [0u32; 10];
    w[1] = words[1];
    match words[1] {
        6 => {}
        7 => w[5] = 1,
        3 | 5 | 10 => (w[5], w[7]) = (1, 1),
        _ => w[5] = 1,
    }
    let mut desc = srv_desc(&w);
    desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device
            .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), at)
    };
}

/// Permanent 2-descriptor CPU-only heap holding one pre-created null Texture2D
/// SRV (slot 0) and one pre-created null raw buffer SRV (slot 1), so clearing
/// slots (`make_null`, `clear_twin`, `null_raw_at`) does a single
/// `CopyDescriptorsSimple` instead of calling `CreateShaderResourceView` + copy
/// thousands of times per frame.
/// Pre-created immutable CPU descriptors for every null view kind so
/// `make_null`, `clear_twin`, and `null_for` copy descriptors instead of
/// calling `CreateShaderResourceView` / `CreateUnorderedAccessView` thousands
/// of times per frame.
pub(super) struct NullViews {
    pub(super) _heap: ID3D12DescriptorHeap,
    pub(super) base: usize,
    pub(super) step: usize,
}

impl NullViews {
    pub(super) const TEX2D_SRV: usize = 0;
    pub(super) const BUFFER_SRV: usize = 1;
    pub(super) const TYPED_BUFFER_SRV: usize = 2;
    pub(super) const TEX_SRV_BASE: usize = 3; // dimensions 2..=10 (9 slots: 3..=11)
    pub(super) const CBV: usize = 12;
    pub(super) const RAW_BUFFER_UAV: usize = 13;
    pub(super) const TYPED_BUFFER_UAV: usize = 14;
    pub(super) const TEX1D_UAV: usize = 15;
    pub(super) const TEX1D_ARRAY_UAV: usize = 16;
    pub(super) const TEX2D_UAV: usize = 17;
    pub(super) const TEX2D_ARRAY_UAV: usize = 18;
    pub(super) const TEX3D_UAV: usize = 19;
    pub(super) const COUNT: u32 = 20;

    pub(super) fn handle(&self, slot: usize) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.base + slot * self.step }
    }
}

// SAFETY: non-shader-visible CPU descriptor heap read immutably after init.
unsafe impl Send for NullViews {}
// SAFETY: descriptors inside the CPU-only heap are never mutated after init.
unsafe impl Sync for NullViews {}

pub(super) fn cached_null_views() -> Option<&'static NullViews> {
    static CACHED: std::sync::OnceLock<Option<NullViews>> = std::sync::OnceLock::new();
    CACHED
        .get_or_init(|| {
            let host = host()?;
            let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
            // SAFETY: plain non-shader-visible CPU descriptor heap creation.
            let heap: ID3D12DescriptorHeap = unsafe {
                host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: kind,
                    NumDescriptors: NullViews::COUNT,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                    NodeMask: 0,
                })
            }
            .ok()?;
            // SAFETY: live heap.
            let (base, step) = unsafe {
                (
                    heap.GetCPUDescriptorHandleForHeapStart().ptr,
                    host.device.GetDescriptorHandleIncrementSize(kind) as usize,
                )
            };
            let at = |slot: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: base + slot * step };
            null_view(at(NullViews::TEX2D_SRV));
            null_buffer_view(at(NullViews::BUFFER_SRV));
            null_typed_buffer_view(at(NullViews::TYPED_BUFFER_SRV));
            for dim in 2u32..=10 {
                let mut w = [0u32; 10];
                w[1] = dim;
                null_like(&w, at(NullViews::TEX_SRV_BASE + (dim - 2) as usize));
            }
            let cbv = D3D12_CONSTANT_BUFFER_VIEW_DESC::default();
            let raw_buf_uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_UAV {
                        NumElements: 1,
                        Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                        ..Default::default()
                    },
                },
            };
            let typed_buf_uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_UINT,
                ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                ..Default::default()
            };
            let tex_uavs = [
                (NullViews::TEX1D_UAV, Some(D3D12_UAV_DIMENSION_TEXTURE1D.0 as u32)),
                (NullViews::TEX1D_ARRAY_UAV, Some(D3D12_UAV_DIMENSION_TEXTURE1DARRAY.0 as u32)),
                (NullViews::TEX2D_UAV, Some(D3D12_UAV_DIMENSION_TEXTURE2D.0 as u32)),
                (NullViews::TEX2D_ARRAY_UAV, Some(D3D12_UAV_DIMENSION_TEXTURE2DARRAY.0 as u32)),
                (NullViews::TEX3D_UAV, Some(D3D12_UAV_DIMENSION_TEXTURE3D.0 as u32)),
            ];
            // SAFETY: slots inside our CPU-only heap; null resource allowed with desc.
            unsafe {
                host.device.CreateConstantBufferView(Some(&cbv), at(NullViews::CBV));
                host.device.CreateUnorderedAccessView(
                    None::<&ID3D12Resource>,
                    None::<&ID3D12Resource>,
                    Some(&raw_buf_uav),
                    at(NullViews::RAW_BUFFER_UAV),
                );
                host.device.CreateUnorderedAccessView(
                    None::<&ID3D12Resource>,
                    None::<&ID3D12Resource>,
                    Some(&typed_buf_uav),
                    at(NullViews::TYPED_BUFFER_UAV),
                );
                for (slot, dim) in tex_uavs {
                    let uav = null_uav_desc(dim);
                    host.device.CreateUnorderedAccessView(
                        None::<&ID3D12Resource>,
                        None::<&ID3D12Resource>,
                        Some(&uav),
                        at(slot),
                    );
                }
            }
            Some(NullViews { _heap: heap, base, step })
        })
        .as_ref()
}

pub(super) fn cached_null_view() -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
    cached_null_views().map(|n| n.handle(NullViews::TEX2D_SRV))
}

pub(super) fn cached_null_buffer_view() -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
    cached_null_views().map(|n| n.handle(NullViews::BUFFER_SRV))
}

/// Returns a pre-created immutable CPU null descriptor matching [`null_for`].
pub(super) fn cached_null_for(view: &View) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
    let nulls = cached_null_views()?;
    let is_buffer = |r: &usize| crate::resource::buffer_bytes(*r as crate::object::This).is_some();
    let is_typed = || matches!(view_elements(view), Some((0, false, f)) if f != 0 && f != 39);
    let slot = match view {
        View::Unordered(r, _, desc) => {
            if is_buffer(r) || desc.is_some_and(|d| d[1] == 1) {
                if is_typed() { NullViews::TYPED_BUFFER_UAV } else { NullViews::RAW_BUFFER_UAV }
            } else {
                match desc.map(|d| D3D12_UAV_DIMENSION(d[1] as i32)) {
                    Some(D3D12_UAV_DIMENSION_TEXTURE1D) => NullViews::TEX1D_UAV,
                    Some(D3D12_UAV_DIMENSION_TEXTURE1DARRAY) => NullViews::TEX1D_ARRAY_UAV,
                    Some(D3D12_UAV_DIMENSION_TEXTURE2DARRAY) => NullViews::TEX2D_ARRAY_UAV,
                    Some(D3D12_UAV_DIMENSION_TEXTURE3D) => NullViews::TEX3D_UAV,
                    _ => NullViews::TEX2D_UAV,
                }
            }
        }
        View::Placed(true, resource, desc) => {
            if resource[0] == 1 {
                if is_typed() { NullViews::TYPED_BUFFER_UAV } else { NullViews::RAW_BUFFER_UAV }
            } else {
                match D3D12_UAV_DIMENSION(desc[1] as i32) {
                    D3D12_UAV_DIMENSION_TEXTURE1D => NullViews::TEX1D_UAV,
                    D3D12_UAV_DIMENSION_TEXTURE1DARRAY => NullViews::TEX1D_ARRAY_UAV,
                    D3D12_UAV_DIMENSION_TEXTURE2DARRAY => NullViews::TEX2D_ARRAY_UAV,
                    D3D12_UAV_DIMENSION_TEXTURE3D => NullViews::TEX3D_UAV,
                    _ => NullViews::TEX2D_UAV,
                }
            }
        }
        View::Shader(r, desc) if is_buffer(r) || desc.is_some_and(|d| d[1] == 1) => {
            if is_typed() { NullViews::TYPED_BUFFER_SRV } else { NullViews::BUFFER_SRV }
        }
        View::Placed(false, resource, _) if resource[0] == 1 => {
            if is_typed() { NullViews::TYPED_BUFFER_SRV } else { NullViews::BUFFER_SRV }
        }
        View::Shader(_, Some(desc)) => {
            if (2..=10).contains(&desc[1]) {
                NullViews::TEX_SRV_BASE + (desc[1] - 2) as usize
            } else {
                NullViews::TEX2D_SRV
            }
        }
        View::Placed(false, _, desc) => {
            if (2..=10).contains(&desc[1]) {
                NullViews::TEX_SRV_BASE + (desc[1] - 2) as usize
            } else {
                NullViews::TEX2D_SRV
            }
        }
        View::Constant(..) => {
            if heap_cbv_as_raw() {
                NullViews::BUFFER_SRV
            } else {
                NullViews::CBV
            }
        }
        _ => NullViews::TEX2D_SRV,
    };
    Some(nulls.handle(slot))
}

/// A view that reads zeros, for slots whose view the host cannot make.
/// shortcut: slots with no view at all (kind unknown) get this null 2D
/// view; null buffer views there did not stop the world's low-address
/// page faults (2026-11-24, run w10), so they are not the cause.
pub(super) fn null_view(at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV {
                MipLevels: 1,
                ..Default::default()
            },
        },
    };
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device
            .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), at)
    };
}

