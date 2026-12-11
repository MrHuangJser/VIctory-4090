//! What the card's time goes to, by kind of list, in every run.
//!
//! The card's clock (`crate::host`) says how long the card had work of
//! ours, not which work. The timing run (`VICTORY_GPU_TIMING`) names every
//! title command but sends each list on its own, which changes the frame,
//! and it never timed the lists the layer adds for itself: the one that
//! brings copies in the card's memory up to date and hashes their pieces
//! again, and the one that compares pieces after a submission's lists.
//! Run 187's table left 64 ms a frame of card time unexplained beside
//! them (40 ms by the count outside timing runs); with draw windows off
//! the card is the frame's limit (run 225: 85 to 98 % busy), so that sum
//! decides what is worth changing.
//!
//! Here a list gets one timestamp where it begins and one where it ends,
//! both resolved into one read-back buffer by the list itself. The card
//! writes them when it gets there; a pair is read a second and a half
//! after it was recorded, when every flight of that time has long landed,
//! and its length goes to the totals by kind. So the frame-rate
//! line's card figures are of the frames of a moment ago: right for the
//! usual frame, not for placing one long frame.
//!
//! On by default in every build, diagnostics or not (it is the card's time by kind of list that
//! `VICTORY_GPU_TIMING` cannot give without changing the frame); `VICTORY_CARD_METER=0` turns it off. Two
//! queries and a resolve a list. The frame-rate line is followed by the
//! per-kind totals ([`line`]).

use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering::{Acquire, Relaxed, Release}};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

/// What a timed list is.
#[repr(u8)]
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    /// Ours: changed bytes go up to copies in the card's memory and their
    /// pieces are hashed again (`Host::card_before`).
    Sync = 0,
    /// Ours: the compare of the pieces a submission's shaders may have
    /// written, and the fetch of the flagged ones inside the flight.
    Check = 1,
    /// Every other host list: the title's own, our present copies.
    Lists = 2,
    /// Inside one of those: from where a pipeline is bound to where the
    /// next one is, or the list ends ([`begin_named`]).
    Pipeline = 3,
    /// Guest compute command lists running on the host `COMPUTE` queue
    /// (`VICTORY_ASYNC_COMPUTE=1`).
    ComputeLists = 4,
}

impl Kind {
    fn from_u8(v: u8) -> Kind {
        match v {
            0 => Kind::Sync,
            1 => Kind::Check,
            2 => Kind::Lists,
            4 => Kind::ComputeLists,
            _ => Kind::Pipeline,
        }
    }
}

/// Since the last frame-rate line: microseconds and lists of ours that bring
/// the card's copies up to date (sync), of ours that compare (check), of
/// every other host list (direct), of async compute lists, plus overlap/wall
/// union microseconds across direct and compute queues.
static TOTALS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];

/// Never-reset cumulative microseconds spent on the GPU inside our transfer/sync
/// lists (`Kind::Sync` + `Kind::Check`) for the 2 Hz HUD.
static HUD_XFER_CARD_US: AtomicU64 = AtomicU64::new(0);

/// Returns cumulative GPU microseconds spent in host transfer (`Sync` + `Check`) lists.
pub(crate) fn hud_xfer_card_us() -> u64 {
    HUD_XFER_CARD_US.load(Relaxed)
}

/// Pairs of timestamps in the ring.
const PAIRS: u32 = 32768;
/// A pair is read this long after it was recorded (ms).
const AFTER_MS: u64 = 1000;

/// A pair being recorded: its place in the ring, or none.
#[derive(Clone, Copy)]
pub(crate) struct Span(u32);

impl Span {
    pub(crate) const NONE: Span = Span(u32::MAX);
    /// For keeping in an atomic.
    pub(crate) fn raw(self) -> u32 {
        self.0
    }
    pub(crate) fn from_raw(raw: u32) -> Span {
        Span(raw)
    }
}

/// Immutable GPU timestamp query heap & read-back buffer shared lock-free across
/// every `victory-list-*`, `victory-send`, and `victory-check` thread.
struct QueryResources {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
    /// The read-back buffer's bytes, mapped for good.
    mapped: usize,
    /// Ticks a second of the direct queue's clock.
    frequency: u64,
    /// Ticks a second of the compute queue's clock (falls back to `frequency`).
    compute_frequency: u64,
    /// Epoch for lock-free millisecond timestamps per slot.
    epoch: std::time::Instant,
    /// Per-slot lock-free metadata ring indexed by `seq % PAIRS`.
    slots: Box<[Slot]>,
}

struct Slot {
    /// `0 = free`, `1 = recorded` (published with `Release` after `kind`/`recorded_ms`).
    state: AtomicU8,
    kind: AtomicU8,
    recorded_ms: AtomicU64,
}

// SAFETY: host D3D12 query heap and read-back buffer are free-threaded for
// disjoint query slots; `mapped` is read only by `collect()` after `AFTER_MS`.
unsafe impl Send for QueryResources {}
unsafe impl Sync for QueryResources {}

static RES: OnceLock<Option<QueryResources>> = OnceLock::new();
static WRITE_SEQ: AtomicU32 = AtomicU32::new(0);
static READ_SEQ: AtomicU32 = AtomicU32::new(0);

/// Frame-end collector state (touched once per frame in [`collect`], or on
/// [`begin_named`]/[`end_named`] only when `names_on()` is enabled).
struct CollectState {
    /// What the list of a pair mostly is ([`end_named`]), by place, until
    /// the pair is read.
    names: std::collections::HashMap<u32, String>,
    /// Since the last table: by name, the lists and their microseconds.
    by_name: std::collections::HashMap<String, (u64, u64)>,
    /// The same by pipeline ([`begin_named`]): the times it was bound and
    /// the microseconds until the next one was.
    by_pipeline: std::collections::HashMap<String, (u64, u64)>,
    /// Frames since the last table.
    frames: u64,
    /// What each place held when it was last read: a place the card has
    /// not written since (its list never ran) still holds that, and is
    /// not counted again.
    seen: Vec<(u64, u64)>,
}

static COLLECT: Mutex<Option<CollectState>> = Mutex::new(None);

/// Whether lists are timed.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var_os("VICTORY_CARD_METER") {
        Some(v) => v != "0",
        // On in every build: two timestamps and a resolve a list.
        None => true,
    })
}

/// Whether per-list pipeline-name tables are collected (`VICTORY_CARD_METER_NAMES=1`
/// or `VICTORY_CARD_METER_PIPELINES=1`; off by default to avoid per-bind
/// `String`/`BTreeSet` churn across ~460 lists/frame).
pub(crate) fn names_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        on()
            && (pipelines()
                || std::env::var_os("VICTORY_CARD_METER_NAMES").is_some_and(|v| v == "1"))
    })
}

fn resources() -> Option<&'static QueryResources> {
    RES.get_or_init(make).as_ref()
}

fn make() -> Option<QueryResources> {
    let host = crate::host::host()?;
    let device = &host.device;
    let mut heap: Option<ID3D12QueryHeap> = None;
    let mut back: Option<ID3D12Resource> = None;
    let readback = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: u64::from(PAIRS) * 16,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    // SAFETY: plain object creation; the buffer is mapped once and stays so.
    unsafe {
        device
            .CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: PAIRS * 2, NodeMask: 0 },
                &mut heap,
            )
            .ok()?;
        device
            .CreateCommittedResource(&readback, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut back)
            .ok()?;
        let (heap, back) = (heap?, back?);
        let mut mapped = std::ptr::null_mut();
        back.Map(0, None, Some(&mut mapped)).ok()?;
        let frequency = host.timestamp_frequency();
        if mapped.is_null() || frequency == 0 {
            return None;
        }
        let compute_frequency = match host.compute_timestamp_frequency() {
            0 => frequency,
            f => f,
        };
        tracing::info!(
            "the card's time is measured by kind of list, a timestamp where each list begins and ends (VICTORY_CARD_METER=0: not)"
        );
        let slots: Box<[Slot]> = (0..PAIRS)
            .map(|_| Slot {
                state: AtomicU8::new(0),
                kind: AtomicU8::new(0),
                recorded_ms: AtomicU64::new(0),
            })
            .collect();
        Some(QueryResources {
            heap,
            back,
            mapped: mapped as usize,
            frequency,
            compute_frequency,
            epoch: std::time::Instant::now(),
            slots,
        })
    }
}

/// For the frame-rate line, over `frames` frames: the card's time per frame
/// by kind of list, as read since the last line (of the frames a moment ago,
/// see the module's notes).
pub(crate) fn line(frames: f64) -> Option<f64> {
    if !on() {
        return None;
    }
    let [sync_us, syncs, check_us, checks, lists_us, lists, compute_us, compute_lists, overlap_us, wall_us] =
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9].map(|i| TOTALS[i].swap(0, Relaxed));
    let ms = |us: u64| us as f64 / 1e3 / frames;
    let lists_ms = ms(lists_us);
    let sync_ms = ms(sync_us);
    let check_ms = ms(check_us);
    if compute_lists > 0 {
        tracing::info!(
            "the card's time per frame by kind of list (card meter, read a second after the frames): {:.1} ms in the title's \
             {:.0} lists and our present copies, {:.1} ms in {:.0} of our lists that bring the card's copies up to date, \
             {:.1} ms in {:.0} of our compare lists, {:.2} ms in {:.1} async compute lists (overlap {:.2} ms, wall {:.2} ms)",
            lists_ms,
            lists as f64 / frames,
            sync_ms,
            syncs as f64 / frames,
            check_ms,
            checks as f64 / frames,
            ms(compute_us),
            compute_lists as f64 / frames,
            ms(overlap_us),
            ms(wall_us)
        );
        return Some(ms(wall_us));
    } else {
        tracing::info!(
            "the card's time per frame by kind of list (card meter, read a second after the frames): {:.1} ms in the title's \
             {:.0} lists and our present copies, {:.1} ms in {:.0} of our lists that bring the card's copies up to date, \
             {:.1} ms in {:.0} of our compare lists",
            lists_ms,
            lists as f64 / frames,
            sync_ms,
            syncs as f64 / frames,
            check_ms,
            checks as f64 / frames
        );
    }
    Some(lists_ms + sync_ms + check_ms)
}

/// A list of `kind` begins here: the first timestamp of a pair. Lock-free so
/// parallel command-list workers never serialize on `EndQuery`.
pub(crate) fn begin(list: &ID3D12GraphicsCommandList, kind: Kind) -> Span {
    if !on() {
        return Span::NONE;
    }
    let Some(res) = resources() else {
        return Span::NONE;
    };
    let read = READ_SEQ.load(Acquire);
    let seq = loop {
        let cur = WRITE_SEQ.load(Relaxed);
        // The ring must not come round to pairs that were not read yet.
        if cur.wrapping_sub(read) >= PAIRS - 64 {
            return Span::NONE;
        }
        if WRITE_SEQ
            .compare_exchange_weak(cur, cur.wrapping_add(1), Relaxed, Relaxed)
            .is_ok()
        {
            break cur;
        }
    };
    let pair = seq % PAIRS;
    let slot = &res.slots[pair as usize];
    slot.kind.store(kind as u8, Relaxed);
    slot.recorded_ms.store(res.epoch.elapsed().as_millis() as u64, Relaxed);
    slot.state.store(1, Release);
    // SAFETY: an open list and our lock-free immutable query heap.
    unsafe { list.EndQuery(&res.heap, D3D12_QUERY_TYPE_TIMESTAMP, pair * 2) };
    Span(pair)
}

/// The list ends here: the pair's second timestamp, and both go to the
/// read-back buffer when the card has run the list. Lock-free.
pub(crate) fn end(list: &ID3D12GraphicsCommandList, span: Span) {
    if span.0 == u32::MAX {
        return;
    }
    let Some(res) = RES.get().and_then(Option::as_ref) else {
        return;
    };
    // SAFETY: an open list, our heap and our read-back buffer, the pair's
    // own sixteen bytes of it.
    unsafe {
        list.EndQuery(&res.heap, D3D12_QUERY_TYPE_TIMESTAMP, span.0 * 2 + 1);
        list.ResolveQueryData(&res.heap, D3D12_QUERY_TYPE_TIMESTAMP, span.0 * 2, 2, &res.back, u64::from(span.0) * 16);
    }
}

/// Whether the card's time is also measured pipeline by pipeline inside the
/// title's lists (`VICTORY_CARD_METER_PIPELINES=1`; off by default: two
/// more queries and a resolve at every change of pipeline).
pub(crate) fn pipelines() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| on() && std::env::var_os("VICTORY_CARD_METER_PIPELINES").is_some_and(|v| v == "1"))
}

fn with_collect<R>(f: impl FnOnce(&mut CollectState) -> R) -> R {
    let mut guard = COLLECT.lock().unwrap_or_else(|e| e.into_inner());
    let state = guard.get_or_insert_with(|| CollectState {
        names: Default::default(),
        by_name: Default::default(),
        by_pipeline: Default::default(),
        frames: 0,
        seen: vec![(0, 0); PAIRS as usize],
    });
    f(state)
}

/// The pipeline `name` is bound on `list` here: the first timestamp of a
/// pair that [`end`] closes where the next pipeline is bound or the list
/// ends. What the card does between the two (the draws or dispatches of
/// that pipeline, and what the layer records around them) is that
/// pipeline's time in the table.
pub(crate) fn begin_named(list: &ID3D12GraphicsCommandList, name: &str) -> Span {
    let span = begin(list, Kind::Pipeline);
    if span.0 != u32::MAX {
        let owned = name.to_owned();
        with_collect(|c| {
            c.names.insert(span.0, owned);
        });
    }
    span
}

/// [`end`] for one of the title's lists, with what it mostly is: the
/// pipelines it binds (`names`, in order, as the list keeps them). Every
/// 256 frames (when `VICTORY_CARD_METER_NAMES=1` or `VICTORY_CARD_METER_PIPELINES=1`)
/// the card's time is logged by that name.
pub(crate) fn end_named(list: &ID3D12GraphicsCommandList, span: Span, names: &std::collections::BTreeSet<String>) {
    if span.0 == u32::MAX {
        return;
    }
    end(list, span);
    if names_on() {
        let name = name_of(names);
        with_collect(|c| {
            c.names.insert(span.0, name);
        });
    }
}

/// A list's name in the table: how many pipelines it binds and the first
/// two of them (the set is in the order of the names, so a pass has the
/// same name every frame).
fn name_of(names: &std::collections::BTreeSet<String>) -> String {
    let short = |n: &String| n.chars().take(60).collect::<String>();
    let mut first = names.iter();
    match (first.next(), first.next()) {
        (None, _) => "no pipeline (copies, clears, barriers)".to_string(),
        (Some(a), None) => format!("1 pipeline: {}", short(a)),
        (Some(a), Some(b)) => format!("{} pipelines: {} / {}", names.len(), short(a), short(b)),
    }
}

/// Microseconds between two timestamps of a clock of `frequency` ticks a
/// second; 0 if the second is not after the first (a pair the card has not
/// written, or a list that never ran).
fn micros(begin: u64, end: u64, frequency: u64) -> u64 {
    if end <= begin || frequency == 0 {
        return 0;
    }
    ((end - begin) as u128 * 1_000_000 / frequency as u128).min(10_000_000) as u64
}

/// The pairs recorded long enough ago are read and added to the totals the
/// frame-rate line prints ([`line`]). Called once a frame.
pub(crate) fn collect() {
    if !on() {
        return;
    }
    let Some(res) = RES.get().and_then(Option::as_ref) else {
        return;
    };
    let collect_names = names_on();
    with_collect(|m| {
        let now_ms = res.epoch.elapsed().as_millis() as u64;
        let mut read_seq = READ_SEQ.load(Relaxed);
        let write_seq = WRITE_SEQ.load(Acquire);
        let mut sync_us = 0u64;
        let mut syncs = 0u64;
        let mut check_us = 0u64;
        let mut checks = 0u64;
        let mut lists_us = 0u64;
        let mut lists = 0u64;
        let mut compute_us = 0u64;
        let mut compute_lists = 0u64;
        let mut direct_spans: Vec<(u64, u64)> = Vec::new();
        let mut compute_spans: Vec<(u64, u64)> = Vec::new();
        let same_clock = res.compute_frequency == res.frequency;
        while read_seq != write_seq {
            let pair = read_seq % PAIRS;
            let slot = &res.slots[pair as usize];
            if slot.state.load(Acquire) == 0 {
                break;
            }
            let at_ms = slot.recorded_ms.load(Relaxed);
            if now_ms.saturating_sub(at_ms) < AFTER_MS {
                break;
            }
            let kind = Kind::from_u8(slot.kind.load(Relaxed));
            slot.state.store(0, Release);
            read_seq = read_seq.wrapping_add(1);
            // SAFETY: the pair's sixteen bytes of the mapped read-back buffer;
            // the card wrote them long ago or never.
            let (begin, end) = unsafe {
                let p = (res.mapped as *const u64).add(pair as usize * 2);
                (p.read_volatile(), p.add(1).read_volatile())
            };
            if std::mem::replace(&mut m.seen[pair as usize], (begin, end)) == (begin, end) {
                continue;
            }
            let freq = if matches!(kind, Kind::ComputeLists) {
                res.compute_frequency
            } else {
                res.frequency
            };
            let us = micros(begin, end, freq);
            match kind {
                Kind::Sync => {
                    sync_us += us;
                    syncs += 1;
                    if same_clock && end > begin {
                        direct_spans.push((begin, end));
                    }
                }
                Kind::Check => {
                    check_us += us;
                    checks += 1;
                    if same_clock && end > begin {
                        direct_spans.push((begin, end));
                    }
                }
                Kind::Lists => {
                    lists_us += us;
                    lists += 1;
                    if same_clock && end > begin {
                        direct_spans.push((begin, end));
                    }
                    if collect_names && let Some(name) = m.names.remove(&pair) {
                        let e = m.by_name.entry(name).or_insert((0, 0));
                        e.0 += 1;
                        e.1 += us;
                    }
                }
                Kind::ComputeLists => {
                    compute_us += us;
                    compute_lists += 1;
                    if same_clock && end > begin {
                        compute_spans.push((begin, end));
                    }
                }
                Kind::Pipeline => {
                    if let Some(name) = m.names.remove(&pair) {
                        let e = m.by_pipeline.entry(name).or_insert((0, 0));
                        e.0 += 1;
                        e.1 += us;
                    }
                }
            }
        }
        READ_SEQ.store(read_seq, Release);
        if syncs > 0 {
            TOTALS[0].fetch_add(sync_us, Relaxed);
            TOTALS[1].fetch_add(syncs, Relaxed);
            HUD_XFER_CARD_US.fetch_add(sync_us, Relaxed);
        }
        if checks > 0 {
            TOTALS[2].fetch_add(check_us, Relaxed);
            TOTALS[3].fetch_add(checks, Relaxed);
            HUD_XFER_CARD_US.fetch_add(check_us, Relaxed);
        }
        if lists > 0 {
            TOTALS[4].fetch_add(lists_us, Relaxed);
            TOTALS[5].fetch_add(lists, Relaxed);
        }
        if compute_lists > 0 {
            TOTALS[6].fetch_add(compute_us, Relaxed);
            TOTALS[7].fetch_add(compute_lists, Relaxed);
            if same_clock && !compute_spans.is_empty() {
                let d_ticks = union_ticks(&mut direct_spans);
                let c_ticks = union_ticks(&mut compute_spans);
                direct_spans.extend_from_slice(&compute_spans);
                let w_ticks = union_ticks(&mut direct_spans);
                let ov_ticks = d_ticks.saturating_add(c_ticks).saturating_sub(w_ticks);
                TOTALS[8].fetch_add(micros(0, ov_ticks, res.frequency), Relaxed);
                TOTALS[9].fetch_add(micros(0, w_ticks, res.frequency), Relaxed);
            }
        }
        if collect_names {
            m.frames += 1;
            if m.frames >= 256 {
                let frames = m.frames as f64;
                let mut table: Vec<(String, (u64, u64))> = m.by_name.drain().collect();
                table.sort_by_key(|&(_, (_, us))| std::cmp::Reverse(us));
                let all: u64 = table.iter().map(|&(_, (_, us))| us).sum();
                tracing::info!(
                    "card time of the title's lists by what they bind, per frame over {} frames: {:.1} ms in {:.0} lists of {} kinds; the largest follow",
                    m.frames,
                    all as f64 / 1e3 / frames,
                    table.iter().map(|&(_, (n, _))| n).sum::<u64>() as f64 / frames,
                    table.len()
                );
                for (name, (n, us)) in table.into_iter().take(24) {
                    tracing::info!("  card {:6.2} ms a frame in {:5.1} lists: {name}", us as f64 / 1e3 / frames, n as f64 / frames);
                }
                if !m.by_pipeline.is_empty() {
                    let mut table: Vec<(String, (u64, u64))> = m.by_pipeline.drain().collect();
                    table.sort_by_key(|&(_, (_, us))| std::cmp::Reverse(us));
                    let all: u64 = table.iter().map(|&(_, (_, us))| us).sum();
                    tracing::info!(
                        "card time by pipeline (from where it is bound to where the next is), per frame over {} frames: {:.1} ms in {:.0} bindings of {} pipelines; the largest follow",
                        m.frames,
                        all as f64 / 1e3 / frames,
                        table.iter().map(|&(_, (n, _))| n).sum::<u64>() as f64 / frames,
                        table.len()
                    );
                    for (name, (n, us)) in table.into_iter().take(48) {
                        tracing::info!(
                            "  pipeline {:6.2} ms a frame in {:6.1} bindings ({:7.1} us each): {name}",
                            us as f64 / 1e3 / frames,
                            n as f64 / frames,
                            us as f64 / n.max(1) as f64
                        );
                    }
                }
                m.frames = 0;
            }
        }
    });
}

/// Total covered tick duration of a set of `[begin, end]` timestamp intervals.
fn union_ticks(spans: &mut [(u64, u64)]) -> u64 {
    if spans.is_empty() {
        return 0;
    }
    spans.sort_unstable_by_key(|&(b, _)| b);
    let mut total = 0u64;
    let (mut cur_b, mut cur_e) = spans[0];
    for &(b, e) in &spans[1..] {
        if b <= cur_e {
            cur_e = cur_e.max(e);
        } else {
            total = total.saturating_add(cur_e.saturating_sub(cur_b));
            cur_b = b;
            cur_e = e;
        }
    }
    total.saturating_add(cur_e.saturating_sub(cur_b))
}

#[cfg(test)]
#[path = "../tests/unit/cardmeter.rs"]
mod tests;
