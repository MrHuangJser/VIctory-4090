//! Fault-tolerant title-memory copy/read/write primitives extracted from `host.rs`.
//!
//! Handles sparse/unmapped console memory pages, write-combined (WC) copies,
//! and concurrent page-guard/remap races behind a compact `pub(crate)` interface.

/// Copies title memory at submission. The ranges were checked against their
/// resources when recorded, but the title may since have unmapped pages of
/// them (tiled memory, page mappings), which read as zeros here; a title
/// destination (`title_dst`) that is not all mapped is left alone.
///
/// The source is read through the kernel (`ReadProcessMemory`), which
/// reports an unmapped page instead of faulting. Asking `VirtualQuery` first
/// cost about 2 ms per copy in the title's big pools (it walks the page
/// tables to the region's end), which made copies run at 100-200 MB/s.
pub(crate) fn copy_mapped(dst: *mut u8, src: *const u8, len: usize, title_dst: bool) {
    let _ = copy_mapped_whole(dst, src, len, title_dst);
}

/// Like [`copy_mapped`], returning `true` when the fast whole-range copy
/// succeeded (`len == 0` or every byte was copied without falling back to
/// sparse/piecewise handling).
pub(crate) fn copy_mapped_whole(dst: *mut u8, src: *const u8, len: usize, title_dst: bool) -> bool {
    #[cfg(feature = "diagnostics")]
    match crate::copystat::mode() {
        1 => {
            // SAFETY: timing only: the caller vouches for the source.
            unsafe { std::ptr::copy(src, dst, len) };
            return true;
        }
        2 => return false,
        _ => {}
    }
    if len == 0 {
        return true;
    }
    if title_dst {
        // The kernel writes the destination: it must not be guarded, and it
        // must be a mapping of the host's.
        crate::watch::materialize(dst as usize, len);
        crate::watch::writing(dst as usize, len);
    }
    #[cfg(feature = "diagnostics")]
    let moved = std::time::Instant::now();
    // Only title destinations retry across runtime remappings; avoid a SeqCst
    // load on the ~13,000 host-destination fills/refreshes per frame.
    let whole = if title_dst {
        let since = crate::watch::changes();
        read(src, dst, len) || crate::watch::again_after_change(since, || read(src, dst, len))
    } else {
        read(src, dst, len)
    };
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::MoveUs, moved.elapsed().as_micros() as u64);
    if whole {
        return true;
    }
    // The copy failed: a source page is not there, or the destination is
    // not all mapped. Then the destination stays as it is (the kernel may
    // have written its first pages).
    if title_dst && !crate::texture::committed(dst, len) {
        crate::watch::lost("a copy of the title's", dst as usize, len);
        return false;
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::Fallbacks, 1);
    #[cfg(feature = "diagnostics")]
    let sparse = std::time::Instant::now();
    if !title_dst && len >= 64 << 10 {
        read_sparse(src, dst, len);
    } else {
        read_pieces(src, dst, len);
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::SparseUs, sparse.elapsed().as_micros() as u64);
    false
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WcMode {
    Plain,
    Wc,
    WcNoFence,
}

/// Like [`copy_mapped`] for host destinations in write-combined memory
/// (`D3D12_HEAP_TYPE_GPU_UPLOAD` Resizable BAR): streams title memory with
/// fault-safe AVX2 non-temporal stores (`vmovntdq` + `sfence`), falling back
/// to [`read_sparse`] / [`read_pieces`] on unmapped source holes.
pub(crate) fn copy_mapped_wc(dst: *mut u8, src: *const u8, len: usize) {
    copy_mapped_wc_mode(dst, src, len, WcMode::Wc);
}

/// Like [`copy_mapped_wc`], omitting the per-slice `sfence` so callers copying
/// multiple slices into write-combined BAR memory can flush once with
/// `_mm_sfence()` at the end of their batch before publishing/submitting.
pub(crate) fn copy_mapped_wc_nofence(dst: *mut u8, src: *const u8, len: usize) {
    copy_mapped_wc_mode(dst, src, len, WcMode::WcNoFence);
}

fn copy_mapped_wc_mode(dst: *mut u8, src: *const u8, len: usize, mode: WcMode) {
    #[cfg(feature = "diagnostics")]
    match crate::copystat::mode() {
        1 => {
            // SAFETY: timing only: the caller vouches for the source.
            unsafe { std::ptr::copy(src, dst, len) };
            return;
        }
        2 => return,
        _ => {}
    }
    if len == 0 {
        return;
    }
    #[cfg(feature = "diagnostics")]
    let moved = std::time::Instant::now();
    let whole = read_with_mode(src, dst, len, mode);
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::MoveUs, moved.elapsed().as_micros() as u64);
    if whole {
        return;
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::Fallbacks, 1);
    #[cfg(feature = "diagnostics")]
    let sparse = std::time::Instant::now();
    if len >= 64 << 10 {
        read_sparse_mode(src, dst, len, mode);
    } else {
        read_pieces(src, dst, len);
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::SparseUs, sparse.elapsed().as_micros() as u64);
}

/// After a failed bulk read into host memory, skip contiguous holes. Never
/// cache the query across copies: the title may remap the same address.
pub(super) fn read_sparse(src: *const u8, dst: *mut u8, len: usize) {
    read_sparse_mode(src, dst, len, WcMode::Plain);
}

fn read_sparse_mode(src: *const u8, dst: *mut u8, len: usize, mode: WcMode) {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_NOACCESS, VirtualQuery,
    };
    let wc = mode != WcMode::Plain;
    let mut offset = 0;
    while offset < len {
        let at = src.wrapping_add(offset);
        let to = dst.wrapping_add(offset);
        let remaining = len - offset;
        // A view in the runtime's books alone (`VICTORY_SOFT_VIEWS`) is a
        // placeholder to the host, which would have it read as zeros: its
        // bytes come from the pages, and the host is asked only about what
        // lies before the next such view.
        let mut plain = remaining;
        if let Some(soft) = crate::watch::soft() {
            let read_soft = if wc { soft.read_wc } else { soft.read };
            let (from_pages, n) = read_soft(at as usize, to, remaining);
            if from_pages && n != 0 {
                offset += n;
                continue;
            }
            if n != 0 {
                plain = n;
            }
        }
        // SAFETY: the query inspects an address and fills a local structure.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let size = unsafe { VirtualQuery(at.cast(), &mut info, size_of_val(&info)) };
        let n = (info.BaseAddress as usize).saturating_add(info.RegionSize)
            .saturating_sub(at as usize).min(plain);
        if size != size_of_val(&info) || n == 0 {
            read_pieces(at, to, remaining);
            break;
        }
        if info.State != MEM_COMMIT || info.Protect == PAGE_NOACCESS {
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::Unmapped, n as u64);
            // SAFETY: this path is only used with a writable host destination.
            unsafe { to.write_bytes(0, n) };
        } else if !read_with_mode(at, to, n, if wc && n >= 4096 { mode } else { WcMode::Plain }) {
            // A mapping may change between query and read.
            read_pieces(at, to, n);
        }
        offset += n;
    }
}

pub(super) fn read_pieces(src: *const u8, dst: *mut u8, len: usize) {
    // Something is unmapped: page by page (64 KiB, then 4 KiB in a piece
    // that fails), zeros for what cannot be read.
    for_pieces(src as usize, len, 64 << 10, |at, n| {
        let to = dst.wrapping_add(at - src as usize);
        if !read(at as *const u8, to, n) {
            for_pieces(at, n, 4 << 10, |at, n| {
                let to = dst.wrapping_add(at - src as usize);
                if !read(at as *const u8, to, n) {
                    #[cfg(feature = "diagnostics")]
                    crate::copystat::add(crate::copystat::C::Unmapped, n as u64);
                    zero(to, n);
                }
            });
        }
    });
}

/// Zeros at `to`, in one 4 KiB page or two. It may be title memory (the
/// destination of a title's copy), which can go between the question whether
/// it is there and this.
pub(super) fn zero(to: *mut u8, n: usize) {
    static ZEROS: [u8; 4096] = [0; 4096];
    if n <= ZEROS.len() && crate::safecopy::on() {
        // SAFETY: a destination that is not there fails the copy.
        if !unsafe { crate::safecopy::copy(to, ZEROS.as_ptr(), n) } {
            crate::watch::lost("zeros", to as usize, n);
        }
        return;
    }
    // SAFETY: inside the destination, which is mapped.
    unsafe { to.write_bytes(0, n) };
}

/// Reads title memory at `src` into `dst`; false if a page of it is not
/// readable.
pub(crate) fn read_into(src: *const u8, dst: &mut [u8]) -> bool {
    read(src, dst.as_mut_ptr(), dst.len())
}

/// Reads what is there of the `dst.len()` bytes of title memory at `src`,
/// zeros for the rest; returns how many bytes were there. Safe while the
/// runtime remaps title memory (the kernel, or a copy that takes the fault,
/// reads). What the runtime's record says is mapped is read in one go each,
/// and by pieces where that fails; memory it has no record of by pieces.
pub(crate) fn read_there(src: *const u8, dst: &mut [u8]) -> usize {
    dst.fill(0);
    let (start, len) = (src as usize, dst.len());
    let mut got = 0;
    let mut runs = crate::inplace::shown_runs(start, len);
    if runs.is_empty() {
        runs.push((start, len));
    }
    for (at, n) in runs {
        let piece = &mut dst[at - start..at - start + n];
        if read_into(at as *const u8, piece) {
            got += n;
            continue;
        }
        // (What failed may have written its first pages.)
        piece.fill(0);
        for_pieces(at, n, 64 << 10, |from, n| {
            let piece = &mut dst[from - start..from - start + n];
            if read_into(from as *const u8, piece) {
                got += n;
                return;
            }
            piece.fill(0);
            for_pieces(from, n, 4 << 10, |from, n| {
                let piece = &mut dst[from - start..from - start + n];
                if read_into(from as *const u8, piece) {
                    got += n;
                } else {
                    piece.fill(0);
                }
            });
        });
    }
    got
}

/// Copies `len` bytes from `src` to `dst` unless a source page is not
/// readable.
pub(crate) fn read(src: *const u8, dst: *mut u8, len: usize) -> bool {
    read_with_mode(src, dst, len, WcMode::Plain)
}

fn read_with_mode(src: *const u8, dst: *mut u8, len: usize, mode: WcMode) -> bool {
    // Views the runtime keeps in its books alone (`VICTORY_SOFT_VIEWS`) are
    // read from their pages, and stay as they are: no view of the host's is
    // made for our reading. What lies between them is read as before.
    let wc = mode != WcMode::Plain;
    let read_host = |at: *const u8, to: *mut u8, n: usize| match mode {
        WcMode::Plain => read_plain(at, to, n),
        WcMode::Wc => read_plain_wc(at, to, n),
        WcMode::WcNoFence => read_plain_wc_nofence(at, to, n),
    };
    if let Some(soft) = crate::watch::soft() {
        let read_soft = if wc { soft.read_wc } else { soft.read };
        let mut done = 0;
        while done < len {
            let (at, to) = (src.wrapping_add(done), dst.wrapping_add(done));
            let (mut from_pages, mut n) = read_soft(at as usize, to, len - done);
            if !from_pages && n != 0 && !read_host(at, to, n) {
                // (Mapped so between the question and the read: once more.)
                (from_pages, n) = read_soft(at as usize, to, len - done);
                if !from_pages {
                    return false;
                }
            }
            if n == 0 {
                return false;
            }
            done += n;
        }
        return true;
    }
    // (The kernel's read does not fault into the handler that makes lazily
    // mapped title memory real.)
    crate::watch::materialize(src as usize, len);
    read_host(src, dst, len)
}

/// [`read`] of memory the host has mapped, or has not.
pub(crate) fn read_plain(src: *const u8, dst: *mut u8, len: usize) -> bool {
    let _ = crate::safecopy::on();
    // SAFETY: the destination is mapped writable memory of `len` bytes;
    // a source page that is not there fails the copy.
    unsafe { crate::safecopy::copy(dst, src, len) }
}

/// [`read_plain`] using fault-safe AVX2 streaming stores into write-combined BAR.
pub(super) fn read_plain_wc(src: *const u8, dst: *mut u8, len: usize) -> bool {
    let _ = crate::safecopy::on();
    // SAFETY: the destination is mapped writable memory of `len` bytes;
    // a source page that is not there fails the copy.
    unsafe { crate::safecopy::copy_wc(dst, src, len) }
}

/// [`read_plain_wc`] without trailing `sfence` (caller flushes batch via `_mm_sfence()`).
fn read_plain_wc_nofence(src: *const u8, dst: *mut u8, len: usize) -> bool {
    let _ = crate::safecopy::on();
    // SAFETY: the destination is mapped writable memory of `len` bytes;
    // a source page that is not there fails the copy.
    unsafe { crate::safecopy::copy_wc_nofence(dst, src, len) }
}

/// Copies host memory into title memory after a submission (what shaders
/// wrote), leaving pages that are not mapped alone.
pub(crate) fn write_mapped(dst: *mut u8, src: *const u8, len: usize) {
    crate::watch::materialize(dst as usize, len);
    let _ = crate::safecopy::on();
    let since = crate::watch::changes();
    let write = |at: usize, n: usize| {
        let from = src.wrapping_add(at - dst as usize);
        // SAFETY: the source is ours; a destination page that is not
        // there, or not writable, fails the copy.
        unsafe { crate::safecopy::copy(at as *mut u8, from, n) }
    };
    if len == 0 || write(dst as usize, len) {
        return;
    }
    for_pieces(dst as usize, len, 64 << 10, |at, n| {
        if !write(at, n) {
            for_pieces(at, n, 4 << 10, |at, n| {
                if write(at, n) {
                    return;
                }
                // A destination block may have been re-guarded or remapped concurrently.
                crate::watch::writing(at, n);
                if !write(at, n) && !crate::watch::again_after_change(since, || write(at, n)) {
                    crate::watch::lost("a host copy's bytes", at, n);
                }
            });
        }
    });
}

/// Calls `f` with the pieces of `[start, start + len)` cut at multiples of
/// `step`.
pub(super) fn for_pieces(start: usize, len: usize, step: usize, mut f: impl FnMut(usize, usize)) {
    let end = start + len;
    let mut at = start;
    while at < end {
        let next = ((at / step + 1) * step).min(end);
        f(at, next - at);
        at = next;
    }
}

