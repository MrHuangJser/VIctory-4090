//! Host-side buffer, indirect-budget slab, and upload/scratch spare pools
//! extracted from `host.rs` to keep memory pooling and pressure trimming
//! self-contained behind a narrow `pub(super)` / `pub(crate)` interface.

use crate::sync_util::lock_recover;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::{
    ALIVE, Host, LISTS, allocator_trim, dred_any, host, now_ms, retire, uav_pool,
};

// Indirect budgets packed: memory stack by skornuta (skornuta/victory-memory-stack 57fb136,
// GPL-3.0), patch 23.

/// Whether host lists' indirect-work budgets in memory the CPU maps share
/// buffers (`VICTORY_BUDGET_PACK=1`; off by default). Those words are 256
/// bytes, and each list made a shared buffer of its own for them: a
/// committed buffer takes 64 KiB, and 602 of them held 37 MB in the first
/// area upstream. With the switch a list's mapped budget is a 256-byte slot
/// of a 64 KiB buffer of [`BUDGET_SLABS`], zeroed when taken, given back
/// behind the submissions running when its list goes ([`retire`]).
///
/// Only the mapped words are packed. Shaders reach them through their
/// address (a root view: no barrier names the buffer), and with the card's
/// copy ([`card_budget`], on by default) the list only copies its notes
/// into them at its end, with the buffer promoted from common as every
/// buffer is, never moved between states by a barrier of ours. The card's
/// copy is moved between states by the list's own barriers, so it stays a
/// buffer of its own: other lists sharing it would see those barriers.
pub(super) fn budget_pack() -> bool {
    crate::prod_default!("VICTORY_BUDGET_PACK")
}

/// The bytes of one budget, and of one buffer of [`BUDGET_SLABS`].
pub(super) const BUDGET_SLOT: u64 = 256;
pub(super) const BUDGET_SLAB: u64 = 64 << 10;

/// The packed budgets' buffers (buffer, mapping), and the free slots
/// (buffer by its place, offset), taken from the end.
#[allow(clippy::type_complexity)]
pub(super) static BUDGET_SLABS: Mutex<(Vec<(ID3D12Resource, usize)>, Vec<(usize, u64)>)> = Mutex::new((Vec::new(), Vec::new()));

/// A host list's indirect-work budget in memory the CPU maps: a buffer of
/// its own (as without [`budget_pack`]), or a slot of a shared one.
pub(super) enum Budget {
    Own(ID3D12Resource, usize),
    Packed(BudgetSlot),
}

/// A slot of [`BUDGET_SLABS`]: its buffer (held, for the copy of the
/// card's notes into it), where in it, and the slot's mapped address. Given
/// back when dropped, behind the submissions running then.
pub(super) struct BudgetSlot {
    pub(super) buffer: ID3D12Resource,
    pub(super) slab: usize,
    pub(super) offset: u64,
    pub(super) data: usize,
}

/// Gives a slot back when dropped ([`retire`] drops it once the
/// submissions running at its list's end have finished).
pub(super) struct BudgetFree(usize, u64);

impl Drop for BudgetFree {
    fn drop(&mut self) {
        lock_recover(&BUDGET_SLABS).1.push((self.0, self.1));
    }
}

impl Drop for BudgetSlot {
    fn drop(&mut self) {
        retire(BudgetFree(self.slab, self.offset));
    }
}

impl Budget {
    pub(super) fn new() -> Option<Budget> {
        if !budget_pack() {
            let (b, d) = host()?.shared_buffer(BUDGET_SLOT)?;
            return Some(Budget::Own(b, d as usize));
        }
        let mut slabs = lock_recover(&BUDGET_SLABS);
        if slabs.1.is_empty() {
            let (buffer, data) = host()?.shared_buffer(BUDGET_SLAB)?;
            name(&buffer, || "indirect budgets".into());
            let at = slabs.0.len();
            slabs.0.push((buffer, data as usize));
            // Taken from the end: the buffer's first slot first.
            slabs.1.extend((0..BUDGET_SLAB / BUDGET_SLOT).rev().map(|k| (at, k * BUDGET_SLOT)));
        }
        let (slab, offset) = slabs.1.pop()?;
        let (buffer, data) = &slabs.0[slab];
        let (buffer, data) = (buffer.clone(), data + offset as usize);
        drop(slabs);
        // A slot given back holds its last list's words: zeroed, as a new
        // buffer is.
        // SAFETY: the slot's 256 mapped bytes, ours alone now (its last
        // list's submissions have run).
        unsafe { std::ptr::write_bytes(data as *mut u8, 0, BUDGET_SLOT as usize) };
        Some(Budget::Packed(BudgetSlot { buffer, slab, offset, data }))
    }

    /// The mapped address of the budget's first word.
    pub(super) fn data(&self) -> usize {
        match self {
            Budget::Own(_, data) => *data,
            Budget::Packed(slot) => slot.data,
        }
    }

    /// The buffer that holds the budget, and where in it.
    pub(super) fn place(&self) -> (&ID3D12Resource, u64) {
        match self {
            Budget::Own(buffer, _) => (buffer, 0),
            Budget::Packed(slot) => (&slot.buffer, slot.offset),
        }
    }
}

/// What a list leaves out when it closes (`VICTORY_CLOSE_LEAN`): `notes` 1,
/// the copy of the clamp's notes out of the card's budget and the barriers
/// around it (the notes only feed the log: largest mesh group count,
/// records refused); any other value but `0`, 2, also the moves of the
/// list's indirect scratch buffers back to common. Each of these buffers
/// is the list's own and decays to common when the submission finishes,
/// as every buffer does, so the next recording finds it there anyway.
pub(super) fn close_lean() -> u8 {
    static LEAN: OnceLock<u8> = OnceLock::new();
    *LEAN.get_or_init(|| match std::env::var("VICTORY_CLOSE_LEAN").as_deref() {
        Ok("0") => 0,
        Ok("notes") => 1,
        Err(_) if cfg!(test) => 0,
        _ => 2,
    })
}

/// Whether each list of a submission runs and is timed on its own, slow
/// ones logged with their commands and every command's time summed by
/// pipeline (`VICTORY_GPU_TIMING`, diagnostics builds).
#[cfg(feature = "diagnostics")]
pub(super) fn timing() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_GPU_TIMING"))
}

/// Whether every noted command is timed on the card with the submissions
/// left as they are, summed by pipeline for the five-second report
/// (`VICTORY_GPU_TIMES`, diagnostics builds). `VICTORY_GPU_TIMING` reads
/// about ten times the real frame, as the card stands between its lists.
#[cfg(feature = "diagnostics")]
pub(super) fn gpu_times() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_GPU_TIMES"))
}

/// Names a host object for the device-removed report, which names the
/// allocations a page fault hit (only with device-removed data on), or for
/// the frame recorder (`VICTORY_RECORD`).
pub(crate) fn name(object: &impl Interface, text: impl FnOnce() -> String) {
    #[cfg(feature = "diagnostics")]
    if crate::book::on()
        && let Ok(resource) = object.cast::<ID3D12Resource>()
    {
        let text = text();
        crate::book::made(&resource, || text.clone());
        return name_it(object, || text);
    }
    name_it(object, text);
}

pub(super) fn name_it(object: &impl Interface, text: impl FnOnce() -> String) {
    #[cfg(feature = "diagnostics")]
    if crate::replay::record::on() {
        let text = text();
        crate::replay::record::name(object, &text);
        if dred_any()
            && let Ok(object) = object.cast::<ID3D12Object>()
        {
            // SAFETY: a plain call on a live object.
            let _ = unsafe { object.SetName(&windows::core::HSTRING::from(text)) };
        }
        return;
    }
    if dred_any()
        && let Ok(object) = object.cast::<ID3D12Object>()
    {
        // SAFETY: a plain call on a live object.
        let _ = unsafe { object.SetName(&windows::core::HSTRING::from(text())) };
    }
}

/// One in [`ALIVE`]`[0]` while it lives (a host list), and one in
/// [`LISTS`]`[3]` until it is first reset.
pub(super) struct Counted {
    /// Not reset since it was made.
    pub(super) fresh: std::sync::atomic::AtomicBool,
}

impl Counted {
    pub(super) fn new() -> Counted {
        ALIVE[0].fetch_add(1, Ordering::Relaxed);
        LISTS[3].fetch_add(1, Ordering::Relaxed);
        Counted {
            fresh: std::sync::atomic::AtomicBool::new(true),
        }
    }

    /// The list is reset: it is in use.
    pub(super) fn used(&self) {
        if self.fresh.swap(false, Ordering::Relaxed) {
            LISTS[3].fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        ALIVE[0].fetch_sub(1, Ordering::Relaxed);
        self.used();
    }
}

/// A chunk of scratch/upload memory for lists: the buffer, its mapping, its
/// cached GPU virtual address, and whether it uses CPU write-back (`L0`) memory.
pub(super) struct Chunk {
    pub(super) buffer: ID3D12Resource,
    pub(super) data: usize,
    pub(super) gpu: u64,
    pub(super) wb: bool,
}

// SAFETY: a D3D12 resource (free-threaded) and its persistent mapping,
// written only by the list that holds the chunk.
unsafe impl Send for Chunk {}

/// Scratch chunks handed out front to back: the chunks (each with its
/// bytes), the one in use, the bytes used in it, and whether the chunks lie
/// in [`Host::shared_buffer`] memory instead of upload memory.
#[derive(Default)]
pub(super) struct Scratch {
    pub(super) chunks: Vec<(Chunk, u64)>,
    pub(super) current: usize,
    pub(super) used: u64,
    pub(super) shared: bool,
}

impl Scratch {
    pub(super) fn shared() -> Self {
        Scratch {
            chunks: Vec::new(),
            current: 0,
            used: 0,
            shared: true,
        }
    }
}

// SAFETY: the chunk pointers are persistent mappings of D3D12 buffers.
unsafe impl Send for Scratch {}

impl Drop for Scratch {
    fn drop(&mut self) {
        give_chunks_to(std::mem::take(&mut self.chunks), self.shared);
    }
}

pub(super) const SCRATCH_CHUNK: u64 = 4 << 20;
/// A list's first chunk when the chunks are shared ([`scratch_pool`]): most
/// lists put a few constants or a rectangle's corners there, and every
/// list that did took 4 MiB of the PC's memory for it.
pub(super) const SCRATCH_FIRST: u64 = 256 << 10;
/// The most bytes of chunks kept while no list holds them.
pub(super) const SPARE_MOST: u64 = 128 << 20;
/// The few bytes of chunks kept even when the PC's memory is short
/// ([`spare_trim_to`]).
pub(super) const SPARE_FLOOR: u64 = 16 << 20;
/// The same when host RAM is not limited.
pub(super) const SPARE_KEPT: u64 = 1 << 30;

/// Things of some sizes that nothing holds now, kept for whoever next asks
/// for one of the same size.
pub(super) struct Spare<T> {
    pub(super) kept: Vec<(T, u64)>,
    pub(super) bytes: u64,
    /// The fewest bytes kept since the last [`Spare::trim`]: kept all that
    /// while and never asked for (memory stack by skornuta,
    /// skornuta/victory-memory-stack 57fb136, GPL-3.0).
    pub(super) low: u64,
}

impl<T> Spare<T> {
    pub(super) const fn new() -> Self {
        Spare { kept: Vec::new(), bytes: 0, low: 0 }
    }

    /// A kept thing of `size` bytes, the one given last.
    pub(super) fn take(&mut self, size: u64) -> Option<T> {
        self.take_if(size, |_| true)
    }

    /// A kept thing of `size` bytes matching `pred`, the one given last.
    pub(super) fn take_if(&mut self, size: u64, pred: impl Fn(&T) -> bool) -> Option<T> {
        let at = self.kept.iter().rposition(|(t, s)| *s == size && pred(t))?;
        self.bytes -= size;
        self.low = self.low.min(self.bytes);
        Some(self.kept.remove(at).0)
    }

    /// With [`allocator_trim`]: takes out the oldest things kept, up to the
    /// fewest bytes kept since the last trim (none of those was asked for in
    /// all that time), to be freed. The first trim knows no window yet and
    /// takes nothing.
    pub(super) fn trim(&mut self) -> Vec<(T, u64)> {
        self.trim_above(0)
    }

    /// As [`Spare::trim`], keeping at least `floor` bytes warm.
    pub(super) fn trim_above(&mut self, floor: u64) -> Vec<(T, u64)> {
        let mut out = Vec::new();
        let mut left = self.low.saturating_sub(floor);
        while let Some(at) = self.kept.iter().position(|(_, s)| *s <= left) {
            let (thing, size) = self.kept.remove(at);
            left -= size;
            self.bytes -= size;
            out.push((thing, size));
        }
        self.low = self.bytes;
        out
    }

    /// Release the oldest prefix down to the pressure limit. Preserve the
    /// most recently returned chunks and their order for exact-size reuse.
    pub(super) fn trim_to(&mut self, most: u64) -> Vec<(T, u64)> {
        if self.bytes <= most { return Vec::new(); }
        if most == 0 {
            self.bytes = 0;
            self.low = 0;
            return std::mem::take(&mut self.kept);
        }
        let mut count = 0;
        for (_, size) in &self.kept {
            self.bytes -= size;
            count += 1;
            if self.bytes <= most { break; }
        }
        self.low = self.low.min(self.bytes);
        self.kept.drain(..count).collect()
    }

    /// Keeps `thing` (`size` bytes) unless that takes the kept bytes past
    /// `most`: then it comes back.
    pub(super) fn give(&mut self, thing: T, size: u64, most: u64) -> Option<T> {
        if self.bytes + size > most {
            return Some(thing);
        }
        self.bytes += size;
        self.kept.push((thing, size));
        None
    }
}

/// Whether [`HostList::fill_scratch`] uses shared memory so [`card_steps`]
/// can fill root constant buffers on the card (`VICTORY_SCRATCH_SHARED=0`:
/// upload memory, as before).
pub(super) fn scratch_shared() -> bool {
    crate::toggled!("VICTORY_SCRATCH_SHARED")
}

/// Scratch chunks no list holds: upload memory, then shared memory.
pub(super) static SPARE: Mutex<Spare<Chunk>> = Mutex::new(Spare::new());
pub(super) static SPARE_SHARED: Mutex<Spare<Chunk>> = Mutex::new(Spare::new());

/// Whether pooled [`HostList`] scratch chunks (`<= SCRATCH_CHUNK`) use CPU
/// write-back (`L0`) memory: on by default on discrete NVIDIA adapters, or set
/// via `VICTORY_SCRATCH_WB=1`/`0`.
pub(super) fn scratch_wb(host: &Host) -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var_os("VICTORY_SCRATCH_WB") {
        Some(v) if v == "0" => false,
        Some(_) => true,
        None => host.discrete_nvidia(),
    })
}

/// Picks a kept chunk of `size` bytes from `spare`: write-combined callers
/// (`wb == false`) only take write-combined chunks; write-back callers prefer
/// write-back chunks and reuse write-combined fallback chunks when none exist.
#[allow(dead_code)]
pub(super) fn take_spare_wb<T>(spare: &mut Spare<T>, size: u64, wb: bool, is_wb: impl Fn(&T) -> bool) -> Option<T> {
    spare
        .take_if(size, |t| is_wb(t) == wb)
        .or_else(|| wb.then(|| spare.take(size)).flatten())
}

/// A scratch chunk of `size` bytes or more: one kept ([`SPARE`]) or a new
/// one; and its size. `wb` requests CPU write-back (`L0`) memory for hot
/// pooled scratch chunks; streaming callers (`plane_upload`) pass `false` so
/// they stay write-combined and never swap with write-back scratch chunks.
///
/// A small first chunk ([`SCRATCH_FIRST`]) asked for while none of them is
/// kept is a kept 4 MiB one of the same memory. Without that, on an RTX 5080
/// (Jason's balcony, Series S) the spares sat at their bound the whole time,
/// all of them 4 MiB ones, while some 35 small first chunks a frame were made
/// new and as many came back past the bound and were freed (about 1 ms each,
/// a committed upload buffer).
pub(super) fn take_chunk(host: &Host, size: u64, wb: bool) -> Option<(Chunk, u64)> {
    take_chunk_kind(host, size, wb, false)
}

/// [`take_chunk`], from the shared-memory pool ([`SPARE_SHARED`]) with `shared`.
pub(super) fn take_chunk_kind(host: &Host, size: u64, wb: bool, shared: bool) -> Option<(Chunk, u64)> {
    let pool = if shared { &SPARE_SHARED } else { &SPARE };
    {
        let mut spare = lock_recover(pool);
        // A write-back chunk asked for and none kept: a write-combined one
        // serves (`take_spare_wb`).
        if let Some((chunk, size)) = take_kept(&mut spare, size, true, |c| shared || c.wb == wb)
            .or_else(|| (wb && !shared).then(|| take_kept(&mut spare, size, true, |_| true)).flatten())
        {
            ALIVE[3].fetch_sub(1, Ordering::Relaxed);
            ALIVE[4].fetch_sub(size, Ordering::Relaxed);
            ALIVE[5].fetch_add(1, Ordering::Relaxed);
            return Some((chunk, size));
        }
    }
    let (buffer, data, actual_wb) = if shared {
        let (b, d) = host.shared_buffer(size)?;
        (b, d, false)
    } else {
        host.upload_buffer_maybe_wb(size, wb)?
    };
    name(&buffer, || if shared { "list shared scratch" } else { "list scratch" }.into());
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    ALIVE[1].fetch_add(1, Ordering::Relaxed);
    ALIVE[2].fetch_add(size, Ordering::Relaxed);
    let chunk = Chunk {
        buffer,
        data: data as usize,
        gpu,
        wb: actual_wb,
    };
    Some((chunk, size))
}

/// A kept chunk matching `fits` for a list that asks for `size` bytes, and
/// its size: one of that size, else, for a small first chunk with `any`, a
/// kept 4 MiB one.
pub(super) fn take_kept<T>(spare: &mut Spare<T>, size: u64, any: bool, fits: impl Fn(&T) -> bool) -> Option<(T, u64)> {
    spare.take_if(size, &fits).map(|c| (c, size)).or_else(|| {
        (any && size == SCRATCH_FIRST)
            .then(|| spare.take_if(SCRATCH_CHUNK, &fits).map(|c| (c, SCRATCH_CHUNK)))
            .flatten()
    })
}

/// A list is done with `chunks` (it was reset after its submissions ran,
/// or dropped): kept for the next list, or freed past [`SPARE_MOST`].
pub(super) fn give_chunks(chunks: Vec<(Chunk, u64)>) {
    give_chunks_to(chunks, false);
}

pub(super) fn give_chunks_to(chunks: Vec<(Chunk, u64)>, shared: bool) {
    if chunks.is_empty() {
        return;
    }
    let mut freed = Vec::new();
    {
        let pool = if shared { &SPARE_SHARED } else { &SPARE };
        let mut spare = lock_recover(pool);
        let limit = if !crate::residency::limited_host_ram() {
            SPARE_KEPT
        } else {
            SPARE_MOST
        };
        for (chunk, size) in chunks {
            let other = ALIVE[4].load(Ordering::Relaxed).saturating_sub(spare.bytes);
            match spare.give(chunk, size, limit.saturating_sub(other)) {
                None => {
                    ALIVE[3].fetch_add(1, Ordering::Relaxed);
                    ALIVE[4].fetch_add(size, Ordering::Relaxed);
                }
                Some(chunk) => {
                    ALIVE[1].fetch_sub(1, Ordering::Relaxed);
                    ALIVE[2].fetch_sub(size, Ordering::Relaxed);
                    freed.push(chunk);
                }
            }
        }
    }
    // With `VICTORY_ALLOCATOR_TRIM=1`, every ten seconds: the chunks kept all
    // that while and never taken go too (memory stack by skornuta,
    // skornuta/victory-memory-stack 57fb136, GPL-3.0). No list holds them.
    if allocator_trim().is_some() {
        static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now = now_ms();
        let last = LAST.load(Ordering::Relaxed);
        if now >= last + 10_000 && LAST.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            for pool in [&SPARE, &SPARE_SHARED] {
                let trimmed = lock_recover(pool).trim();
                for (chunk, size) in trimmed {
                    ALIVE[3].fetch_sub(1, Ordering::Relaxed);
                    ALIVE[4].fetch_sub(size, Ordering::Relaxed);
                    ALIVE[1].fetch_sub(1, Ordering::Relaxed);
                    ALIVE[2].fetch_sub(size, Ordering::Relaxed);
                    SPARE_TRIMMED.fetch_add(size, Ordering::Relaxed);
                    freed.push(chunk);
                }
            }
        }
    }
    // Freed outside the lock.
    drop(freed);
}

/// [`give_chunks`] for a list whose submission has landed but which is reset only after the
/// bury lag ([`HostList::release_scratch`]): the chunks the spare pool takes go there, and
/// the others are handed back, to be freed at that reset as before (nothing is freed earlier
/// than it was).
pub(super) fn spare_what_fits(chunks: Vec<(Chunk, u64)>) -> Vec<(Chunk, u64)> {
    let mut kept = Vec::new();
    let mut spare = lock_recover(&SPARE);
    let limit = if !crate::residency::limited_host_ram() {
        SPARE_KEPT
    } else {
        SPARE_MOST
    };
    for (chunk, size) in chunks {
        match spare.give(chunk, size, limit) {
            None => {
                ALIVE[3].fetch_add(1, Ordering::Relaxed);
                ALIVE[4].fetch_add(size, Ordering::Relaxed);
            }
            Some(chunk) => kept.push((chunk, size)),
        }
    }
    kept
}

/// Bytes of spare scratch chunks freed by the trim ([`allocator_trim`])
/// since the start.
pub(crate) static SPARE_TRIMMED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Copy sources of [`HostList::upload`] no list holds: upload buffers,
/// then shared buffers, by size class.
pub(super) static UPLOAD_SPARE: [Mutex<Spare<Chunk>>; 2] = [const { Mutex::new(Spare::new()) }; 2];

/// The most bytes [`UPLOAD_SPARE`] keeps of each kind
/// (`VICTORY_UPLOAD_POOL_MB`, 1024, 128 on a small host; 0: no pool, a
/// buffer per copy as before). Every copy a list recorded made a buffer of
/// its own and waited for it to be resident: 19,324 shared buffers and 9.3 s
/// of waits in a 5-minute session (RTX 4090). Two kinds of it sit in L0:
/// with under 24 GiB of RAM they add up past the 8 GiB Windows gives the
/// card (issue #1520).
pub(super) fn upload_pool_most() -> u64 {
    static MB: OnceLock<u64> = OnceLock::new();
    *MB.get_or_init(|| {
        crate::residency::scaled_default(
            std::env::var("VICTORY_UPLOAD_POOL_MB").ok().and_then(|v| v.trim().parse().ok()),
            128,
            1024,
        )
    }) << 20
}

pub(super) fn take_upload(shared: bool, class: u64) -> Option<Chunk> {
    lock_recover(&UPLOAD_SPARE[usize::from(shared)]).take_if(class, |c| !c.wb)
}

/// The copy sources of a list whose submissions have run.
pub(super) fn give_uploads(pooled: Vec<(Chunk, u64, bool)>) {
    if pooled.is_empty() {
        return;
    }
    let most = upload_pool_most();
    let mut freed = Vec::new();
    for (chunk, class, shared) in pooled {
        if let Some(chunk) = lock_recover(&UPLOAD_SPARE[usize::from(shared)]).give(chunk, class, most) {
            freed.push(chunk);
        }
    }
    // Freed outside the lock.
    drop(freed);
}

/// Under memory pressure: the kept copy sources down to [`SPARE_MOST`] of
/// each kind, the ones given last kept, while plenty of the PC's memory is
/// free ([`keeps_under_pressure`]); else down to a hot floor, all of them
/// gone only when commit is critical ([`spare_trim_to_for`]).
pub(super) fn trim_spare_uploads() {
    let phys_free = crate::residency::physical_free();
    let most = spare_trim_to_phys(
        keeps_under_pressure_for(
            crate::residency::small_host_ram(),
            phys_free,
            crate::residency::critical_commit(),
        ),
        crate::residency::critical_commit(),
        crate::residency::small_host_ram(),
        phys_free,
    );
    for spare in &UPLOAD_SPARE {
        let freed = lock_recover(spare).trim_to(most);
        drop(freed); // Release D3D12 objects outside the lock.
    }
}

/// Hot floor (`64 MiB`) kept per spare pool on `>= 24 GiB` hosts when `>= 3.0 GiB`
/// physical RAM is free (`#267` B4: eliminates `0.7/f` `Map()` stalls up to `36.7 ms`
/// on `victory-list-*` while stepping down cleanly to `32 -> 16 -> 0 MiB` before
/// `RAM REAL SYS` can reach `29.5 GB`).
pub(super) const SPARE_FLOOR_HIGH: u64 = 64 << 20;

/// Hot floor (`32 MiB`) kept per spare pool on `>= 24 GiB` hosts when
/// `2.0..3.0 GiB` physical RAM is free (non-critical commit).
pub(super) const SPARE_FLOOR_WARM: u64 = 32 << 20;

/// Physical-RAM high (`< 3.0 GiB`), low (`< 2.0 GiB`), and critical (`< 1.25 GiB`)
/// thresholds used to shed pinned WDDM L0 spares before Windows forces hard
/// page-faults on 32 GiB hosts (where `critical_commit()` stays false due to
/// NVMe pagefile `commit_growth()`, `#204`/`#267`).
pub(super) const PHYS_HIGH_BYTES: u64 = 3 << 30;
pub(super) const PHYS_LOW_BYTES: u64 = 2 << 30;
pub(super) const PHYS_CRIT_BYTES: u64 = 1280 << 20;

/// The bytes spares of copy sources are trimmed to. With plenty of the PC's
/// memory free ([`keeps_under_pressure`]) the usual [`SPARE_MOST`]; with
/// memory short a hot floor, all gone only when commit is critical: on a
/// 16 GB PC the host's memory pressure never clears (recovering needs 5 GiB
/// free), and wiping the spares whole at 1 Hz made each second's first
/// copies wait for fresh allocations (#1520). Every input is a parameter,
/// so a test can replay it.
#[cfg(test)]
pub(super) fn spare_trim_to(keeps: bool, critical: bool) -> u64 {
    if keeps {
        SPARE_MOST
    } else if critical {
        0
    } else {
        SPARE_FLOOR
    }
}

/// Host-RAM-aware spare trim ceiling: matches [`spare_trim_to`] on small
/// (`< 24 GiB`) hosts and under critical commit, while stepping down across
/// `physical_free` tiers on `>= 24 GiB` hosts (`64 MiB` at `>= 3.0 GiB`,
/// `32 MiB` at `2.0..3.0 GiB`, `16 MiB` at `1.25..2.0 GiB`, `0` below `1.25 GiB`).
pub(super) fn spare_trim_to_phys(keeps: bool, critical: bool, small_ram: bool, physical_free: u64) -> u64 {
    let low_phys = physical_free > 0 && physical_free < PHYS_LOW_BYTES;
    let crit_phys = physical_free > 0 && physical_free < PHYS_CRIT_BYTES;
    if critical || crit_phys {
        0
    } else if keeps {
        SPARE_MOST
    } else if small_ram || low_phys {
        SPARE_FLOOR
    } else if physical_free >= PHYS_HIGH_BYTES {
        SPARE_FLOOR_HIGH
    } else {
        SPARE_FLOOR_WARM
    }
}

/// Host-RAM-aware spare trim ceiling without physical-RAM tiering (kept for tests).
#[cfg(test)]
pub(super) fn spare_trim_to_for(keeps: bool, critical: bool, small_ram: bool) -> u64 {
    spare_trim_to_phys(keeps, critical, small_ram, 0)
}

/// Pure threshold logic for [`keeps_under_pressure`].
///
/// On `< 24 GiB` hosts (`small_ram == true`), keeps the strict `8 GiB` free
/// physical RAM gate (PR #57 / issue #1520). On `>= 24 GiB` hosts (32/64 GiB),
/// retains [`SPARE_MOST`] whenever commit is non-critical and at least `3.5 GiB`
/// of physical RAM is free (`#204`).
pub(super) fn keeps_under_pressure_for(small_ram: bool, physical_free: u64, critical: bool) -> bool {
    if critical {
        return false;
    }
    let threshold = if small_ram { 8 << 30 } else { 3584 << 20 };
    physical_free >= threshold
}

/// Whether spares are kept, down to [`SPARE_MOST`], under memory pressure.
pub(super) fn keeps_under_pressure() -> bool {
    keeps_under_pressure_for(
        crate::residency::small_host_ram(),
        crate::residency::physical_free(),
        crate::residency::critical_commit(),
    )
}

/// [`trim_spare_chunks`] for a hard flush (F7).
pub(crate) fn drop_spare_chunks() {
    trim_spare_chunks();
}

/// Per-pool trim floors `[SPARE_SHARED, SPARE]` under host memory pressure.
/// Each pool gets its own independent `physical_free`-tiered floor (`64 MiB` at
/// `>= 3.0 GiB`, `32 MiB` at `2.0..3.0 GiB`, `16 MiB` at `1.25..2.0 GiB`, `0`
/// below `1.25 GiB` or `critical_commit()`) so `victory-list-*` stays free of
/// `Map()` stalls during normal gameplay while shedding pinned L0 RAM before
/// Windows hard-faults (`#204`/`#267`).
pub(super) fn spare_pool_floors(
    _keeps_under_pressure: bool,
    critical_commit: bool,
    small_ram: bool,
    physical_free: u64,
) -> [u64; 2] {
    let low_phys = physical_free > 0 && physical_free < PHYS_LOW_BYTES;
    let crit_phys = physical_free > 0 && physical_free < PHYS_CRIT_BYTES;
    let floor = if critical_commit || crit_phys {
        0
    } else if small_ram || low_phys {
        SPARE_FLOOR
    } else if physical_free >= PHYS_HIGH_BYTES {
        SPARE_FLOOR_HIGH
    } else {
        SPARE_FLOOR_WARM
    };
    [floor, floor]
}

/// Drops spare scratch chunks kept idle when host memory is pressured (down
/// to [`spare_pool_floors`]'s independent per-pool floor for `SPARE_SHARED`
/// and `SPARE`).
/// Returns the bytes freed; zero if the pools were already empty.
pub fn trim_spare_chunks() -> u64 {
    uav_pool::trim_uav_spare_pressure();
    let phys_free = crate::residency::physical_free();
    let small_ram = crate::residency::small_host_ram();
    let critical = crate::residency::critical_commit();
    let floors = spare_pool_floors(
        keeps_under_pressure_for(small_ram, phys_free, critical),
        critical,
        small_ram,
        phys_free,
    );
    let mut freed: Vec<(Chunk, u64)> = Vec::new();
    for (pool, floor) in [&SPARE_SHARED, &SPARE].into_iter().zip(floors) {
        let mut spare = lock_recover(pool);
        if floor == 0 {
            spare.bytes = 0;
            spare.low = 0;
            freed.append(&mut spare.kept);
        } else {
            // The chunks given last are kept.
            while spare.bytes > floor && !spare.kept.is_empty() {
                let (chunk, size) = spare.kept.remove(0);
                spare.bytes -= size;
                freed.push((chunk, size));
            }
            spare.low = spare.low.min(spare.bytes);
        }
    }
    if freed.is_empty() {
        return 0;
    }
    let count = freed.len() as u64;
    let bytes: u64 = freed.iter().map(|(_, s)| *s).sum();
    ALIVE[1].fetch_sub(count, Ordering::Relaxed);
    ALIVE[2].fetch_sub(bytes, Ordering::Relaxed);
    ALIVE[3].fetch_sub(count, Ordering::Relaxed);
    ALIVE[4].fetch_sub(bytes, Ordering::Relaxed);
    drop(freed);
    bytes
}

/// Every spare no list holds, at once: the scratch chunks and the pooled copy sources
/// ([`UPLOAD_SPARE`]), whatever [`keeps_under_pressure`] would keep. For an upload buffer
/// refused for want of memory ([`Host::upload_buffer`]): those spares are upload and shared
/// buffers in the same budget, the PC's memory the card may use, which can run out while the
/// PC still has memory free. The bytes freed.
pub(super) fn free_all_spares() -> u64 {
    let chunks: Vec<(Chunk, u64)> = {
        let mut spare = lock_recover(&SPARE);
        spare.bytes = 0;
        spare.low = 0;
        std::mem::take(&mut spare.kept)
    };
    let count = chunks.len() as u64;
    let mut bytes: u64 = chunks.iter().map(|(_, s)| *s).sum();
    ALIVE[1].fetch_sub(count, Ordering::Relaxed);
    ALIVE[2].fetch_sub(bytes, Ordering::Relaxed);
    ALIVE[3].fetch_sub(count, Ordering::Relaxed);
    ALIVE[4].fetch_sub(bytes, Ordering::Relaxed);
    let mut uploads = Vec::new();
    for spare in &UPLOAD_SPARE {
        let mut spare = lock_recover(spare);
        bytes += spare.bytes;
        spare.bytes = 0;
        spare.low = 0;
        uploads.extend(std::mem::take(&mut spare.kept));
    }
    // Freed outside the locks.
    drop(chunks);
    drop(uploads);
    bytes
}

/// What `make` gives, and when it failed for want of memory (`E_OUTOFMEMORY`)
/// what it gives once more after `free` gave memory back; with the bytes
/// `free` gave back (0: not asked again).
pub(super) fn make_or_free_and_retry<T>(
    make: impl Fn() -> windows::core::Result<T>,
    free: impl FnOnce() -> u64,
) -> (windows::core::Result<T>, u64) {
    match make() {
        Err(e) if e.code() == windows::Win32::Foundation::E_OUTOFMEMORY => match free() {
            0 => (Err(e), 0),
            freed => (make(), freed),
        },
        made => (made, 0),
    }
}

/// Upload buffers made on the second try ([`make_or_free_and_retry`]).
pub(super) static UPLOAD_RETRIED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

