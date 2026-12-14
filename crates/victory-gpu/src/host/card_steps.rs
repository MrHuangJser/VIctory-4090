//! Steps of a submission that read title memory flights in the air may
//! still write, done on the card in the flights' order instead of on the
//! CPU after a wait for them (`VICTORY_CARD_STEPS`, see [`stage`]).

use std::sync::Arc;

use super::*;
use crate::shadow::Shadow;

/// The stage (`VICTORY_CARD_STEPS`; off by default): `1` constant buffers
/// (`Step::Fill` with a descriptor slot of its own or shared scratch memory),
/// `2` the title's buffer copies (`Step::Copy`) too, with the steps of the
/// same submission that depend on them. Only with the relay's second stage
/// (`relay_exact`).
///
/// Why: eleven dispatches a frame (the skinning passes, in two early
/// submissions) write through a view of the title's whole 174 MB heap, at
/// places they read out of job records in buffers: no bound of what they
/// write is known before they ran (frame capture replay2: 17af15c4015cb4b6,
/// 55679a0547649d0b, 89d08e561897d4e5, fdd56d97a806bcca and three more,
/// all through one view at offset 5920 of the title's bindless table). The
/// title's ring of constants lies in the same heap. One constant buffer of
/// 480 bytes and one copy of 20 KiB a frame, at a new place of the ring
/// each time, waited for these passes to land: 25-30 ms of a 105 ms frame,
/// the submitting thread standing (run record-1; with `VICTORY_FILL_TITLE=1`
/// in run relaycopy-1 the copy alone took over the wait).
///
/// What is done: a list of ours goes to the card in front of the
/// submission's lists, in the same call. It copies the bytes read from the
/// host copy that the flights write into a buffer of ours, and from there
/// to the destination's host copy (a copy), or the fill's descriptor slot
/// is pointed at that buffer (a fill; the slot is the fill's alone, the
/// root signatures say such descriptors are volatile, and the list that
/// names it has not gone to the card).
///
/// Why that is the value the CPU would have read after the wait. After the
/// wait title memory holds, for every byte read, what the title wrote, or
/// what the last of the flights that wrote it wrote (the landings put it
/// there, in order). The host copy on the card holds the same when our list
/// runs: every flight that may write one of these bytes writes this same
/// host copy ([`holder`]: a write through another host copy, a read-back
/// or a value written behind a flight there, and the old wait is taken),
/// they are all ahead of our list on the queue, and the title's own bytes
/// are brought up to date by a refresh step of our list, which is prepared
/// like any other list's (also under flights' declared writes:
/// `stale_under_flights`, which settles if it cannot). Nothing of this
/// submission writes these bytes earlier than our list: the steps are done
/// in front of all its lists in either case, and among themselves in the
/// order they stand in wherever one depends on another: [`plan`] takes
/// every copy and fill of the submission that writes what a taken one
/// reads or writes, or reads what a taken one writes. Every draw that
/// reads a buffer view of the heap relies on the same refresh and the same
/// order; what is new is only that a constant buffer and a copy do too.
/// Where a page is not mapped the host copy may hold other bytes than the
/// CPU's copy would have left: refused.
///
/// For a copy's destination our list declares a shader write, exactly the
/// bytes copied, after a refresh of them: from there on it is what any
/// shader's write is. The relay compares, and puts what changed into title
/// memory before the title is told anything of this flight (its
/// bottom-of-pipe writes and fences come after, in order); CPU steps of
/// later submissions that read it find it declared and wait, or are done
/// here. Refused: a step of the submission that cannot be taken (a texture,
/// vertices expanded, a fill of memory of another kind) reads the
/// destination behind the copy, or a refresh brings another host copy of it
/// up to date ([`plan`], [`elsewhere`]). While such a copy is in the air a
/// submission that refreshes another host copy of its destination, or
/// reads it in a step that is not checked otherwise, waits for it
/// ([`copied_read`]); with the copy done on the CPU it was there at once.
///
/// What stage 2 does not see: code of ours that reads title memory away
/// from a submission's steps (the pass over textures picked by index, while
/// a list is recorded). With the CPU's copy such a read of the destination
/// found the bytes at once; now it finds them when the flight has landed.
/// The landing tells the guards (`crate::watch::landing`), so a texture
/// made from older bytes is made again. This is why stage 2 is its own.
pub(super) fn stage() -> u32 {
    static STAGE: OnceLock<u32> = OnceLock::new();
    *STAGE.get_or_init(|| match std::env::var("VICTORY_CARD_STEPS").ok().as_deref() {
        Some("0") => 0,
        Some("1") => 1,
        Some("2") => 2,
        None if !cfg!(test) => 2,
        _ => 0,
    })
}

/// Whether a copy at its place in a list ([`place`]) is only in the way of
/// what is done on the card in front of the lists if that stands behind it in
/// them (`VICTORY_PLACED_ORDER=0` restores checking anywhere in the submission),
/// and a submission where it does is cut behind the copy's list ([`cut_for`]).
///
/// The fills of constant buffers read the title's ring (7,500 a frame in the
/// opening), and one copy of a few hundred bytes a frame writes into it at its
/// place in a list. The whole submission was refused for it, and stood 40 to
/// 60 ms until the flights had landed (run n19).
fn placed_order() -> bool {
    #[cfg(any(feature = "diagnostics", feature = "ab"))]
    if let Some(on) = crate::ab::pick("VICTORY_PLACED_ORDER") {
        return on;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PLACED_ORDER").is_none_or(|v| v != "0"))
}

/// Whether a fill behind a copy at its place in a list that reads only bytes
/// the copy writes is given them directly from the copy's destination host
/// copy on the card (`VICTORY_PLACED_FILLS=1`, which takes [`placed_order`]
/// with it; off by default: waits for the flights, as before).
///
/// It points the fill's own constant-buffer descriptor slot at the destination
/// shadow on the card, behind the copy's `wait_for_all` barrier (`place.rs`).
/// On an RTX 3060 12 GB (Series X, 1440p) this reduced card-steps refusals
/// from 0.8-1.0 to 0.00 per frame, `waiting_flights` from 72 ms to 0.1 ms,
/// and median frametime from 192.6 ms to 100.8 ms.
fn placed_fills() -> bool {
    crate::prod_default!("VICTORY_PLACED_FILLS")
}

/// Why [`plan`] refuses for [`place`].
const BEHIND_PLACED: &str = "a copy at its place in a list writes what it reads, or reads or writes what it writes";

/// The bytes of our buffer between reading and writing: what one submission
/// may do this way (each place read once, however many fills take it).
const BETWEEN: u64 = 4 << 20;

/// The most steps of a submission done this way.
const MOST: usize = 12288;

/// The most bytes between two places of one host copy read by one copy into
/// the buffer between (`VICTORY_CARD_STEPS_JOIN`, off when unset or zero).
///
/// A frame's 2,000-5,000 fills of constant buffers read some hundreds of
/// bytes each out of the title's ring, one after the other. The gaps are
/// copied into our buffer too, where no step reads them. The existing
/// refresh of the host copy already covers those gaps.
fn join_gap() -> usize {
    static GAP: OnceLock<usize> = OnceLock::new();
    *GAP.get_or_init(|| {
        let unset = if cfg!(test) { 0 } else { 256 };
        std::env::var("VICTORY_CARD_STEPS_JOIN").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(unset)
    })
}

/// A range of a host copy that steps read, and where it goes in the buffer
/// between ([`lay_out`]).
#[derive(Clone, Copy, Debug, Default)]
struct Place {
    /// The host copy, by its address.
    from: usize,
    src: usize,
    len: usize,
    level: u32,
    /// Read through a descriptor slot: a constant buffer view, whose address
    /// must lie on 256 bytes.
    slot: bool,
    at: u64,
}

/// One copy into the buffer between: of the host copy that place `first`
/// reads, `[src, src + len)` to `at`.
#[derive(Debug)]
struct Span {
    first: usize,
    src: usize,
    len: usize,
    level: u32,
    at: u64,
}

/// Lays out the places in the buffer between (sets their `at`) and returns
/// the copies that bring them there: the places of one host copy and level
/// in address order, one copy for each run whose gaps are at most `gap`
/// bytes. A place in a run lies as far from the run's start as its address
/// does, and a run starts at an offset that is its address's modulo 256, so
/// a place on 256 bytes in title memory is on 256 bytes here too. A place
/// read by a slot whose address is not on 256 bytes gets a copy of its own
/// at an offset on 256 bytes, as every place did with no joining (`gap` 0
/// keeps that for all).
fn lay_out(places: &mut [Place], gap: usize) -> Vec<Span> {
    let mut order: Vec<usize> = (0..places.len()).collect();
    if gap > 0 {
        order.sort_by_key(|&i| (places[i].from, places[i].level, places[i].src));
    }
    let mut spans: Vec<Span> = Vec::new();
    // Whether the last span takes more places.
    let mut open = false;
    let mut end = 0u64;
    for i in order {
        let p = places[i];
        let mirrored = gap > 0 && (!p.slot || p.src.is_multiple_of(256));
        let joins = open
            && mirrored
            && spans.last().is_some_and(|s| {
                places[s.first].from == p.from && s.level == p.level && p.src.saturating_sub(s.src + s.len) <= gap
            });
        if joins {
            let s = spans.last_mut().unwrap_or_else(|| unreachable!());
            s.len = s.len.max(p.src + p.len - s.src);
            places[i].at = s.at + (p.src - s.src) as u64;
            end = end.max(s.at + s.len as u64);
        } else {
            let base = end.next_multiple_of(256);
            let at = if mirrored { base + (p.src % 256) as u64 } else { base };
            places[i].at = at;
            spans.push(Span { first: i, src: p.src, len: p.len, level: p.level, at });
            end = at + p.len as u64;
            open = mirrored;
        }
    }
    spans
}

/// How a fill's bytes get where its list reads them, if the card brings
/// them.
#[derive(Clone)]
pub(super) enum FillTo {
    /// A descriptor slot that shows the fill's memory, and nothing else does
    /// (title heap, slot): it is made to show our buffer instead.
    Slot(usize, u32),
    /// A buffer the card can write, and the byte offset in it.
    Buffer(ID3D12Resource, u64),
    /// Index into the owning `HostList`'s `deferred.shared_chunks` plus byte
    /// offset: avoids per-fill COM `AddRef`/`Release` across `victory-list`
    /// and `victory-relay` while borrowing `&deferred.shared_chunks[cidx]` in
    /// `take_fills_only` and resolving with bounds-checking in `fill_to`.
    SharedChunk(u32, u64),
}

#[inline]
fn resolve_fill_chunk<T>(chunks: &[T], cidx: u32) -> Option<&T> {
    chunks.get(cidx as usize)
}

/// Title memory something in the air writes: the host copy it goes through
/// (`None`: none, the bytes reach title memory when the flight lands), from,
/// to, and whether it is the destination of a copy done here.
pub(super) struct Writer {
    pub(super) shadow: Option<Arc<Shadow>>,
    pub(super) from: usize,
    pub(super) to: usize,
    pub(super) copy: bool,
}

/// What `items` of the line write.
pub(super) fn writers(items: &[Late]) -> Vec<Writer> {
    let mut out = Vec::new();
    for item in items {
        match item {
            Late::Run(flight) => {
                for (shadow, ranges) in &flight.back {
                    out.extend(ranges.iter().map(|&(from, to)| Writer {
                        shadow: Some(shadow.clone()),
                        from,
                        to,
                        copy: false,
                    }));
                }
                out.extend(flight.back_copy_ranges.iter().map(|&(from, to)| Writer {
                    shadow: None,
                    from,
                    to,
                    copy: false,
                }));
                out.extend(flight.texture_back_ranges.iter().map(|&(from, to)| Writer {
                    shadow: None,
                    from,
                    to,
                    copy: false,
                }));
                out.extend(flight.own.iter().flat_map(Taken::copied));
            }
            Late::Write(at, _, bytes) => out.push(Writer {
                shadow: None,
                from: *at,
                to: *at + *bytes,
                copy: false,
            }),
            Late::Signal(..) => {}
        }
    }
    out
}

/// Coalesces overlapping/adjacent writers sharing the same `(shadow, copy)` so
/// [`holder`] scans ~15 merged intervals instead of ~1,500 duplicates per fill.
fn compact_writers(mut all: Vec<Writer>) -> Vec<Writer> {
    if all.len() <= 1 {
        return all;
    }
    let key = |w: &Writer| (w.shadow.as_ref().map_or(0usize, |s| Arc::as_ptr(s) as usize), w.copy, w.from, w.to);
    all.sort_unstable_by_key(key);
    let mut out: Vec<Writer> = Vec::with_capacity(all.len().min(64));
    for w in all {
        if let Some(last) = out.last_mut()
            && last.copy == w.copy
            && match (&last.shadow, &w.shadow) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
            && w.from <= last.to
        {
            last.to = last.to.max(w.to);
        } else {
            out.push(w);
        }
    }
    out
}

/// The destinations of copies done here that have not landed.
pub(super) fn copies(line: &Line) -> Vec<Writer> {
    if stage() < 2 {
        return Vec::new();
    }
    let flying = line.line.iter().filter_map(|l| match l {
        Late::Run(flight) => flight.own.as_ref(),
        _ => None,
    });
    let landing = line.landing.iter().filter(|w| w.copy).map(|w| Writer {
        shadow: w.shadow.clone(),
        ..*w
    });
    flying.flat_map(Taken::copied).chain(landing).collect()
}

/// Whether `runs` refresh another host copy of a destination in `copies`,
/// or read it in a step that flights are not waited for otherwise
/// (`Step::Host`): that reads title memory, where the copy is not yet.
pub(super) fn copied_read(copies: &[Writer], runs: &[&HostList]) -> bool {
    copied_reads(copies, runs).is_some()
}

/// What [`copied_reads`] found in the way: whether by a step that reads on
/// the CPU, the span of the host copy the copy wrote, and the span of the
/// one refreshed (none for a read on the CPU).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Seen {
    host: bool,
    copy: (u64, u64),
    other: (u64, u64),
}

/// Why a submission is refused for [`Seen`].
const REFRESHED: &str = "a copy done on the card is refreshed through another host copy";
const READ_ON_CPU: &str = "a copy done on the card is read on the CPU by a step of ours (rectangle vertices, movie planes)";

impl Seen {
    fn why(&self) -> &'static str {
        if self.host { READ_ON_CPU } else { REFRESHED }
    }

    /// The same with both spans, once for each.
    #[cfg(feature = "diagnostics")]
    fn named(&self) -> &'static str {
        static NAMED: Mutex<Option<std::collections::HashMap<Seen, &'static str>>> = Mutex::new(None);
        let mut named = NAMED.lock().unwrap_or_else(|e| e.into_inner());
        let named = named.get_or_insert_with(Default::default);
        if let Some(why) = named.get(self) {
            return why;
        }
        if named.len() >= 256 {
            return self.why();
        }
        let (start, len) = self.copy;
        let why = if self.host {
            format!("{READ_ON_CPU}; the copy into {start:#x}+{len:#x}")
        } else {
            let (other, other_len) = self.other;
            format!("{REFRESHED}; the copy into {start:#x}+{len:#x}, the one refreshed {other:#x}+{other_len:#x}")
        };
        let why: &'static str = Box::leak(why.into_boxed_str());
        named.insert(*self, why);
        why
    }
}

/// [`copied_read`]: the first such read.
fn copied_reads(copies: &[Writer], runs: &[&HostList]) -> Option<Seen> {
    if copies.is_empty() {
        return None;
    }
    let span = |w: &Writer| w.shadow.as_ref().map_or((0, 0), |s| s.span());
    for list in runs {
        let def = list.deferred();
        if let Some((_, cb)) = &def.coming_bundle {
            for &(ref shadow, from, to, _) in &cb.spans {
                for w in copies.iter().filter(|w| meet((w.from, w.to), (from, to))) {
                    if w.shadow.as_ref().is_some_and(|s| Arc::ptr_eq(s, shadow)) {
                        continue;
                    }
                    let (start, size) = shadow.span();
                    return Some(Seen {
                        host: false,
                        copy: span(w),
                        other: (start, size),
                    });
                }
            }
        }
        for step in def.copies.iter() {
            match step {
                Step::Refresh(shadow, at, len) => {
                    for w in copies.iter().filter(|w| meet((w.from, w.to), (*at, *at + *len))) {
                        if w.shadow.as_ref().is_some_and(|s| Arc::ptr_eq(s, shadow)) {
                            continue;
                        }
                        let (start, size) = shadow.span();
                        return Some(Seen {
                            host: false,
                            copy: span(w),
                            other: (start, size),
                        });
                    }
                }
                Step::Host(_, (from, to)) => {
                    if let Some(w) = copies.iter().find(|w| meet((w.from, w.to), (*from, *to))) {
                        return Some(Seen {
                            host: true,
                            copy: span(w),
                            other: (0, 0),
                        });
                    }
                }
                Step::Plane((at, len), _) => {
                    if let Some(w) = copies.iter().find(|w| meet((w.from, w.to), (*at, at.saturating_add(*len)))) {
                        return Some(Seen {
                            host: true,
                            copy: span(w),
                            other: (0, 0),
                        });
                    }
                }
                _ => {}
            }
        }
    }
    None
}

/// Since the last frame-rate line: submissions refused for a copy done on
/// the card refreshed through another host copy, and for one read on the CPU.
static COPIED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// What a step of a submission does to title memory, as the plan sees it.
/// `asked`: flights in the air stop it from being done on the CPU now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Does {
    Copy { dst: usize, src: usize, len: usize, asked: bool },
    /// `to`: its memory can be given the bytes on the card; `slot`: through a
    /// descriptor slot (`FillTo::Slot`, needed by [`served_fills`]).
    Fill { src: usize, len: usize, asked: bool, to: bool, slot: bool },
    /// Another read on the CPU (a texture, vertices expanded).
    Read { from: usize, to: usize, asked: bool },
    /// A refresh of a host copy (named by its address).
    Refresh { shadow: usize, from: usize, to: usize },
    /// A copy that its list does on the card ([`place`]).
    Placed { dst: usize, src: usize, len: usize },
    /// Anything, anywhere.
    Run,
}

fn meet(a: (usize, usize), b: (usize, usize)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

/// The bytes `d` reads and writes as a copy or a fill (empty ranges for
/// what it does not).
fn reads_writes(d: &Does) -> Option<((usize, usize), (usize, usize))> {
    match *d {
        Does::Copy { dst, src, len, .. } => Some(((src, src + len), (dst, dst + len))),
        Does::Fill { src, len, .. } => Some(((src, src + len), (0, 0))),
        _ => None,
    }
}

fn touched(ranges: &[(usize, usize)], r: (usize, usize)) -> bool {
    touches(ranges, r.0, r.1)
}

/// The steps of `does` (by place) to be done on the card, in order, each
/// with its level; or why not. All that are asked for, and every copy and
/// fill that is in the way of one that is done there: it writes what that
/// one reads or writes, or reads what it writes, whichever comes first. So
/// what is left on the CPU writes none of their bytes, and reads of them
/// only what a taken copy has not been told to write yet: bytes a step
/// ahead of it reads, in title memory as it is.
///
/// `behind`: for [`BEHIND_PLACED`], the copy at its place and the first step
/// behind it that is in its way.
///
/// Steps of a level are done together, every read before every write; a
/// step that writes what an earlier one reads or writes, or reads what it
/// writes, is of a higher level. Our list does them level by level.
///
/// With `serve` ([`placed_fills`]) also the taken fills behind a copy at its
/// place that read only bytes it writes, as `(fill, copy)` in `served`: such
/// a fill is left out of what is done in front of the lists and is in no
/// copy's way. The copy is the last one ahead of the fill that writes any of
/// its bytes, and nothing else behind the copy reads its bytes on the CPU.
/// The caller leaves served fills to the CPU no more than taken ones.
fn plan_with(
    does: &[Does],
    stage: u32,
    by_order: bool,
    serve: bool,
    behind: &mut Option<(usize, usize)>,
    served: &mut Vec<(usize, usize)>,
) -> Result<Vec<(usize, u32)>, &'static str> {
    let takes = |d: &Does| match *d {
        Does::Copy { .. } if stage < 2 => Err("a buffer copy (VICTORY_CARD_STEPS=2 does it on the card)"),
        Does::Fill { to: false, .. } => Err("a fill of memory the card cannot be given the bytes of"),
        _ => Ok(()),
    };
    let mut more = Vec::new();
    let mut has_copy = false;
    let mut has_placed = false;
    for (i, d) in does.iter().enumerate() {
        match *d {
            Does::Run => return Err("a step of ours runs"),
            Does::Read { asked: true, .. } => return Err("a texture reads it"),
            Does::Copy { asked, .. } => {
                has_copy = true;
                if asked {
                    more.push(i);
                }
            }
            Does::Fill { asked: true, .. } => more.push(i),
            Does::Placed { .. } => has_placed = true,
            _ => {}
        }
    }
    // Fast O(N) path when no `Does::Copy` exists in the submission: fills write
    // nothing, so there are no transitive dependencies, no `behind` hazards, and
    // every taken fill runs at level 0.
    if !has_copy {
        if more.len() > MOST {
            return Err("too many steps depend on it");
        }
        for &i in &more {
            takes(&does[i])?;
        }
        if !has_placed {
            return Ok(more.into_iter().map(|i| (i, 0)).collect());
        }
        let mut taken = vec![false; does.len()];
        let mut reads = Vec::with_capacity(more.len());
        for &i in &more {
            taken[i] = true;
            if let Some((r, _)) = reads_writes(&does[i]) {
                reads.push(r);
            }
        }
        let mut read = Vec::new();
        join_ranges(&mut read, reads);
        let mut given = vec![false; does.len()];
        if serve {
            served_fills(does, &taken, served);
            for &(i, _) in served.iter() {
                given[i] = true;
            }
        }
        for (p, d) in does.iter().enumerate() {
            if let Does::Placed { dst, len, .. } = *d
                && touched(&read, (dst, dst + len))
            {
                let to = (dst, dst + len);
                let in_the_way = |i: usize| {
                    !given[i] && reads_writes(&does[i]).is_some_and(|(r, _)| meet(r, to))
                };
                let found = (p + 1..does.len()).find(|&i| taken[i] && in_the_way(i));
                *behind = found.map(|i| (p, i));
                if !by_order || found.is_some() {
                    return Err(BEHIND_PLACED);
                }
            }
        }
        return Ok(more.into_iter().filter(|&i| !given[i]).map(|i| (i, 0)).collect());
    }
    let mut taken = vec![false; does.len()];
    let (mut read, mut written) = (Vec::new(), Vec::new());
    while !more.is_empty() {
        // (Joined once for the round: one by one the 2,800 fills of a frame
        // sorted the ranges each time, 16 ms of the submitting thread.)
        let (mut reads, mut writes) = (Vec::new(), Vec::new());
        for i in std::mem::take(&mut more) {
            takes(&does[i])?;
            taken[i] = true;
            if let Some((r, w)) = reads_writes(&does[i]) {
                if w.0 < w.1 && meet(r, w) {
                    return Err("a copy onto itself");
                }
                reads.push(r);
                writes.push(w);
            }
        }
        join_ranges(&mut read, reads);
        if writes.iter().any(|w| w.0 < w.1) {
            join_ranges(&mut written, writes);
        }
        if taken.iter().filter(|t| **t).count() > MOST {
            return Err("too many steps depend on it");
        }
        for (i, d) in does.iter().enumerate() {
            // A fill that cannot be taken is looked at below.
            if taken[i] || matches!(d, Does::Fill { to: false, .. }) {
                continue;
            }
            if let Some((r, w)) = reads_writes(d)
                && (touched(&written, r) || touched(&written, w) || touched(&read, w))
            {
                more.push(i);
            }
        }
    }
    let mut given = vec![false; does.len()];
    if serve && has_placed {
        served_fills(does, &taken, served);
        for &(i, _) in served.iter() {
            given[i] = true;
        }
    }
    // A copy at its place in a list comes after what is done in front of all
    // of them: as it should after the steps ahead of it, but not after those
    // behind it that read or write its bytes.
    if has_placed {
        for (p, d) in does.iter().enumerate() {
            if let Does::Placed { dst, src, len } = *d
                && (touched(&read, (dst, dst + len)) || touched(&written, (dst, dst + len)) || touched(&written, (src, src + len)))
            {
                let (to, from) = ((dst, dst + len), (src, src + len));
                let in_the_way = |i: usize| {
                    !given[i]
                        && reads_writes(&does[i]).is_some_and(|(r, w)| meet(r, to) || w.0 < w.1 && (meet(w, to) || meet(w, from)))
                };
                let found = (p + 1..does.len()).find(|&i| taken[i] && in_the_way(i));
                *behind = found.map(|i| (p, i));
                if !by_order || found.is_some() {
                    return Err(BEHIND_PLACED);
                }
            }
        }
    }
    let order: Vec<usize> = (0..does.len()).filter(|&i| taken[i] && !given[i]).collect();
    // What stays on the CPU and reads what an earlier taken copy writes
    // would read it too early.
    if !written.is_empty() {
        let mut behind: Vec<(usize, usize)> = Vec::new();
        for (i, d) in does.iter().enumerate() {
            if taken[i] {
                if let Some((_, w)) = reads_writes(d)
                    && w.0 < w.1
                {
                    join_ranges(&mut behind, [w]);
                }
                continue;
            }
            match *d {
                Does::Read { from, to, .. } if touched(&behind, (from, to)) => {
                    return Err("a texture or expanded vertices read what it writes");
                }
                Does::Fill { src, len, .. } if touched(&behind, (src, src + len)) => {
                    return Err("a fill of memory the card cannot be given the bytes of reads what it writes");
                }
                _ => {}
            }
        }
    }
    let mut out: Vec<(usize, u32)> = Vec::with_capacity(order.len());
    // The copies among them, which alone put others behind them or have to
    // stand behind others.
    let mut copies: Vec<usize> = Vec::new();
    for &i in &order {
        let Some((r, w)) = reads_writes(&does[i]) else {
            continue;
        };
        let writes = w.0 < w.1;
        let mut level = 0;
        // Behind what writes what this reads or writes, and, if this
        // writes, behind what reads it.
        if writes {
            for &(j, at) in &out {
                let Some((jr, jw)) = reads_writes(&does[j]) else {
                    continue;
                };
                if at >= level && (meet(jw, r) || meet(jw, w) || meet(jr, w)) {
                    level = at + 1;
                }
            }
            copies.push(out.len());
        } else {
            for &k in &copies {
                let (j, at) = out[k];
                let Some((jr, jw)) = reads_writes(&does[j]) else {
                    continue;
                };
                if at >= level && (meet(jw, r) || meet(jw, w) || meet(jr, w)) {
                    level = at + 1;
                }
            }
        }
        out.push((i, level));
    }
    Ok(out)
}

/// For [`plan_with`]: the fills of `does` that are `taken` and read only bytes
/// that the last copy at its place ahead of them writes, as `(fill, copy)`, in
/// `served`. Not by a copy whose bytes something behind it that stays on the
/// CPU reads (including another placed copy that may read from CPU memory):
/// that reads title memory, where the copy's bytes are only after the flights
/// have landed.
fn served_fills(does: &[Does], taken: &[bool], served: &mut Vec<(usize, usize)>) {
    // Each copy at its place: where it stands, what it writes, and whether it
    // can serve. (One or two a submission, against thousands of fills.)
    let placed: Vec<(usize, (usize, usize), bool)> = does
        .iter()
        .enumerate()
        .filter_map(|(p, d)| match *d {
            Does::Placed { dst, len, .. } => Some((p, (dst, dst + len))),
            _ => None,
        })
        .map(|(p, to)| {
            let read_on_cpu = does.iter().enumerate().skip(p + 1).any(|(i, d)| {
                !taken[i]
                    && match *d {
                        Does::Read { from, to: end, .. } => meet((from, end), to),
                        Does::Placed { src, len: n, .. } => meet((src, src + n), to),
                        _ => reads_writes(d).is_some_and(|(r, _)| meet(r, to)),
                    }
            });
            (p, to, !read_on_cpu)
        })
        .collect();
    if !placed.iter().any(|&(.., can)| can) {
        return;
    }
    for (i, d) in does.iter().enumerate() {
        let Does::Fill { src, len, slot: true, .. } = *d else {
            continue;
        };
        let reads = (src, src + len);
        if !taken[i] || len == 0 {
            continue;
        }
        // The last copy at its place ahead of it that writes any of its
        // bytes; one that cannot serve leaves it where it was.
        let last = placed.iter().rev().find(|&&(p, to, _)| p < i && meet(to, reads));
        if let Some(&(p, to, true)) = last
            && to.0 <= reads.0
            && reads.1 <= to.1
        {
            served.push((i, p));
        }
    }
}

/// Whether a refresh of `does` brings a host copy other than `shadow` up to
/// date in `[from, to)`.
fn elsewhere(does: &[Does], shadow: usize, from: usize, to: usize) -> bool {
    does.iter().any(|d| match *d {
        Does::Refresh { shadow: s, from: a, to: b } => s != shadow && meet((a, b), (from, to)),
        _ => false,
    })
}

/// The host copy that holds `[from, to)` on the card once what `writers`
/// write is there: the one they all write it through, or without any the
/// one shaders would be given.
fn holder(writers: &[Writer], from: usize, to: usize) -> Result<Arc<Shadow>, &'static str> {
    let mut found: Option<&Arc<Shadow>> = None;
    for w in writers.iter().filter(|w| meet((w.from, w.to), (from, to))) {
        match (&w.shadow, found) {
            (None, _) => return Err("a read-back or a value behind a flight is written there"),
            (Some(s), Some(f)) if !Arc::ptr_eq(s, f) => return Err("flights write it through two host copies"),
            (Some(s), _) => found = Some(s),
        }
    }
    let shadow = match found {
        Some(s) => s.clone(),
        None => crate::shadow::find(from as u64, (to - from) as u64).ok_or("no host copy of it")?,
    };
    let (start, len) = shadow.span();
    if shadow.in_place() || (from as u64) < start || to as u64 > start + len {
        return Err("no host copy holds all of it");
    }
    Ok(shadow)
}

/// What the steps of `runs` do, and which step each is `(list_idx, step_idx)`.
/// `written`: what flights may write.
fn does_of(written: &[(usize, usize)], runs: &[&HostList]) -> (Vec<Does>, Vec<(u32, u32)>) {
    let cap = (runs.len() * 16).min(16384);
    let mut does = Vec::with_capacity(cap);
    let mut steps = Vec::with_capacity(cap);
    // `Does::Refresh` is only consulted by `elsewhere()` when a `Step::Copy` is
    // taken on the card; skip all ~35,000 `Step::Refresh` entries when no list
    // contains a `Step::Copy`.
    let has_copy = runs.iter().any(|l| l.deferred().has_copy_fast());
    let (min_w, max_w) = match (written.first(), written.last()) {
        (Some(first), Some(last)) => (first.0, last.1),
        _ => (usize::MAX, 0),
    };
    let mut last_w = written.first().copied().unwrap_or((0, 0));
    let mut quick_touches = |at: usize, to: usize| -> bool {
        if to <= min_w || at >= max_w {
            return false;
        }
        if at >= last_w.0 && to <= last_w.1 {
            return true;
        }
        let i = written.partition_point(|r| r.1 <= at);
        if let Some(&r) = written.get(i)
            && r.0 < to
        {
            last_w = r;
            return true;
        }
        false
    };
    let mut push_step = |does: &mut Vec<Does>, steps: &mut Vec<(u32, u32)>, list_idx: u32, i: usize, step: &Step| {
        does.push(match step {
            &Step::Copy(dst, src, len) => {
                let src_hit = quick_touches(src, src + len);
                let dst_hit = !src_hit && quick_touches(dst, dst + len);
                Does::Copy {
                    dst,
                    src,
                    len,
                    asked: src_hit || dst_hit,
                }
            }
            Step::Fill(_, src, len, to) => {
                let asked = quick_touches(*src, *src + *len);
                Does::Fill {
                    src: *src,
                    len: *len,
                    asked,
                    to: to.is_some(),
                    slot: matches!(to, Some(FillTo::Slot(..))),
                }
            }
            Step::Texture(staging) => {
                let (at, len) = staging.memory();
                Does::Read {
                    from: at,
                    to: at + len,
                    asked: quick_touches(at, at + len),
                }
            }
            &Step::Plane((at, len), _) => Does::Read {
                from: at,
                to: at.saturating_add(len),
                asked: quick_touches(at, at.saturating_add(len)),
            },
            &Step::Host(_, (from, to)) if from < to => Does::Read { from, to, asked: false },
            Step::Refresh(shadow, at, len) => {
                if !has_copy {
                    return;
                }
                Does::Refresh {
                    shadow: Arc::as_ptr(shadow) as usize,
                    from: *at,
                    to: *at + *len,
                }
            }
            Step::Run(_) => Does::Run,
            Step::Placed(p) => Does::Placed { dst: p.dst, src: p.src, len: p.len },
            Step::GpuWrite(..) | Step::GpuWriteResident(..) | Step::Host(..) => return,
        });
        steps.push((list_idx, i as u32));
    };
    for (n, list) in runs.iter().enumerate() {
        let list_idx = n as u32;
        let def = list.deferred();
        if !has_copy {
            if def.is_pure_refresh() {
                continue;
            }
            if let Some(indices) = def.non_refresh_fast() {
                for &idx_u32 in indices {
                    let i = idx_u32 as usize;
                    push_step(&mut does, &mut steps, list_idx, i, &def.copies[i]);
                }
                continue;
            }
        }
        if has_copy
            && let Some((at, cb)) = &def.coming_bundle
        {
            let split = (*at).min(def.copies.len());
            for (i, step) in def.copies[..split].iter().enumerate() {
                push_step(&mut does, &mut steps, list_idx, i, step);
            }
            for &(ref shadow, from, to, _) in &cb.spans {
                does.push(Does::Refresh {
                    shadow: Arc::as_ptr(shadow) as usize,
                    from,
                    to,
                });
                steps.push((list_idx, u32::MAX));
            }
            for (i, step) in def.copies[split..].iter().enumerate() {
                push_step(&mut does, &mut steps, list_idx, split + i, step);
            }
        } else {
            for (i, step) in def.copies.iter().enumerate() {
                push_step(&mut does, &mut steps, list_idx, i, step);
            }
        }
    }
    (does, steps)
}

/// With flights in the air: before which of `runs` the submission is cut so
/// that what reads or writes the bytes of a copy at its place in an earlier
/// list ([`BEHIND_PLACED`]) is done on the card in front of a submission of
/// its own, behind that copy.
pub(super) fn cut_for(runs: &[&HostList]) -> Option<usize> {
    if stage() == 0 || !relay_exact() || !(placed_order() || placed_fills()) || runs.len() < 2 {
        return None;
    }
    // (Most submissions have none.)
    let first = runs.iter().position(|l| l.deferred().has_placed_fast())?;
    if first + 1 == runs.len() {
        return None;
    }
    let written = line().blocking().clone();
    blocked_by(&written, runs, false)?;
    let (does, steps) = does_of(&written, runs);
    let mut behind = None;
    if plan_with(&does, stage(), true, placed_fills(), &mut behind, &mut Vec::new()) != Err(BEHIND_PLACED) {
        return None;
    }
    let (placed, reader) = behind?;
    let cut = steps[placed].0 as usize + 1;
    (steps[reader].0 as usize >= cut).then_some(cut)
}

/// Direct-mapped 1024-entry L1 page ring replacing `HashMap<usize, ()>` for
/// per-submission [`mapped`] checks (zero heap allocation, avoids hash
/// collisions across 600+ card-step copy spans).
struct MappedPages {
    slots: [usize; 1024],
    unmap_gen: u64,
}

impl MappedPages {
    fn new() -> Self {
        Self {
            slots: [0; 1024],
            unmap_gen: crate::watch::unmap_gen(),
        }
    }

    fn refresh_gen(&mut self) {
        let now = crate::watch::unmap_gen();
        if self.unmap_gen != now {
            self.slots.fill(0);
            self.unmap_gen = now;
        }
    }

    #[inline]
    fn contains(&self, page: usize) -> bool {
        self.slots[page & 1023] == page.wrapping_add(1)
    }

    #[inline]
    fn insert(&mut self, page: usize) {
        self.slots[page & 1023] = page.wrapping_add(1);
    }
}

thread_local! {
    /// Persistent `MappedPages` cache on `victory-submit`, invalidated
    /// automatically whenever `watch::unmap_gen()` advances on any unmap/free.
    static MAPPED_CACHE_TLS: std::cell::RefCell<MappedPages> =
        std::cell::RefCell::new(MappedPages::new());
}

/// Whether every page of `[from, to)` can be read (through the kernel:
/// asking Windows walks the page tables, milliseconds in the title's heap).
/// `known`: pages that could be, of the same submission: its fills' places
/// lie eight to a page, and each was read whole to find out.
fn mapped(from: usize, to: usize, known: &mut MappedPages) -> bool {
    const PAGE: usize = 4096;
    (from / PAGE..to.div_ceil(PAGE)).all(|page| {
        known.contains(page) || {
            let addr = (page * PAGE).max(from);
            let there = read_into(addr as *const u8, &mut [0]);
            if there {
                known.insert(page);
            }
            there
        }
    })
}

/// A table by addresses and numbers of ours.
type HashMap<K, V> = std::collections::HashMap<K, V, std::hash::BuildHasherDefault<AddressHash>>;

/// Where the bytes of the fill that is `step` `(list_idx, step_idx)` go.
#[inline]
fn fill_to(runs: &[&HostList], step: (u32, u32)) -> Option<FillTo> {
    let list = runs.get(step.0 as usize)?;
    let deferred = list.deferred();
    match deferred.copies.get(step.1 as usize)? {
        Step::Fill(_, _, _, Some(FillTo::SharedChunk(cidx, offset))) => {
            let buffer = resolve_fill_chunk(&deferred.shared_chunks, *cidx)?;
            Some(FillTo::Buffer(buffer.clone(), *offset))
        }
        Step::Fill(_, _, _, to) => to.clone(),
        _ => None,
    }
}

/// A fill's slot made to show a copy at its place's bytes ([`placed_fills`]):
/// the slot (title heap, slot), the host copy the copy writes, and the card
/// address and bytes of the fill's part of it.
struct Shown {
    heap: usize,
    index: u32,
    shadow: Arc<Shadow>,
    gpu: u64,
    len: u32,
}

/// Since the last frame-rate line: fills shown a copy at its place's bytes.
static SERVED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// For [`Host::take_steps`]: where each fill of `served` (fill, copy at its
/// place, by place in `does` and `steps`) is shown its bytes. Refused unless
/// every one can be: the fill has a slot of its own (not a buffer, which
/// our list would have to fill at the copy's place); flights in the air do
/// not hold the copy up (it would take a source on the CPU they may write:
/// [`place::Placed::waits`]); the card address is one a constant buffer view
/// may start at, and the view's bytes lie in the host copy's buffer.
fn show_placed(
    written: &[(usize, usize)],
    runs: &[&HostList],
    does: &[Does],
    steps: &[(u32, u32)],
    served: &[(usize, usize)],
) -> Result<Vec<Shown>, &'static str> {
    // A constant buffer view starts at a multiple of 256 bytes and covers a
    // multiple of 256 bytes (`descriptor/host.rs` `constant_bytes`).
    const ALIGN: u64 = 256;
    let mut shown = Vec::with_capacity(served.len());
    for &(i, p) in served {
        let Does::Fill { src, len, .. } = does[i] else {
            continue;
        };
        let slot = match fill_to(runs, steps[i]) {
            Some(FillTo::Slot(heap, index)) => Some((heap, index)),
            _ => None,
        };
        let placed = runs.get(steps[p].0 as usize).and_then(|list| {
            match list.deferred().copies.get(steps[p].1 as usize) {
                Some(Step::Placed(placed)) => Some((placed.shadow.clone(), matches!(placed.waits(written), place::Waits::Yes))),
                _ => None,
            }
        });
        let view = (len as u64).min(64 << 10).next_multiple_of(ALIGN);
        match (slot, placed) {
            (Some((heap, index)), Some((shadow, false)))
                if !shadow.in_place()
                    && shadow.gpu(src as u64).is_multiple_of(ALIGN)
                    && shadow.offset(src as u64) + view <= shadow.width() =>
            {
                let gpu = shadow.gpu(src as u64);
                shown.push(Shown { heap, index, shadow, gpu, len: len as u32 });
            }
            _ => return Err("a fill behind a copy at its place cannot be shown that copy's bytes"),
        }
    }
    Ok(shown)
}

/// A step done on the card.
struct Op {
    from: (Arc<Shadow>, usize),
    len: usize,
    /// Its place in the buffer between.
    at: u64,
    level: u32,
    to: To,
}

enum To {
    /// A host copy, and the title address.
    Copy(Arc<Shadow>, usize),
    /// A descriptor slot (title heap, slot).
    Slot(usize, u32),
    /// A buffer, and the byte offset in it.
    Buffer(ID3D12Resource, u64),
}

/// Enhanced Barrier sync/access tuple for `between` after `reads` finish copying into it.
#[inline]
fn between_post_reads_barrier() -> (
    D3D12_BARRIER_SYNC,
    D3D12_BARRIER_SYNC,
    D3D12_BARRIER_ACCESS,
    D3D12_BARRIER_ACCESS,
) {
    (
        D3D12_BARRIER_SYNC_COPY,
        D3D12_BARRIER_SYNC(D3D12_BARRIER_SYNC_COPY.0 | D3D12_BARRIER_SYNC_ALL_SHADING.0),
        D3D12_BARRIER_ACCESS_COPY_DEST,
        D3D12_BARRIER_ACCESS(D3D12_BARRIER_ACCESS_COPY_SOURCE.0 | D3D12_BARRIER_ACCESS_CONSTANT_BUFFER.0),
    )
}

/// Enhanced Barrier sync/access tuple for a `reads` source buffer once `reads` finish:
/// copy->copy WAR when the same buffer is also written in `writes`, or a lightweight
/// read-only WAR sync (`BUF_SYNC_WRITERS / COMMON`, zero cache flush / zero ROP stall)
/// when it is only read.
#[inline]
fn source_post_reads_barrier(
    also_dest: bool,
) -> (
    D3D12_BARRIER_SYNC,
    D3D12_BARRIER_SYNC,
    D3D12_BARRIER_ACCESS,
    D3D12_BARRIER_ACCESS,
) {
    if also_dest {
        (
            D3D12_BARRIER_SYNC_COPY,
            D3D12_BARRIER_SYNC_COPY,
            D3D12_BARRIER_ACCESS_COPY_SOURCE,
            D3D12_BARRIER_ACCESS_COPY_DEST,
        )
    } else {
        (
            D3D12_BARRIER_SYNC_COPY,
            place::BUF_SYNC_WRITERS,
            D3D12_BARRIER_ACCESS_COPY_SOURCE,
            D3D12_BARRIER_ACCESS_COMMON,
        )
    }
}

/// Enhanced Barrier sync/access tuple for a `writes` destination buffer after `writes` finish.
#[inline]
fn dest_done_barrier() -> (
    D3D12_BARRIER_SYNC,
    D3D12_BARRIER_SYNC,
    D3D12_BARRIER_ACCESS,
    D3D12_BARRIER_ACCESS,
) {
    (
        D3D12_BARRIER_SYNC_COPY,
        place::BUF_SYNC_ALL,
        D3D12_BARRIER_ACCESS_COPY_DEST,
        D3D12_BARRIER_ACCESS_COMMON,
    )
}

/// Coalesces consecutive contiguous direct buffer-to-buffer copies sharing the
/// same source and destination resources so adjacent fills in a command list's
/// constant scratch buffer merge into one `CopyBufferRegion`.
#[cfg_attr(not(test), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
fn push_coalesced_direct<S, D>(
    out: &mut Vec<(S, u64, D, u64, u64)>,
    src: S,
    src_off: u64,
    dst: D,
    dst_off: u64,
    len: u64,
    same_src: impl FnOnce(&S, &S) -> bool,
    same_dst: impl FnOnce(&D, &D) -> bool,
) {
    if let Some((ps, pso, pd, pdo, plen)) = out.last_mut()
        && *pso + *plen == src_off
        && *pdo + *plen == dst_off
        && same_src(ps, &src)
        && same_dst(pd, &dst)
    {
        *plen += len;
        return;
    }
    out.push((src, src_off, dst, dst_off, len));
}

/// Coalesces consecutive contiguous (or 256B-aligned CBV padding-gapped)
/// direct buffer-to-buffer copies BEFORE cloning `S` (`Arc<Shadow>`) or `D`
/// (`ID3D12Resource` COM `AddRef`), eliminating ~95% of atomic/COM refcount
/// traffic and collapsing consecutive non-256B-multiple root CBV fills in
/// `active_shared` into one `CopyBufferRegion`.
///
/// A non-zero gap `s_gap == d_gap` is bridged ONLY when `dst_off` is the exact
/// 256-byte alignment boundary immediately following `*pdo + *plen` (unused
/// CBV alignment padding in `active_shared`) and `src_off + len <= src_width`.
#[allow(clippy::too_many_arguments)]
fn push_coalesced_direct_lazy<S, D, SR: ?Sized, DR: ?Sized>(
    out: &mut Vec<(S, u64, D, u64, u64)>,
    src: &SR,
    src_off: u64,
    src_width: u64,
    dst: &DR,
    dst_off: u64,
    len: u64,
    same_src: impl FnOnce(&S, &SR) -> bool,
    same_dst: impl FnOnce(&D, &DR) -> bool,
    clone_src: impl FnOnce(&SR) -> S,
    clone_dst: impl FnOnce(&DR) -> D,
) {
    if let Some((ps, pso, pd, pdo, plen)) = out.last_mut()
        && let Some(s_gap) = src_off.checked_sub(*pso + *plen)
        && let Some(d_gap) = dst_off.checked_sub(*pdo + *plen)
        && s_gap == d_gap
        && (s_gap == 0
            || (s_gap < 256
                && (dst_off & 255) == 0
                && dst_off == (*pdo + *plen).next_multiple_of(256)
                && src_off.saturating_add(len) <= src_width))
        && same_src(ps, src)
        && same_dst(pd, dst)
    {
        *plen += s_gap + len;
        return;
    }
    out.push((clone_src(src), src_off, clone_dst(dst), dst_off, len));
}

/// Records a level of what [`stage`] describes into `list` (open): `reads`
/// are copied into `between` (source, offset in it, offset in `between`,
/// bytes), then `writes` out of it (destination, offset in it, offset in
/// `between`, bytes). `between` is left readable as constants (and must be
/// so, unless this is the `first` level), the others in the common state,
/// as the submission's lists expect them.
fn record(
    first: bool,
    list: &ID3D12GraphicsCommandList,
    between: &ID3D12Resource,
    reads: &[(&ID3D12Resource, u64, u64, u64)],
    writes: &[(&ID3D12Resource, u64, u64, u64)],
) {
    record_with_direct(first, list, between, reads, writes, &[]);
}

/// Like [`record`], plus optional `direct` copies `(src, src_off, dst, dst_off, len)`
/// whose destinations are strictly disjoint from `sources` and `between` (e.g.
/// `take_fills_only` `To::Buffer` constant scratch buffers). Direct copies run
/// straight from source shadow to destination buffer in phase 1 without
/// bouncing through `between`, eliminating both `between` copies and mid-barriers.
fn record_with_direct(
    first: bool,
    list: &ID3D12GraphicsCommandList,
    between: &ID3D12Resource,
    reads: &[(&ID3D12Resource, u64, u64, u64)],
    writes: &[(&ID3D12Resource, u64, u64, u64)],
    direct: &[(&ID3D12Resource, u64, &ID3D12Resource, u64, u64)],
) {
    let mut sources: Vec<&ID3D12Resource> = Vec::new();
    let mut dests: Vec<&ID3D12Resource> = Vec::new();
    let mut direct_dests: Vec<&ID3D12Resource> = Vec::new();
    for &(buffer, ..) in reads {
        if !sources.iter().any(|b| b.as_raw() == buffer.as_raw()) {
            sources.push(buffer);
        }
    }
    for &(src, _, dst, _, _) in direct {
        if !sources.iter().any(|b| b.as_raw() == src.as_raw()) {
            sources.push(src);
        }
        if !direct_dests.iter().any(|b| b.as_raw() == dst.as_raw()) {
            direct_dests.push(dst);
        }
    }
    for &(buffer, ..) in writes {
        if !dests.iter().any(|b| b.as_raw() == buffer.as_raw()) {
            dests.push(buffer);
        }
    }
    let both = |b: &ID3D12Resource| dests.iter().any(|d| d.as_raw() == b.as_raw());
    let enhanced_on = host().is_some_and(place::enhanced_barriers) && place::narrow_access();
    let list7 = if enhanced_on { list.cast::<ID3D12GraphicsCommandList7>().ok() } else { None };
    let pure_enhanced = list7.is_some() && place::pure_enhanced();

    if pure_enhanced && let Some(list7) = list7 {
        // Pure Enhanced Barriers path: zero mixed legacy `ResourceBarrier` calls,
        // zero COM `AddRef`/`Release` churn, and buffer-scoped sync masks that keep
        // ROP/RTV/DSV running across card_steps copies.
        // SAFETY: an open list; live buffers (`between`, `sources`, `dests`, `direct_dests`)
        // whose ranges lie inside each resource for the duration of this command list.
        unsafe {
            if first {
                if !sources.is_empty() {
                    const MAX_BUF_BARRIERS: usize = 64;
                    if sources.len() <= MAX_BUF_BARRIERS {
                        let mut bars: Vec<D3D12_BUFFER_BARRIER> = Vec::with_capacity(sources.len());
                        for &b in &sources {
                            bars.push(place::borrowed_buf_barrier(
                                b,
                                D3D12_BARRIER_SYNC_ALL_SHADING,
                                D3D12_BARRIER_SYNC_COPY,
                                D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                                D3D12_BARRIER_ACCESS_COPY_SOURCE,
                            ));
                        }
                        place::emit_buf_barriers(&list7, &bars);
                    } else {
                        let g = [D3D12_GLOBAL_BARRIER {
                            SyncBefore: D3D12_BARRIER_SYNC_ALL_SHADING,
                            SyncAfter: D3D12_BARRIER_SYNC_COPY,
                            AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                            AccessAfter: D3D12_BARRIER_ACCESS_COPY_SOURCE,
                        }];
                        crate::barstat::enhanced(1, 0, 0);
                        list7.Barrier(&[D3D12_BARRIER_GROUP {
                            Type: D3D12_BARRIER_TYPE_GLOBAL,
                            NumBarriers: 1,
                            Anonymous: D3D12_BARRIER_GROUP_0 {
                                pGlobalBarriers: g.as_ptr(),
                            },
                        }]);
                    }
                }
            } else if !reads.is_empty() {
                let b = [place::borrowed_buf_barrier(
                    between,
                    D3D12_BARRIER_SYNC_COPY,
                    D3D12_BARRIER_SYNC_COPY,
                    D3D12_BARRIER_ACCESS_COPY_SOURCE,
                    D3D12_BARRIER_ACCESS_COPY_DEST,
                )];
                place::emit_buf_barriers(&list7, &b);
            }
            for &(buffer, offset, at, len) in reads {
                list.CopyBufferRegion(between, at, buffer, offset, len);
            }
            for &(src_buf, src_off, dst_buf, dst_off, len) in direct {
                list.CopyBufferRegion(dst_buf, dst_off, src_buf, src_off, len);
            }
            let mut mid: Vec<D3D12_BUFFER_BARRIER> =
                Vec::with_capacity(usize::from(!reads.is_empty()) + sources.len() + direct_dests.len());
            if !reads.is_empty() {
                let (sb, sa, ab, aa) = between_post_reads_barrier();
                mid.push(place::borrowed_buf_barrier(between, sb, sa, ab, aa));
            }
            for &b in &sources {
                let (sb, sa, ab, aa) = source_post_reads_barrier(both(b));
                mid.push(place::borrowed_buf_barrier(b, sb, sa, ab, aa));
            }
            let (dsb, dsa, dab, daa) = dest_done_barrier();
            for &b in &direct_dests {
                if !both(b) {
                    mid.push(place::borrowed_buf_barrier(b, dsb, dsa, dab, daa));
                }
            }
            if !mid.is_empty() {
                place::emit_buf_barriers(&list7, &mid);
            }
            for &(buffer, offset, at, len) in writes {
                list.CopyBufferRegion(buffer, offset, between, at, len);
            }
            if !dests.is_empty() {
                let mut done_bars: Vec<D3D12_BUFFER_BARRIER> = Vec::with_capacity(dests.len());
                for &b in &dests {
                    done_bars.push(place::borrowed_buf_barrier(b, dsb, dsa, dab, daa));
                }
                place::emit_buf_barriers(&list7, &done_bars);
            }
        }
        return;
    }

    let common = D3D12_RESOURCE_STATE_COMMON;
    let (source, dest) = (D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST);
    let constants = source | D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER;
    let mut barriers = Vec::with_capacity(usize::from(!reads.is_empty()) + sources.len() + direct_dests.len());
    if !reads.is_empty() {
        barriers.push(transition(between, dest, constants));
    }
    barriers.extend(sources.iter().map(|b| transition(b, source, if both(b) { dest } else { common })));
    barriers.extend(direct_dests.iter().filter(|b| !both(b)).map(|b| transition(b, dest, common)));
    let done: Vec<D3D12_RESOURCE_BARRIER> = dests.iter().map(|b| transition(b, dest, common)).collect();
    // SAFETY: an open list; live buffers, and the callers' ranges lie in
    // them. The buffers start in the common state (the list is the first of
    // its call) and are promoted by their first use.
    unsafe {
        if first {
            if let Some(list7) = list7 {
                if !sources.is_empty() {
                    const MAX_BUF_BARRIERS: usize = 64;
                    if sources.len() <= MAX_BUF_BARRIERS {
                        let mut bars: Vec<D3D12_BUFFER_BARRIER> = Vec::with_capacity(sources.len());
                        for &b in &sources {
                            bars.push(place::borrowed_buf_barrier(
                                b,
                                D3D12_BARRIER_SYNC_ALL_SHADING,
                                D3D12_BARRIER_SYNC_COPY,
                                D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                                D3D12_BARRIER_ACCESS_COPY_SOURCE,
                            ));
                        }
                        place::emit_buf_barriers(&list7, &bars);
                    } else {
                        let g = [D3D12_GLOBAL_BARRIER {
                            SyncBefore: D3D12_BARRIER_SYNC_ALL_SHADING,
                            SyncAfter: D3D12_BARRIER_SYNC_COPY,
                            AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                            AccessAfter: D3D12_BARRIER_ACCESS_COPY_SOURCE,
                        }];
                        crate::barstat::enhanced(1, 0, 0);
                        list7.Barrier(&[D3D12_BARRIER_GROUP {
                            Type: D3D12_BARRIER_TYPE_GLOBAL,
                            NumBarriers: 1,
                            Anonymous: D3D12_BARRIER_GROUP_0 {
                                pGlobalBarriers: g.as_ptr(),
                            },
                        }]);
                    }
                }
            } else if !sources.is_empty() {
                crate::barstat::rb(list, &[D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                            pResource: std::mem::ManuallyDrop::new(None),
                        }),
                    },
                }]);
            }
        } else if !reads.is_empty() {
            crate::barstat::rb(list, &[transition(between, constants, dest)]);
        }
        for &(buffer, offset, at, len) in reads {
            list.CopyBufferRegion(between, at, buffer, offset, len);
        }
        for &(src_buf, src_off, dst_buf, dst_off, len) in direct {
            list.CopyBufferRegion(dst_buf, dst_off, src_buf, src_off, len);
        }
        if !barriers.is_empty() {
            crate::barstat::rb(list, &barriers);
        }
        for &(buffer, offset, at, len) in writes {
            list.CopyBufferRegion(buffer, offset, between, at, len);
        }
        if !done.is_empty() {
            crate::barstat::rb(list, &done);
        }
    }
}

/// The list in front of a submission's, and its buffer ([`BETWEEN`] bytes).
struct Own {
    list: HostList,
    between: ID3D12Resource,
}

// SAFETY: D3D12 objects are free-threaded, and the list is touched by one
// thread at a time (the submitting one populates `deferred()` before publish,
// `victory-send` exclusively records and closes `list.list` before submitting
// via `OwnRecord`, then `victory-relay` lands it after GPU completion and
// returns it to `POOL`).
unsafe impl Send for Own {}
// SAFETY: same strict phase-separated ownership across submit -> send -> relay.
unsafe impl Sync for Own {}

/// Those that have landed: closed, their steps dropped.
static POOL: Mutex<Vec<Arc<Own>>> = Mutex::new(Vec::new());

/// Deferred D3D12 command-list recording for `card_steps::take_fills_only`
/// handed off to `victory-send` (`VICTORY_SUBMIT_SPLIT=1`) so `allocator.Reset()`,
/// `list.Reset()`, ~660 `CopyBufferRegion`s, barriers, and `list.Close()` run
/// off `victory-submit`'s critical path.
pub(super) struct OwnRecord {
    own: Arc<Own>,
    needs_reset: bool,
    reads: Vec<(Arc<Shadow>, u64, u64, u64)>,
    writes: Vec<(ID3D12Resource, u64, u64, u64)>,
    direct: Vec<(Arc<Shadow>, u64, ID3D12Resource, u64, u64)>,
    #[cfg(feature = "diagnostics")]
    ops_len: usize,
    #[cfg(feature = "diagnostics")]
    end: u64,
}

// SAFETY: `Arc<Own>`, `Arc<Shadow>`, and `ID3D12Resource` are free-threaded;
// `OwnRecord` is constructed on `victory-submit` and consumed once on `victory-send`
// before `ExecuteCommandLists` touches `own.list.list`.
unsafe impl Send for OwnRecord {}

impl OwnRecord {
    pub(super) fn record(self) {
        if self.needs_reset {
            self.own.list.reset_d3d12_for_card_steps();
        }
        #[cfg(feature = "diagnostics")]
        self.own.list.note_op(|| {
            format!(
                "{} copies of title memory done on the card and 0 brought into other host copies, {} bytes (VICTORY_CARD_STEPS)",
                self.ops_len, self.end
            )
        });
        #[cfg(feature = "diagnostics")]
        let wbi_tok = self.own.list.wbi_begin(|| format!("card_steps ops={} fwd=0 end={}", self.ops_len, self.end));
        let reads: Vec<(&ID3D12Resource, u64, u64, u64)> = self
            .reads
            .iter()
            .map(|(s, src_off, dst_off, len)| (&s.buffer, *src_off, *dst_off, *len))
            .collect();
        let writes: Vec<(&ID3D12Resource, u64, u64, u64)> = self
            .writes
            .iter()
            .map(|(b, dst_off, src_off, len)| (b, *dst_off, *src_off, *len))
            .collect();
        let direct: Vec<(&ID3D12Resource, u64, &ID3D12Resource, u64, u64)> = self
            .direct
            .iter()
            .map(|(s, src_off, dst, dst_off, len)| (&s.buffer, *src_off, dst, *dst_off, *len))
            .collect();
        record_with_direct(true, &self.own.list.list, &self.own.between, &reads, &writes, &direct);
        #[cfg(feature = "diagnostics")]
        self.own.list.wbi_end(wbi_tok);
        self.own.list.close_d3d12_for_card_steps();
    }
}

/// Since the last frame-rate line: fills and copies done on the card, their
/// bytes, and submissions that waited instead, refused by a check.
static DONE: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Since the last frame-rate line: copies into the buffer between (the spans
/// of [`lay_out`]).
static READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What [`Host::card_steps`] took off a submission: the list that does it,
/// for the submission to run first, and the steps the CPU leaves out (per
/// list by address, a compact bitset of step indices — avoids thousands of
/// `HashSet` inserts and ~75,000 hashed lookups per frame).
pub(super) struct Taken {
    own: Arc<Own>,
    steps: Vec<(usize, Vec<u64>)>,
    copied: Vec<(Arc<Shadow>, usize, usize)>,
    /// The slots it fills, if they are written later ([`Host::card_steps`]).
    slots: Option<Slots>,
    /// Deferred D3D12 command recording for `own.list` on `victory-send`.
    pending_record: Option<OwnRecord>,
}

/// The descriptor slots a submission's steps on the card fill: each is
/// made a view of the bytes the list copies into the buffer between
/// ([`Own`]) for them (heap, index, address, bytes), pre-partitioned into
/// per-worker buckets (`index / 64 % parts`) at build time so [`Slots::write`]
/// on `victory-send` performs zero repeated scans or worker `Vec` allocations.
pub(super) struct Slots {
    buckets: Vec<Vec<(usize, u32, u64, u32)>>,
    between: ID3D12Resource,
}

// SAFETY: D3D12 objects are free-threaded; the slots are written by one
// thread, once.
unsafe impl Send for Slots {}

impl Slots {
    /// Pre-partitions `ops` into `parts` buckets (`index / 64 % parts`) once
    /// when building `Slots` so [`Slots::write`] dispatches directly without
    /// scanning `ops` `parts` times on `victory-send`.
    pub(super) fn from_iter(
        ops: impl Iterator<Item = (usize, u32, u64, u32)>,
        between: ID3D12Resource,
        parts: usize,
    ) -> Self {
        let parts = parts.max(1);
        let mut buckets: Vec<Vec<(usize, u32, u64, u32)>> = (0..parts).map(|_| Vec::new()).collect();
        if parts == 1 {
            buckets[0].extend(ops);
        } else {
            for op in ops {
                buckets[(op.1 as usize / 64) % parts].push(op);
            }
        }
        Self { buckets, between }
    }

    /// By the sender ([`crate::host::off_line`], from Biskwit/VIctory-reloaded
    /// 821867c), on the threads of the heaps' records, which it has just
    /// waited for, not on those the line's thread puts title bytes under
    /// flights' writes with: those were 1.4 ms a frame longer beside the
    /// sender's slots (split-now-off-1..3). (11,000 slots a frame in a
    /// street, two descriptors each: on several threads, a slot always on
    /// the same one, in the steps' order.)
    pub(super) fn write(self) {
        let Slots { buckets, between } = self;
        let parts = buckets.len();
        if parts <= 1 {
            if let Some(local) = buckets.first()
                && !local.is_empty()
            {
                crate::descriptor::constant_slots_batch(&between, local);
            }
            return;
        }
        crate::land::each_view(true, parts, &|part| {
            let local = &buckets[part];
            if !local.is_empty() {
                crate::descriptor::constant_slots_batch(&between, local);
            }
        });
    }
}

/// Outcome of [`Host::card_steps`]: `Clear` means no flight blocks `runs` (so
/// the caller skips a redundant `late_blocked(runs)` scan), `Taken` means the
/// blocked steps were moved onto the card, and `Fallback` means the caller
/// must fall back to `late_blocked(runs)` / settling flights.
#[allow(clippy::large_enum_variant)]
pub(super) enum CardSteps {
    Clear,
    Taken(Taken),
    Fallback,
}

impl Taken {
    pub(super) fn list(&self) -> &HostList {
        &self.own.list
    }

    /// The slots left for later, to write before the submission's lists go
    /// to the queue.
    pub(super) fn slots(&mut self) -> Option<Slots> {
        self.slots.take()
    }

    /// Deferred D3D12 command recording for `own.list`, executed on `victory-send`
    /// before `ExecuteCommandLists`.
    pub(super) fn take_pending_record(&mut self) -> Option<OwnRecord> {
        self.pending_record.take()
    }

    /// Bitset of steps taken on `list`, looked up once per list instead of per step.
    #[inline]
    pub(super) fn bits_for(&self, list: &HostList) -> Option<&[u64]> {
        let ptr = std::ptr::from_ref(list) as usize;
        self.steps.iter().find(|&&(p, _)| p == ptr).map(|(_, bits)| bits.as_slice())
    }

    /// Whether step `i` of `list` is done by this.
    #[inline]
    pub(super) fn takes(&self, list: &HostList, i: usize) -> bool {
        self.bits_for(list)
            .and_then(|bits| bits.get(i / 64))
            .is_some_and(|&w| (w >> (i % 64)) & 1 != 0)
    }

    pub(super) fn copied_ranges(&self) -> &[(Arc<Shadow>, usize, usize)] {
        &self.copied
    }

    fn copied(&self) -> impl Iterator<Item = Writer> {
        self.copied.iter().map(|(shadow, from, to)| Writer {
            shadow: Some(shadow.clone()),
            from: *from,
            to: *to,
            copy: true,
        })
    }

    /// The submission has run and landed: the list and its buffer are free.
    pub(super) fn landed(self) {
        // The host copies its steps held go; its commands stay until the
        // next use resets it.
        drop(std::mem::take(&mut *self.own.list.deferred()));
        POOL.lock().unwrap_or_else(|e| e.into_inner()).push(self.own);
    }
}

impl Host {
    /// With flights in the air: if what keeps `runs` from being prepared
    /// now is reads of title memory that can all be done on the card
    /// ([`stage`]), the list that does them. `None` if nothing is in the
    /// way or the old wait is due. Under the submission lock. With `later`
    /// the slots it fills are not written here but kept in it
    /// ([`Taken::slots`]).
    pub(super) fn card_steps(&self, runs: &[&HostList], later: bool) -> CardSteps {
        if stage() == 0 || !relay_exact() {
            return CardSteps::Fallback;
        }
        let (written, copies) = {
            let line = line();
            if line.blocking().is_empty() {
                return CardSteps::Clear;
            }
            (line.blocking().clone(), copies(&line))
        };
        // Fast single-pass zero-alloc `FillsOnly` scan (~99.9% of submissions):
        // when no unlanded card-step copies exist, walk `runs` once collecting
        // only asked `Step::Fill`s, bypassing `blocked_by`, `copied_reads`,
        // `does_of`, `plan_with`, and `Vec<Does>` allocation.
        if copies.is_empty() {
            let (min_w, max_w) = match (written.first(), written.last()) {
                (Some(first), Some(last)) => (first.0, last.1),
                _ => (usize::MAX, 0),
            };
            let mut last_w = written.first().copied().unwrap_or((0, 0));
            let mut quick_touches = |at: usize, to: usize| -> bool {
                if to <= min_w || at >= max_w {
                    return false;
                }
                if at >= last_w.0 && to <= last_w.1 {
                    return true;
                }
                let i = written.partition_point(|r| r.1 <= at);
                if let Some(&r) = written.get(i)
                    && r.0 < to
                {
                    last_w = r;
                    return true;
                }
                false
            };
            let mut need_full = false;
            let mut early_refusal: Option<&'static str> = None;
            let mut fills: Vec<(usize, usize, u32, u32)> = Vec::new();
            let mut placed_ranges: Vec<(usize, usize)> = Vec::new();
            let mut placed_min = usize::MAX;
            let mut placed_max = 0usize;
            'scan: for (n, list) in runs.iter().enumerate() {
                let list_idx = n as u32;
                let deferred = list.deferred();
                if deferred.is_pure_refresh() {
                    continue;
                }
                let mut check = |i: usize, step: &Step| -> bool {
                    match step {
                        Step::Copy(..) => {
                            need_full = true;
                            return false;
                        }
                        Step::Placed(p) => {
                            // A placed copy only interacts with `card_steps` if its
                            // source/destination overlaps an active flight write or
                            // a later `Step::Fill` reads its destination bytes.
                            if p.len > 0 {
                                let d_end = p.dst.saturating_add(p.len);
                                if quick_touches(p.dst, d_end)
                                    || (p.src != 0 && quick_touches(p.src, p.src.saturating_add(p.len)))
                                {
                                    need_full = true;
                                    return false;
                                }
                                placed_min = placed_min.min(p.dst);
                                placed_max = placed_max.max(d_end);
                                placed_ranges.push((p.dst, d_end));
                            }
                        }
                        Step::Fill(_, src, len, to) => {
                            let end = src.saturating_add(*len);
                            if end > placed_min
                                && *src < placed_max
                                && placed_ranges.iter().any(|&(a, b)| a < end && b > *src)
                            {
                                need_full = true;
                                return false;
                            }
                            if quick_touches(*src, end) {
                                if to.is_some() {
                                    if fills.is_empty() {
                                        fills.reserve(256);
                                    }
                                    fills.push((*src, *len, list_idx, i as u32));
                                } else {
                                    early_refusal = Some("a fill of memory the card cannot be given the bytes of");
                                    return false;
                                }
                            }
                        }
                        Step::Texture(staging) => {
                            let (at, len) = staging.memory();
                            if quick_touches(at, at + len) {
                                early_refusal = Some("a texture reads it");
                                return false;
                            }
                        }
                        &Step::Plane((at, len), _) => {
                            if quick_touches(at, at.saturating_add(len)) {
                                early_refusal = Some("a texture reads it");
                                return false;
                            }
                        }
                        Step::Run(_) => {
                            early_refusal = Some("a step of ours runs");
                            return false;
                        }
                        Step::Refresh(..) | Step::GpuWrite(..) | Step::GpuWriteResident(..) | Step::Host(..) => {}
                    }
                    true
                };
                if let Some(indices) = deferred.non_refresh_fast() {
                    for &idx_u32 in indices {
                        let i = idx_u32 as usize;
                        if !check(i, &deferred.copies[i]) {
                            break 'scan;
                        }
                    }
                } else {
                    for (i, step) in deferred.copies.iter().enumerate() {
                        if !check(i, step) {
                            break 'scan;
                        }
                    }
                }
            }
            if !need_full {
                if let Some(why) = early_refusal {
                    DONE[3].fetch_add(1, Ordering::Relaxed);
                    count_refusal(why);
                    #[cfg(feature = "diagnostics")]
                    refused(why);
                    return CardSteps::Fallback;
                }
                if fills.is_empty() {
                    return CardSteps::Clear;
                }
                match self.take_fills_only(runs, fills, later) {
                    Ok(taken) => return CardSteps::Taken(taken),
                    Err(why) => {
                        DONE[3].fetch_add(1, Ordering::Relaxed);
                        count_refusal(why);
                        #[cfg(feature = "diagnostics")]
                        refused(why);
                        return CardSteps::Fallback;
                    }
                }
            }
        }
        let blocked = blocked_by(&written, runs, false).is_some();
        let seen = copied_reads(&copies, runs);
        if let Some(seen) = seen {
            COPIED[usize::from(seen.host)].fetch_add(1, Ordering::Relaxed);
        }
        if !blocked && seen.is_none() {
            return CardSteps::Clear;
        }
        let taken = match seen {
            Some(seen) => Err(seen.why()),
            None => self.take_steps(&written, runs, later),
        };
        match taken {
            Ok(Some(taken)) => CardSteps::Taken(taken),
            Ok(None) => CardSteps::Fallback,
            Err(why) => {
                DONE[3].fetch_add(1, Ordering::Relaxed);
                count_refusal(why);
                #[cfg(feature = "diagnostics")]
                refused(seen.map_or(why, |seen| seen.named()));
                let _ = why;
                CardSteps::Fallback
            }
        }
    }

    /// Fast `FillsOnly` execution path: no `Step::Copy`, no `Step::Placed`, no
    /// `forwards`, no `late::on()`, so all fills run at level 0 with zero `Does`
    /// allocation and direct `bits_by_list` marking.
    fn take_fills_only(
        &self,
        runs: &[&HostList],
        fills: Vec<(usize, usize, u32, u32)>,
        later: bool,
    ) -> Result<Taken, &'static str> {
        if fills.len() > MOST {
            return Err("too many steps depend on it");
        }
        let mut spent = crate::timeline::span("steps on the card: what holds their bytes");
        let writers = {
            let line = line();
            let mut all = writers(&line.line);
            all.extend(line.landing.iter().map(|w| Writer {
                shadow: w.shadow.clone(),
                ..*w
            }));
            crate::shadow::gpu_resident_for_each_overlapping(0, usize::MAX, |shadow, from, to| {
                all.push(Writer {
                    shadow: Some(shadow.clone()),
                    from,
                    to,
                    copy: false,
                });
            });
            compact_writers(all)
        };
        thread_local! {
            static FILL_PLACES_TLS: std::cell::RefCell<HashMap<(usize, usize, usize), usize>> =
                std::cell::RefCell::new(HashMap::with_capacity_and_hasher(1024, Default::default()));
            static FILL_HELD_TLS: std::cell::RefCell<HashMap<(usize, usize), Arc<Shadow>>> =
                std::cell::RefCell::new(HashMap::with_capacity_and_hasher(512, Default::default()));
            static FILL_OPS_TLS: std::cell::RefCell<Vec<Op>> = const { std::cell::RefCell::new(Vec::new()) };
            static FILL_READ_AT_TLS: std::cell::RefCell<Vec<Place>> = const { std::cell::RefCell::new(Vec::new()) };
            static FILL_READ_FROM_TLS: std::cell::RefCell<Vec<Arc<Shadow>>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let mut ops = FILL_OPS_TLS.with_borrow_mut(std::mem::take);
        ops.clear();
        let mut places = FILL_PLACES_TLS.with_borrow_mut(std::mem::take);
        places.clear();
        let mut read_at = FILL_READ_AT_TLS.with_borrow_mut(std::mem::take);
        read_at.clear();
        let mut read_from = FILL_READ_FROM_TLS.with_borrow_mut(std::mem::take);
        read_from.clear();
        let mut held = FILL_HELD_TLS.with_borrow_mut(std::mem::take);
        held.clear();
        let mut room = MAPPED_CACHE_TLS.with_borrow_mut(|c| {
            c.refresh_gen();
            std::mem::replace(c, MappedPages::new())
        });
        struct ReturnScratch<'a> {
            ops: &'a mut Vec<Op>,
            places: &'a mut HashMap<(usize, usize, usize), usize>,
            read_at: &'a mut Vec<Place>,
            read_from: &'a mut Vec<Arc<Shadow>>,
            held: &'a mut HashMap<(usize, usize), Arc<Shadow>>,
            room: &'a mut MappedPages,
        }
        impl Drop for ReturnScratch<'_> {
            fn drop(&mut self) {
                self.ops.clear();
                self.places.clear();
                self.read_at.clear();
                self.read_from.clear();
                self.held.clear();
                FILL_OPS_TLS.with_borrow_mut(|v| std::mem::swap(v, self.ops));
                FILL_PLACES_TLS.with_borrow_mut(|v| std::mem::swap(v, self.places));
                FILL_READ_AT_TLS.with_borrow_mut(|v| std::mem::swap(v, self.read_at));
                FILL_READ_FROM_TLS.with_borrow_mut(|v| std::mem::swap(v, self.read_from));
                FILL_HELD_TLS.with_borrow_mut(|v| std::mem::swap(v, self.held));
                MAPPED_CACHE_TLS.with_borrow_mut(|v| std::mem::swap(v, self.room));
            }
        }
        let scratch = ReturnScratch {
            ops: &mut ops,
            places: &mut places,
            read_at: &mut read_at,
            read_from: &mut read_from,
            held: &mut held,
            room: &mut room,
        };
        let mut bits_by_list: Vec<Vec<u64>> = vec![Vec::new(); runs.len()];
        // Fast O(1) cache of an exclusive writer range `[w_lo, w_hi)` whose
        // shadow covers the entire writer span with no conflicting overlapping
        // writer, avoiding repeated `holder()` scans, `scratch.held` HashMap
        // inserts, and `Arc<Shadow>` clones for contiguous constant fills.
        let mut last_writer: Option<(usize, usize, Arc<Shadow>)> = None;
        let mut last_held: Option<(usize, usize, Arc<Shadow>)> = None;
        // Cached whole-shadow span for fast O(1) resolution when many constant
        // fills read distinct offsets inside the same host shadow buffer.
        let mut last_span: Option<(usize, usize, Arc<Shadow>)> = None;
        let mut spans: ByCopy<(Arc<Shadow>, usize, usize)> = ByCopy::default();
        let mut direct_ops: Vec<(Arc<Shadow>, u64, ID3D12Resource, u64, u64)> = Vec::new();
        let mut total_fills = 0u64;
        let mut total_bytes = 0u64;
        let mut src_buf_ptrs: Vec<usize> = Vec::new();
        let mut fi = 0usize;
        while fi < fills.len() {
            let group_list = fills[fi].2;
            let mut group_end = fi + 1;
            while group_end < fills.len() && fills[group_end].2 == group_list {
                group_end += 1;
            }
            let deferred = runs[group_list as usize].deferred();
            let bits = &mut bits_by_list[group_list as usize];
            for &(src, len, _list_idx, step_idx) in &fills[fi..group_end] {
                if len == 0 {
                    return Err("nothing to read");
                }
                let end = src + len;
                let from_owned: Option<Arc<Shadow>>;
                let from: &Arc<Shadow> = if let Some((w_lo, w_hi, ref sh)) = last_writer
                    && src >= w_lo
                    && end <= w_hi
                {
                    sh
                } else if let Some((s, l, ref sh)) = last_held
                    && s == src
                    && l == len
                {
                    sh
                } else {
                    let sh = match scratch.held.get(&(src, len)) {
                        Some(from) => from.clone(),
                        None => {
                            let from = if let Some((s_lo, s_hi, ref sh)) = last_span
                                && src >= s_lo
                                && end <= s_hi
                                && !writers.iter().any(|w| meet((w.from, w.to), (src, end)))
                            {
                                sh.clone()
                            } else {
                                let found = holder(&writers, src, end)?;
                                let (st, sz) = found.span();
                                let (st_u, en_u) = (st as usize, (st + sz) as usize);
                                if let Some(w) = writers.iter().find(|w| {
                                    w.from <= src
                                        && end <= w.to
                                        && w.from >= st_u
                                        && w.to <= en_u
                                        && w.shadow.as_ref().is_some_and(|ws| Arc::ptr_eq(ws, &found))
                                }) && !writers.iter().any(|other| {
                                    meet((other.from, other.to), (w.from, w.to))
                                        && !other.shadow.as_ref().is_some_and(|os| Arc::ptr_eq(os, &found))
                                }) {
                                    last_writer = Some((w.from, w.to, found.clone()));
                                }
                                last_span = Some((st_u, en_u, found.clone()));
                                found
                            };
                            scratch.held.insert((src, len), from.clone());
                            from
                        }
                    };
                    last_held = Some((src, len, sh.clone()));
                    from_owned = Some(sh);
                    from_owned.as_ref().unwrap()
                };
                if !mapped(src, end, scratch.room) {
                    return Err("not all of what it reads is mapped");
                }
                let shadow_ptr = Arc::as_ptr(from) as usize;
                let span = spans
                    .entry(shadow_ptr)
                    .or_insert_with(|| (from.clone(), src, end));
                (span.1, span.2) = (span.1.min(src), span.2.max(end));
                let src_raw = from.buffer.as_raw() as usize;
                if !src_buf_ptrs.contains(&src_raw) {
                    src_buf_ptrs.push(src_raw);
                }
                total_fills += 1;
                total_bytes += len as u64;
                let Step::Fill(_, _, _, Some(fto)) = &deferred.copies[step_idx as usize] else {
                    return Err("a fill of memory the card cannot be given the bytes of");
                };
                let resolved_buf = match fto {
                    FillTo::Buffer(buffer, offset) => Some((buffer, *offset)),
                    FillTo::SharedChunk(cidx, offset) => {
                        let Some(buffer) = resolve_fill_chunk(&deferred.shared_chunks, *cidx) else {
                            return Err("fill shared chunk index out of range");
                        };
                        Some((buffer, *offset))
                    }
                    FillTo::Slot(..) => None,
                };
                match (fto, resolved_buf) {
                    (_, Some((buffer, offset))) if (buffer.as_raw() as usize) != src_raw => {
                        let src_off = from.offset(src as u64);
                        push_coalesced_direct_lazy(
                            &mut direct_ops,
                            from,
                            src_off,
                            from.width(),
                            buffer,
                            offset,
                            len as u64,
                            |a, b| a.buffer.as_raw() == b.buffer.as_raw(),
                            |a, b| a.as_raw() == b.as_raw(),
                            Arc::clone,
                            Clone::clone,
                        );
                    }
                    (FillTo::Slot(heap, index), None) => {
                        let place = (shadow_ptr, src, len);
                        let number = match scratch.places.get(&place) {
                            Some(&number) => number,
                            None => {
                                let number = scratch.read_at.len();
                                scratch.read_at.push(Place { from: place.0, src, len, level: 0, slot: true, at: 0 });
                                scratch.read_from.push(from.clone());
                                scratch.places.insert(place, number);
                                number
                            }
                        };
                        scratch.read_at[number].slot = true;
                        scratch.ops.push(Op {
                            from: (from.clone(), src),
                            len,
                            at: number as u64,
                            level: 0,
                            to: To::Slot(*heap, *index),
                        });
                    }
                    (_, Some((buffer, offset))) => {
                        // Rare fallback if a fill destination ever aliases its source buffer:
                        // bounce safely through `between`.
                        let place = (shadow_ptr, src, len);
                        let number = match scratch.places.get(&place) {
                            Some(&number) => number,
                            None => {
                                let number = scratch.read_at.len();
                                scratch.read_at.push(Place { from: place.0, src, len, level: 0, slot: false, at: 0 });
                                scratch.read_from.push(from.clone());
                                scratch.places.insert(place, number);
                                number
                            }
                        };
                        scratch.ops.push(Op {
                            from: (from.clone(), src),
                            len,
                            at: number as u64,
                            level: 0,
                            to: To::Buffer(buffer.clone(), offset),
                        });
                    }
                    (_, None) => unreachable!(),
                }
                let idx = step_idx as usize;
                let word = idx / 64;
                if bits.len() <= word {
                    bits.resize(word + 1, 0);
                }
                bits[word] |= 1u64 << (idx % 64);
            }
            fi = group_end;
        }
        // Defensive aliasing check: if any direct destination resource also appeared
        // as a source buffer of another fill in this batch, move it to `between`.
        if direct_ops.iter().any(|(_, _, dst, _, _)| src_buf_ptrs.contains(&(dst.as_raw() as usize))) {
            let mut kept = Vec::with_capacity(direct_ops.len());
            for (from, src_off, dst, dst_off, len_u64) in direct_ops {
                if src_buf_ptrs.contains(&(dst.as_raw() as usize)) {
                    let src = (from.span().0 + src_off) as usize;
                    let len = len_u64 as usize;
                    let place = (Arc::as_ptr(&from) as usize, src, len);
                    let number = match scratch.places.get(&place) {
                        Some(&number) => number,
                        None => {
                            let number = scratch.read_at.len();
                            scratch.read_at.push(Place { from: place.0, src, len, level: 0, slot: false, at: 0 });
                            scratch.read_from.push(from.clone());
                            scratch.places.insert(place, number);
                            number
                        }
                    };
                    scratch.ops.push(Op {
                        from: (from, src),
                        len,
                        at: number as u64,
                        level: 0,
                        to: To::Buffer(dst, dst_off),
                    });
                } else {
                    kept.push((from, src_off, dst, dst_off, len_u64));
                }
            }
            direct_ops = kept;
        }
        let read_spans = if scratch.read_at.is_empty() {
            Vec::new()
        } else {
            let spans = lay_out(scratch.read_at, join_gap());
            let end = spans.iter().map(|s| s.at + s.len as u64).max().unwrap_or(0);
            if end > BETWEEN {
                return Err("too much at once");
            }
            for op in scratch.ops.iter_mut() {
                op.at = scratch.read_at[op.at as usize].at;
            }
            spans
        };
        #[cfg(feature = "diagnostics")]
        let end = read_spans.iter().map(|s| s.at + s.len as u64).max().unwrap_or(0);
        spent.next("steps on the card: the list");
        let (own, needs_reset) = if later {
            let Some(pair) = self.own_list_raw() else {
                return Err("no host list or buffer for it");
            };
            pair
        } else {
            let Some(own) = self.own_list() else {
                return Err("no host list or buffer for it");
            };
            (own, false)
        };
        if later {
            own.list.deferred().clear();
        }
        for (shadow, from, to) in spans.into_values() {
            shadow.refresh(&own.list, from as u64, (to - from) as u64);
        }
        let ops = &*scratch.ops;
        let read_from = &*scratch.read_from;
        let has_slot_ops = ops.iter().any(|op| matches!(op.to, To::Slot(..)));
        let pending_record = if later {
            own.list.deferred().build_summary();
            let reads: Vec<(Arc<Shadow>, u64, u64, u64)> = read_spans
                .iter()
                .map(|s| {
                    let from = &read_from[s.first];
                    (from.clone(), from.offset(s.src as u64), s.at, s.len as u64)
                })
                .collect();
            let writes: Vec<(ID3D12Resource, u64, u64, u64)> = ops
                .iter()
                .filter_map(|op| match &op.to {
                    To::Buffer(buffer, offset) => Some((buffer.clone(), *offset, op.at, op.len as u64)),
                    _ => None,
                })
                .collect();
            Some(OwnRecord {
                own: Arc::clone(&own),
                needs_reset,
                reads,
                writes,
                direct: direct_ops,
                #[cfg(feature = "diagnostics")]
                ops_len: total_fills as usize,
                #[cfg(feature = "diagnostics")]
                end,
            })
        } else {
            #[cfg(feature = "diagnostics")]
            own.list.note_op(|| {
                format!("{total_fills} copies of title memory done on the card and 0 brought into other host copies, {end} bytes (VICTORY_CARD_STEPS)")
            });
            #[cfg(feature = "diagnostics")]
            let wbi_tok = own.list.wbi_begin(|| format!("card_steps ops={total_fills} fwd=0 end={end}"));
            let reads: Vec<(&ID3D12Resource, u64, u64, u64)> = read_spans
                .iter()
                .map(|s| {
                    let from = &read_from[s.first];
                    (&from.buffer, from.offset(s.src as u64), s.at, s.len as u64)
                })
                .collect();
            let writes: Vec<(&ID3D12Resource, u64, u64, u64)> = ops
                .iter()
                .filter_map(|op| match &op.to {
                    To::Buffer(buffer, offset) => Some((buffer, *offset, op.at, op.len as u64)),
                    _ => None,
                })
                .collect();
            let direct: Vec<(&ID3D12Resource, u64, &ID3D12Resource, u64, u64)> = direct_ops
                .iter()
                .map(|(s, src_off, dst, dst_off, len)| (&s.buffer, *src_off, dst, *dst_off, *len))
                .collect();
            record_with_direct(true, &own.list.list, &own.between, &reads, &writes, &direct);
            #[cfg(feature = "diagnostics")]
            own.list.wbi_end(wbi_tok);
            own.list.close();
            None
        };
        let slots = if !has_slot_ops {
            None
        } else {
            // SAFETY: a live buffer.
            let gpu = unsafe { own.between.GetGPUVirtualAddress() };
            spent.next("steps on the card: the slots");
            let parts = if ops.len() < 64 { 1 } else { 8 };
            if later {
                Some(Slots::from_iter(
                    ops.iter().filter_map(|op| match op.to {
                        To::Slot(heap, index) => Some((heap, index, gpu + op.at, op.len as u32)),
                        _ => None,
                    }),
                    own.between.clone(),
                    parts,
                ))
            } else {
                if parts <= 1 {
                    let local: Vec<(usize, u32, u64, u32)> = ops
                        .iter()
                        .filter_map(|op| match op.to {
                            To::Slot(heap, index) => Some((heap, index, gpu + op.at, op.len as u32)),
                            _ => None,
                        })
                        .collect();
                    crate::descriptor::constant_slots_batch(&own.between, &local);
                } else {
                    crate::land::each_under(parts, &|part| {
                        let local: Vec<(usize, u32, u64, u32)> = ops
                            .iter()
                            .filter_map(|op| match op.to {
                                To::Slot(heap, index) if index as usize / 64 % parts == part => {
                                    Some((heap, index, gpu + op.at, op.len as u32))
                                }
                                _ => None,
                            })
                            .collect();
                        crate::descriptor::constant_slots_batch(&own.between, &local);
                    });
                }
                None
            }
        };
        DONE[0].fetch_add(total_fills, Ordering::Relaxed);
        DONE[2].fetch_add(total_bytes, Ordering::Relaxed);
        READS.fetch_add(read_spans.len() as u64, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        noted(ops);
        spent.end();
        let mut taken_steps: Vec<(usize, Vec<u64>)> = Vec::with_capacity(runs.len());
        for (list_idx, bits) in bits_by_list.into_iter().enumerate() {
            if bits.is_empty() {
                continue;
            }
            let ptr = std::ptr::from_ref::<HostList>(runs[list_idx]) as usize;
            if let Some((_, existing)) = taken_steps.iter_mut().find(|(p, _)| *p == ptr) {
                if existing.len() < bits.len() {
                    existing.resize(bits.len(), 0);
                }
                for (dst, src) in existing.iter_mut().zip(bits) {
                    *dst |= src;
                }
            } else {
                taken_steps.push((ptr, bits));
            }
        }
        Ok(Taken {
            own,
            steps: taken_steps,
            copied: Vec::new(),
            slots,
            pending_record,
        })
    }

    fn take_steps(&self, written: &[(usize, usize)], runs: &[&HostList], later: bool) -> Result<Option<Taken>, &'static str> {
        let mut spent = crate::timeline::span("steps on the card: chosen");
        let (does, steps) = does_of(written, runs);
        let serve = placed_fills();
        let mut served = Vec::new();
        let chosen = plan_with(&does, stage(), placed_order() || serve, serve, &mut None, &mut served)?;
        if chosen.is_empty() && served.is_empty() {
            return Ok(None);
        }
        // The fills given a copy at its place's bytes: the slot, and where in
        // that copy's host copy on the card they are. Checked before anything
        // is recorded or written.
        let shown = show_placed(written, runs, &does, &steps, &served)?;
        spent.next("steps on the card: what holds their bytes");
        let mut writers = {
            let line = line();
            let mut all = writers(&line.line);
            all.extend(line.landing.iter().map(|w| Writer {
                shadow: w.shadow.clone(),
                ..*w
            }));
            crate::shadow::gpu_resident_for_each_overlapping(0, usize::MAX, |shadow, from, to| {
                all.push(Writer {
                    shadow: Some(shadow.clone()),
                    from,
                    to,
                    copy: false,
                });
            });
            compact_writers(all)
        };
        let mut ops: Vec<Op> = Vec::with_capacity(chosen.len());
        // The places read (host copy, address, bytes, level), by their number
        // in `read_at`: where in the buffer between their bytes are is laid
        // out once all are known ([`lay_out`]), and `Op::at` holds the number
        // until then.
        let mut places: HashMap<(usize, usize, usize, u32), usize> = HashMap::default();
        let mut read_at: Vec<Place> = Vec::new();
        // The host copy each of `read_at` reads.
        let mut read_from: Vec<Arc<Shadow>> = Vec::new();
        // Some 2,800 fills a frame, of a few hundred places: what holds each
        // is looked for once, as long as no copy is added to the writers.
        let mut held: HashMap<(usize, usize), Arc<Shadow>> = HashMap::default();
        let mut room = MAPPED_CACHE_TLS.with_borrow_mut(|c| {
            c.refresh_gen();
            std::mem::replace(c, MappedPages::new())
        });
        struct ReturnRoom<'a>(&'a mut MappedPages);
        impl Drop for ReturnRoom<'_> {
            fn drop(&mut self) {
                MAPPED_CACHE_TLS.with_borrow_mut(|v| std::mem::swap(v, self.0));
            }
        }
        let room_guard = ReturnRoom(&mut room);
        for &(i, level) in &chosen {
            let Some(((src, _), (dst, _))) = reads_writes(&does[i]) else {
                continue;
            };
            let (Does::Copy { len, .. } | Does::Fill { len, .. }) = does[i] else {
                continue;
            };
            if len == 0 {
                return Err("nothing to read");
            }
            let from = match held.get(&(src, len)) {
                Some(from) => from.clone(),
                None => {
                    let from = holder(&writers, src, src + len)?;
                    held.insert((src, len), from.clone());
                    from
                }
            };
            let to = match does[i] {
                Does::Copy { .. } => {
                    let to = holder(&writers, dst, dst + len)?;
                    if elsewhere(&does, Arc::as_ptr(&to) as usize, dst, dst + len) {
                        return Err("another host copy of what it writes is read");
                    }
                    if !mapped(dst, dst + len, room_guard.0) {
                        return Err("not all of what it writes is mapped");
                    }
                    // What the steps behind it read of it is in that host
                    // copy, or nowhere.
                    writers.push(Writer {
                        shadow: Some(to.clone()),
                        from: dst,
                        to: dst + len,
                        copy: true,
                    });
                    held.clear();
                    To::Copy(to, dst)
                }
                _ => match fill_to(runs, steps[i]) {
                    Some(FillTo::Slot(heap, index)) => To::Slot(heap, index),
                    Some(FillTo::Buffer(buffer, offset)) => To::Buffer(buffer, offset),
                    Some(FillTo::SharedChunk(..)) | None => continue,
                },
            };
            let place = (Arc::as_ptr(&from) as usize, src, len, level);
            let number = match places.get(&place) {
                Some(&number) => number,
                None => {
                    if !mapped(src, src + len, room_guard.0) {
                        return Err("not all of what it reads is mapped");
                    }
                    let number = read_at.len();
                    read_at.push(Place { from: place.0, src, len, level, slot: false, at: 0 });
                    read_from.push(from.clone());
                    places.insert(place, number);
                    number
                }
            };
            // A constant buffer view must be on 256 bytes in the buffer.
            read_at[number].slot |= matches!(to, To::Slot(..));
            ops.push(Op {
                from: (from, src),
                len,
                at: number as u64,
                level,
                to,
            });
        }
        let read_spans = lay_out(&mut read_at, join_gap());
        let end = read_spans.iter().map(|s| s.at + s.len as u64).max().unwrap_or(0);
        if end > BETWEEN {
            return Err("too much at once");
        }
        for op in &mut ops {
            op.at = read_at[op.at as usize].at;
        }
        spent.next("steps on the card: the list");
        let levels = ops.iter().map(|op| op.level).max().map_or(0, |level| level + 1);
        let has_copy_ops = ops.iter().any(|op| matches!(op.to, To::Copy(..)));
        let defer_record = later && !has_copy_ops && levels == 1;
        let (own, needs_reset) = if defer_record {
            let Some(pair) = self.own_list_raw() else {
                return Err("no host list or buffer for it");
            };
            pair
        } else {
            let Some(own) = self.own_list() else {
                return Err("no host list or buffer for it");
            };
            (own, false)
        };
        if defer_record {
            own.list.deferred().clear();
        }
        // First every refresh, then the writes: the bytes compared with are
        // the title's. (One step for each host copy, over all that is read of
        // it: a flush brings a copy up to date from the first range asked for
        // to the last, whatever the steps.)
        let mut spans: ByCopy<(Arc<Shadow>, usize, usize)> = ByCopy::default();
        for op in &ops {
            let to = match &op.to {
                To::Copy(to, dst) => Some((to, *dst)),
                _ => None,
            };
            for (shadow, at) in std::iter::once((&op.from.0, op.from.1)).chain(to) {
                let span = spans.entry(Arc::as_ptr(shadow) as usize).or_insert_with(|| (shadow.clone(), at, at + op.len));
                (span.1, span.2) = (span.1.min(at), span.2.max(at + op.len));
            }
        }
        for (shadow, from, to) in spans.into_values() {
            shadow.refresh(&own.list, from as u64, (to - from) as u64);
        }
        let mut copied = Vec::new();
        for op in &ops {
            if let To::Copy(to, dst) = &op.to {
                to.gpu_writes(&own.list, *dst as u64, op.len as u64);
                copied.push((to.clone(), *dst, *dst + op.len));
            }
        }
        let pending_record = if defer_record {
            own.list.deferred().build_summary();
            let reads: Vec<(Arc<Shadow>, u64, u64, u64)> = read_spans
                .iter()
                .map(|s| {
                    let from = &read_from[s.first];
                    (from.clone(), from.offset(s.src as u64), s.at, s.len as u64)
                })
                .collect();
            let writes: Vec<(ID3D12Resource, u64, u64, u64)> = ops
                .iter()
                .filter_map(|op| match &op.to {
                    To::Buffer(buffer, offset) => Some((buffer.clone(), *offset, op.at, op.len as u64)),
                    _ => None,
                })
                .collect();
            Some(OwnRecord {
                own: Arc::clone(&own),
                needs_reset,
                reads,
                writes,
                direct: Vec::new(),
                #[cfg(feature = "diagnostics")]
                ops_len: ops.len(),
                #[cfg(feature = "diagnostics")]
                end,
            })
        } else {
            #[cfg(feature = "diagnostics")]
            own.list.note_op(|| {
                format!(
                    "{} copies of title memory done on the card, {end} bytes (VICTORY_CARD_STEPS)",
                    ops.len(),
                )
            });
            #[cfg(feature = "diagnostics")]
            let wbi_tok = if levels > 0 {
                own.list.wbi_begin(|| {
                    format!("card_steps ops={} end={end}", ops.len())
                })
            } else {
                0
            };
            for level in 0..levels {
                // One copy for each span of places of this level.
                let reads: Vec<(&ID3D12Resource, u64, u64, u64)> = read_spans
                    .iter()
                    .filter(|s| s.level == level)
                    .map(|s| {
                        let from = &read_from[s.first];
                        (&from.buffer, from.offset(s.src as u64), s.at, s.len as u64)
                    })
                    .collect();
                let mut writes = Vec::new();
                for op in ops.iter().filter(|op| op.level == level) {
                    let len = op.len as u64;
                    match &op.to {
                        To::Copy(to, dst) => writes.push((&to.buffer, to.offset(*dst as u64), op.at, len)),
                        To::Buffer(buffer, offset) => writes.push((buffer, *offset, op.at, len)),
                        To::Slot(..) => {}
                    }
                }
                record(level == 0, &own.list.list, &own.between, &reads, &writes);
            }
            #[cfg(feature = "diagnostics")]
            own.list.wbi_end(wbi_tok);
            own.list.close();
            None
        };
        // SAFETY: a live buffer.
        let gpu = unsafe { own.between.GetGPUVirtualAddress() };
        spent.next("steps on the card: the slots");
        let parts = if ops.len() < 64 { 1 } else { 8 };
        // With `later` (`VICTORY_OFF_LINE`): kept for the thread that sends
        // the submission ([`Slots::write`]); else written here, as always.
        let slots = if later {
            Some(Slots::from_iter(
                ops.iter().filter_map(|op| match op.to {
                    To::Slot(heap, index) => Some((heap, index, gpu + op.at, op.len as u32)),
                    _ => None,
                }),
                own.between.clone(),
                parts,
            ))
        } else {
            // (11,000 slots a frame in a street, two descriptors each: on
            // several threads, 64-slot blocks stay together for coalesced
            // `CopyDescriptorsSimple` runs.)
            if parts <= 1 {
                let local: Vec<(usize, u32, u64, u32)> = ops
                    .iter()
                    .filter_map(|op| match op.to {
                        To::Slot(heap, index) => Some((heap, index, gpu + op.at, op.len as u32)),
                        _ => None,
                    })
                    .collect();
                crate::descriptor::constant_slots_batch(&own.between, &local);
            } else {
                crate::land::each_under(parts, &|part| {
                    let local: Vec<(usize, u32, u64, u32)> = ops
                        .iter()
                        .filter_map(|op| match op.to {
                            To::Slot(heap, index) if index as usize / 64 % parts == part => {
                                Some((heap, index, gpu + op.at, op.len as u32))
                            }
                            _ => None,
                        })
                        .collect();
                    crate::descriptor::constant_slots_batch(&own.between, &local);
                });
            }
            None
        };
        // The fills shown a copy at its place are written here in both
        // cases: they are not among `ops`, so no slot is written twice.
        for s in &shown {
            crate::descriptor::constant_slot(s.heap, s.index, &s.shadow.buffer, s.gpu, s.len);
        }
        let copies = ops.iter().filter(|op| matches!(op.to, To::Copy(..))).count();
        DONE[0].fetch_add((ops.len() - copies) as u64, Ordering::Relaxed);
        DONE[1].fetch_add(copies as u64, Ordering::Relaxed);
        DONE[2].fetch_add(ops.iter().map(|op| op.len as u64).sum(), Ordering::Relaxed);
        SERVED.fetch_add(shown.len() as u64, Ordering::Relaxed);
        READS.fetch_add(read_spans.len() as u64, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        noted(&ops);
        spent.end();
        let mut bits_by_list: Vec<Vec<u64>> = vec![Vec::new(); runs.len()];
        let mark_bit = |by_list: &mut [Vec<u64>], pair: (u32, u32)| {
            let bits = &mut by_list[pair.0 as usize];
            let idx = pair.1 as usize;
            let word = idx / 64;
            if bits.len() <= word {
                bits.resize(word + 1, 0);
            }
            bits[word] |= 1u64 << (idx % 64);
        };
        for &(i, _) in &chosen {
            mark_bit(&mut bits_by_list, steps[i]);
        }
        for &(i, _) in &served {
            mark_bit(&mut bits_by_list, steps[i]);
        }
        let mut taken_steps: Vec<(usize, Vec<u64>)> = Vec::with_capacity(runs.len());
        for (list_idx, bits) in bits_by_list.into_iter().enumerate() {
            if bits.is_empty() {
                continue;
            }
            let ptr = std::ptr::from_ref::<HostList>(runs[list_idx]) as usize;
            if let Some((_, existing)) = taken_steps.iter_mut().find(|(p, _)| *p == ptr) {
                if existing.len() < bits.len() {
                    existing.resize(bits.len(), 0);
                }
                for (dst, src) in existing.iter_mut().zip(bits) {
                    *dst |= src;
                }
            } else {
                taken_steps.push((ptr, bits));
            }
        }
        Ok(Some(Taken {
            own,
            steps: taken_steps,
            copied,
            slots,
            pending_record,
        }))
    }

    /// A list of ours and its buffer without calling D3D12 `Reset` yet; returns
    /// `(own, needs_reset)` so `victory-send` can perform `allocator.Reset()` +
    /// `list.Reset()` off `victory-submit`.
    fn own_list_raw(&self) -> Option<(Arc<Own>, bool)> {
        if let Some(own) = POOL.lock().unwrap_or_else(|e| e.into_inner()).pop() {
            return Some((own, true));
        }
        let between = self.uav_buffer(BETWEEN)?;
        name(&between, || "copies of title memory on the card".into());
        let list = self.new_list().ok()?;
        Some((Arc::new(Own { list, between }), false))
    }

    /// A list of ours open for recording, and its buffer.
    fn own_list(&self) -> Option<Arc<Own>> {
        let (own, needs_reset) = self.own_list_raw()?;
        if needs_reset {
            own.list.reset();
        }
        Some(own)
    }
}

/// Diagnostics: the copies and fills done on the card since the last
/// frame-rate line, by bytes, host copy read and host copy written (start
/// and length; zeros for a fill): how many, and the last title addresses.
#[cfg(feature = "diagnostics")]
type Noted = std::collections::HashMap<(usize, (u64, u64), (u64, u64)), (u64, usize, usize)>;
#[cfg(feature = "diagnostics")]
static NOTED: Mutex<Option<Noted>> = Mutex::new(None);

#[cfg(feature = "diagnostics")]
fn noted(ops: &[Op]) {
    let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let noted = noted.get_or_insert_with(Default::default);
    for op in ops {
        let (to, dst) = match &op.to {
            To::Copy(to, dst) => (to.span(), *dst),
            To::Slot(..) | To::Buffer(..) => ((0, 0), 0),
        };
        let e = noted.entry((op.len, op.from.0.span(), to)).or_default();
        *e = (e.0 + 1, op.from.1, dst);
    }
}

/// Why submissions were refused since the last line, and how often (few a frame: a list is enough).
static REFUSALS: std::sync::Mutex<Vec<(&'static str, u32)>> = std::sync::Mutex::new(Vec::new());

fn count_refusal(why: &'static str) {
    let mut all = REFUSALS.lock().unwrap_or_else(|e| e.into_inner());
    match all.iter_mut().find(|(w, _)| std::ptr::eq(*w, why)) {
        Some((_, n)) => *n += 1,
        None => all.push((why, 1)),
    }
}

/// For the frame-rate line.
pub(super) fn log(frames: f64) {
    if stage() == 0 {
        return;
    }
    let refusals = std::mem::take(&mut *REFUSALS.lock().unwrap_or_else(|e| e.into_inner()));
    if !refusals.is_empty() {
        let all: Vec<String> = refusals.iter().map(|(why, n)| format!("{:.2} {why}", f64::from(*n) / frames)).collect();
        tracing::info!("submissions refused for the card's steps, per frame: {}", all.join("; "));
    }
    let d: Vec<f64> = DONE.iter().map(|d| d.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "steps done on the card instead of waiting for flights, per frame (VICTORY_CARD_STEPS={}): {:.2} fills, {:.2} buffer \
         copies, {:.1} KB in {:.1} copies into the buffer between (VICTORY_CARD_STEPS_JOIN={}); {:.2} submissions refused \
         and waited",
        stage(),
        d[0],
        d[1],
        d[2] / 1024.0,
        READS.swap(0, Ordering::Relaxed) as f64 / frames,
        join_gap(),
        d[3],
    );
    let c: Vec<f64> = COPIED.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    if stage() >= 2 {
        tracing::info!(
            "card steps, copies done on the card read before they landed, per frame: {:.2} submissions refused for a refresh of another host copy, {:.2} for a read on the CPU",
            c[0],
            c[1],
        );
    }
    let served = SERVED.swap(0, Ordering::Relaxed) as f64 / frames;
    if placed_fills() {
        tracing::info!(
            "fills behind a copy at its place shown that copy's bytes on the card, per frame (VICTORY_PLACED_FILLS=1): {served:.2}"
        );
    }
    #[cfg(feature = "diagnostics")]
    {
        let noted = NOTED.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
        let mut noted: Vec<_> = noted.into_iter().collect();
        noted.sort_unstable_by_key(|(_, e)| std::cmp::Reverse(e.0));
        for ((len, from, to), (n, src, dst)) in noted.into_iter().take(5) {
            let n = n as f64 / frames;
            if to.1 == 0 {
                tracing::info!("done on the card, per frame: {n:.2} fills of {len:#x} bytes from the host copy of {:#x}+{:#x} (last {src:#x})", from.0, from.1);
            } else {
                tracing::info!(
                    "done on the card, per frame: {n:.2} copies of {len:#x} bytes from the host copy of {:#x}+{:#x} (last {src:#x}) \
                     to that of {:#x}+{:#x} (last {dst:#x})",
                    from.0,
                    from.1,
                    to.0,
                    to.1
                );
            }
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/host/card_steps.rs"]
mod tests;
