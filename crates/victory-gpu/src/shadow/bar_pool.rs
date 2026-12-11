//! VRAM card-buffer budgets, BAR heap pooling, and window card-room accounting.

use super::*;

/// Whether 4 KiB AVX2 diff-copy is enabled for guarded (`ww=0`) carded shadows
/// (`VICTORY_GUARD_DIFF_COPY`, default on via `toggled!`).
pub(crate) fn guard_diff_copy() -> bool {
    crate::toggled!("VICTORY_GUARD_DIFF_COPY")
}

/// Whether the host copies of big title buffers are in the card's own
/// memory (on by default since run 75 showed it holds: the BVH skinning
/// list went from 50.5 to 4.5 ms on the card; `VICTORY_CARD_BUFFERS=0`
/// keeps every copy in the PC's memory, as before. Read when a copy is
/// made, so it takes a fresh start).
///
/// Every host copy was a buffer in the PC's memory that the card reads
/// and writes over the bus, so that our code can fill it and compare it.
/// The title's shaders read almost all their buffer data from a few big
/// title buffers (in the gameplay frame of run 69, 190-330 MB of distinct
/// ranges of the 174 MB heap per list against 0-13 MB elsewhere), and a
/// skinning dispatch of ONE group of 32 threads took 1.8 ms on the card
/// (run 70): the time of some 170 loads one after the other, not of the
/// arithmetic.
///
/// With the switch, a title buffer of [`card_limits`]' size or more has two
/// sides. Shaders see `Shadow::buffer`, in the card's memory. The CPU's
/// side (`Card::staging`, what `Shadow::data` maps) takes title memory as
/// before, and the ranges that changed in it are copied to the card's side
/// before each submission (`Host::card_before`). What shaders wrote is
/// found on the card: after the submission's lists a compute pass of ours
/// compares each declared range, by 64 KiB piece, with the card side's
/// bytes from before (`Card::before`), and only the pieces that differ are
/// fetched and merged into title memory, byte by byte as
/// [`Shadow::copy_back`] does (`Host::card_back`, [`Shadow::card_merge`]).
/// No snapshot is taken and nothing is compared on the CPU for such a copy.
///
/// What it assumes is what [`keeps`] assumes: shaders write a copy only in
/// ranges declared as written. A write outside them is seen by later
/// shaders, as before, and goes back to the title the next time a declared
/// range holds its piece (before: never).
pub(crate) fn cards() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_BUFFERS").is_none_or(|v| v != "0"))
}

/// Default `(min_mb, max_mb)` for [`card_limits`] chosen from the adapter's
/// local VRAM budget (`DXGI_QUERY_VIDEO_MEMORY_INFO.Budget`), in bytes.
///
/// - Unknown (`None`, e.g. WARP): `(16, 512)` MiB.
/// - `<= 12 GiB` (8–12 GB cards, whose WDDM budget is below 12 GiB): 16 MiB,
///   and 18% of the budget between 512 and 2048 MiB. At 512 an RTX 4070
///   SUPER (budget 11,229 MB) kept 592 MB of copies on the card and 5.7 GB in
///   the PC's memory, which its shaders read over the bus: the opening
///   cutscene's six heaviest compute passes took 42, 32, 27, 22, 19 and 19 ms
///   and the card was 97% busy at 3 fps; at 2048 (1,979 MB on the card) the
///   three heaviest took 0.19, 0.25 and 0.41 ms, all of the title's commands
///   27-44 ms a frame, and the release build ran gameplay at 21-25 fps
///   (2026-11-26, logs coolfox-20261126-134258 / -140021 / -140546).
/// - `> 12 GiB` and `< 20 GiB` (16 GB cards, whose WDDM budget is typically
///   ~13.5–15.2 GiB): `(1, 2048)` MiB. It was `(4, 2048)`: on the RTX 5080
///   (budget 15,209 MB) the play run of 2026-11-26 made 57 copies in the
///   card's memory (925 MB of 2,048, none turned down for room), while the
///   CPU snapshotted 93-96 MB a frame and compared 105-132 MB, 82-100 MB of
///   it in copies of 1 to 4 MiB. Run play-b (50ca4bf41) named the top ones:
///   two copies of 2 MiB compared 4.8 times a frame, 10.1 MB each, with
///   0.03 MB and nothing written back, and two of 3.75 MiB twice a frame.
///   On the card those are a compute pass and a fetch of the pieces that
///   changed. `VICTORY_CARD_BUFFERS_MIN_MB=4` is the old line.
/// - `>= 20 GiB` (24–32+ GB cards): `(1, (budget_mb / 4).min(8192))` MiB,
///   capping at 25% of local budget (at most 8 GiB) so the copies
///   still leave headroom for textures and render targets.
pub(super) fn default_card_limits_mb(local_vram_budget: Option<u64>) -> (u64, u64) {
    let Some(budget_bytes) = local_vram_budget else {
        return (16, 512);
    };
    let budget_mb = budget_bytes >> 20;
    const TWELVE_GIB_MB: u64 = 12 * 1024;
    const TWENTY_GIB_MB: u64 = 20 * 1024;
    if budget_mb <= TWELVE_GIB_MB {
        // Half a MiB, not sixteen: the copies between half a MiB and sixteen are most of what the
        // CPU searches for shader writes, and the line that counts them says so ("N MB in copies of
        // 1 MiB or more"). On an RTX 5070 Ti Laptop (budget 11,176 MB) at Series X in the dense
        // city the search is 377 MB a frame at 16, which costs 470.4 ms a frame, and 14.7 MB at
        // 0.5, which costs 188.6: eight draw-matched windows, and a 480 s soak at 181.2 median with
        // P90 at 188.4, VRAM 8.1 of 10.7 GB. The bytes the card keeps grow; the budget here caps
        // them and the CPU keeps what does not fit, so this only moves work off the CPU.
        // The floor `resolve_card_limits` applies is what sets this, so 0 says "half a MiB".
        (0, (budget_mb * 18 / 100).clamp(512, 2048))
    } else if budget_mb < TWENTY_GIB_MB {
        (1, 2048)
    } else {
        (1, (budget_mb / 4).min(8192))
    }
}

/// Resolve `(min_bytes, max_bytes)` from the adapter's local VRAM budget and
/// optional explicit MiB overrides from `VICTORY_CARD_BUFFERS_MIN_MB` /
/// `VICTORY_CARD_BUFFERS_MB`.
pub(super) fn resolve_card_limits(
    local_vram_budget: Option<u64>,
    min_mb_override: Option<u64>,
    max_mb_override: Option<u64>,
) -> (u64, u64) {
    const MIB: u64 = 1 << 20;
    let (default_min_mb, default_max_mb) = default_card_limits_mb(local_vram_budget);
    // Half a MiB is the smallest copy worth handing to the card: below that the per-copy
    // bookkeeping costs more than the search it saves.
    let min_bytes = min_mb_override
        .unwrap_or(default_min_mb)
        .saturating_mul(MIB)
        .max(512 << 10);
    let max_bytes = max_mb_override.unwrap_or(default_max_mb).saturating_mul(MIB);
    (min_bytes, max_bytes)
}

/// The smallest title buffer whose copy goes to the card's memory, and the
/// most bytes of such copies (their "before" twins not counted: a copy
/// shaders write takes its size twice), both in bytes:
/// `VICTORY_CARD_BUFFERS_MIN_MB` and `VICTORY_CARD_BUFFERS_MB`.
/// Defaults scale with the adapter's local VRAM budget (16 MiB / 512 MiB on
/// `<= 12 GiB` budgets, 1 MiB / 2048 MiB on 16 GB cards, 1 MiB / up to 8192 MiB
/// on `>= 20 GiB` budgets), and explicit env vars always override.
pub(super) fn card_limits() -> (u64, u64) {
    static LIMITS: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    *LIMITS.get_or_init(|| {
        let env_mb = |name: &str| std::env::var(name).ok().and_then(|v| v.trim().parse::<u64>().ok());
        let vram_budget = crate::host::host().and_then(|h| h.video_memory()).map(|[budget, ..]| budget);
        let (mut min_bytes, max_bytes) = resolve_card_limits(
            vram_budget,
            env_mb("VICTORY_CARD_BUFFERS_MIN_MB"),
            env_mb("VICTORY_CARD_BUFFERS_MB"),
        );
        // `VICTORY_CARD_BUFFERS_MIN_KB` (after fxceless c36971b2) says the
        // least size in KiB, so that it can go under 1 MiB: 64 is every title
        // buffer. Copies under 1 MiB are nearly all there are and few bytes;
        // in the PC's memory every load, store and atomic a shader does on
        // them crosses the bus.
        if let Some(kib) = std::env::var("VICTORY_CARD_BUFFERS_MIN_KB").ok().and_then(|v| v.trim().parse::<u64>().ok())
            && kib > 0
        {
            min_bytes = kib << 10;
        } else if !cfg!(test) && env_mb("VICTORY_CARD_BUFFERS_MIN_MB").is_none() {
            // Production default: card-copy buffers from 64 KiB up so small
            // shader-written buffers stay in VRAM instead of crossing PCIe.
            min_bytes = 64 << 10;
        }
        tracing::info!(
            vram_budget_mb = vram_budget.map(|b| b >> 20),
            card_buffers_min_kb = min_bytes >> 10,
            card_buffers_max_mb = max_bytes >> 20,
            "card buffer limits"
        );
        (min_bytes, max_bytes)
    })
}

/// Bytes alive of copies' card sides, and of their "before" twins.
pub(super) static CARD_BYTES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Title buffers big enough for a copy in the card's memory that were
/// turned down for want of room, since the start, and their bytes: their
/// copies stay in the PC's memory for as long as the title keeps the
/// buffers, so no room is kept for them any more.
pub(super) static CARD_REFUSED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The bytes of the card's memory the texture queue leaves free for card
/// copies of title buffers not made yet: 0 without card copies.
pub(crate) fn card_room_kept() -> u64 {
    if !cards() {
        return 0;
    }
    // Not more than such copies came to in any session, whatever they may
    // come to: on a card of 24 GB a quarter of its budget was kept for them,
    // 5 GB that never came (941 MB in 97 copies after fifteen minutes), and
    // no texture was made any more with 5 GB of the card free (session
    // play-1125-0127: 1,453 passes refused, the ground and people black).
    const SEEN: u64 = 1 << 30;
    card_limits().1.min(SEEN).saturating_sub(CARD_BYTES[0].load(Ordering::Relaxed) + CARD_REFUSED[1].load(Ordering::Relaxed))
}

/// The copies in the card's memory.
pub(super) static CARDED: Mutex<Vec<std::sync::Weak<Shadow>>> = Mutex::new(Vec::new());

/// The copies in the card's memory whose `touched` was set since
/// [`card_dirty`] last took them (a copy may be on it twice). Before, each
/// submission looked at every copy (some 3,900 in the first gameplay area,
/// about 28 submissions a frame) to find the few dozen with changes.
pub(super) static TOUCHED: Mutex<Vec<std::sync::Weak<Shadow>>> = Mutex::new(Vec::new());

/// `shadow`, just made with a card side, is noted among the copies in the
/// card's memory; the copies let go are dropped from the list once it has
/// doubled since that was last done.
pub(super) fn carded(shadow: &Arc<Shadow>) {
    static KEPT: AtomicUsize = AtomicUsize::new(0);
    let Some(card) = &shadow.card else {
        return;
    };
    let _ = card.me.set(Arc::downgrade(shadow));
    let mut carded = CARDED.lock().unwrap_or_else(|e| e.into_inner());
    carded.push(Arc::downgrade(shadow));
    if carded.len() >= 2 * KEPT.load(Ordering::Relaxed).max(1024) {
        carded.retain(|weak| weak.strong_count() > 0);
        KEPT.store(carded.len(), Ordering::Relaxed);
    }
}

/// Since the last frame line: bytes copied to card sides and the ranges
/// they were; pieces compared on the card, pieces fetched and their
/// bytes; the waits for the card the fetches added and their microseconds.
pub(crate) static CARD_STATS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

pub(crate) fn live_span_bytes() -> u64 {
    CARD_BYTES[0].load(Ordering::Relaxed)
        + WINDOW_CARD_BYTES.load(Ordering::Relaxed)
        + ARENA_CARD_BYTES.load(Ordering::Relaxed)
        + WINDOW_MAPPED_BYTES.load(Ordering::Relaxed)
}

/// Live shadow bytes residing in PC / shared memory (non-carded buffers,
/// loose windows, and spilled arenas).
pub(crate) fn pc_span_bytes() -> u64 {
    LIVE[1].load(Ordering::Relaxed).saturating_sub(live_span_bytes())
}

/// [`CARD_STATS`], taken; then the copies in the card's memory, their
/// bytes and their "before" twins' bytes.
pub(crate) fn card_stats() -> [u64; 10] {
    let mut out = [0u64; 10];
    for (i, stat) in CARD_STATS.iter().enumerate() {
        out[i] = stat.swap(0, Ordering::Relaxed);
    }
    out[7] = CARDED.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|w| w.strong_count() > 0).count() as u64;
    out[8] = CARD_BYTES[0].load(Ordering::Relaxed)
        + WINDOW_CARD_BYTES.load(Ordering::Relaxed)
        + ARENA_CARD_BYTES.load(Ordering::Relaxed)
        + WINDOW_MAPPED_BYTES.load(Ordering::Relaxed);
    out[9] = CARD_BYTES[1].load(Ordering::Relaxed);
    out
}

/// The bytes of the hashes kept on the card for a copy of `size` bytes: 16
/// for each 64 KiB piece (a copy that does not start on a piece boundary
/// has one piece more).
pub(crate) fn card_hash_bytes(size: u64) -> u64 {
    (size / PIECE as u64 + 2) * 16
}

pub(super) fn card_copy_size_allowed(size: u64, least: u64) -> bool {
    size >= least && size < 1 << 30
}

pub(super) fn reserve_card_copy_bytes(bytes: &AtomicU64, size: u64, most: u64) -> bool {
    if bytes.fetch_add(size, Ordering::Relaxed) + size > most {
        bytes.fetch_sub(size, Ordering::Relaxed);
        return false;
    }
    true
}

/// A buffer of `size` bytes in the card's memory for a title buffer's
/// copy, if the copy is to be there: [`cards`] is on, the size is within
/// [`card_limits`] and below 1 GiB (the compare counts in 32 bits), and the
/// host has what it takes (`Host::card_ready`).
pub(super) fn card_for(size: u64) -> Option<ID3D12Resource> {
    if !cards() {
        return None;
    }
    let (least, most) = card_limits();
    if !card_copy_size_allowed(size, least) {
        return None;
    }
    let host = host()?;
    if !host.card_ready() {
        return None;
    }
    crate::ahead::want_card();
    // The texture queue keeps this copy's room free, so the copy may go up
    // to 97 hundredths of the budget.
    let hundredths = 97;
    if let Some([budget, used, ..]) = host.video_memory()
        && used + size > budget / 100 * hundredths
    {
        // Said, with the numbers it was decided by: run 193 made 31 copies
        // of 95 and no line named the others. The first 64, then every
        // 32nd.
        let n = CARD_REFUSED[0].fetch_add(1, Ordering::Relaxed) + 1;
        let bytes = CARD_REFUSED[1].fetch_add(size, Ordering::Relaxed) + size;
        if n <= 64 || n.is_multiple_of(32) {
            tracing::info!(
                "no card copy for a title buffer of {} KiB: the card has {} MB in use of a budget of {} MB and a copy is made up to \
                 {} MB; the copies made hold {} MB of at most {} MB; {} buffers turned down so far ({} MB), frame {}",
                size >> 10,
                used >> 20,
                budget >> 20,
                (budget / 100 * hundredths) >> 20,
                CARD_BYTES[0].load(Ordering::Relaxed) >> 20,
                most >> 20,
                n,
                bytes >> 20,
                crate::frame::current()
            );
        }
        return None;
    }
    if !reserve_card_copy_bytes(&CARD_BYTES[0], size, most) {
        return None;
    }
    // (one made ahead, if it is of that size and one is in store: `crate::ahead`)
    let ahead = if size == crate::ahead::SIZE { crate::ahead::card() } else { None };
    let buffer = ahead.or_else(|| host.uav_buffer(size));
    if buffer.is_none() {
        CARD_BYTES[0].fetch_sub(size, Ordering::Relaxed);
    }
    buffer
}

/// The most bytes of windows outside buffers whose copies go to the card's
/// memory (`VICTORY_CARD_WINDOWS_MB`; 0, the default, none).
///
/// Windows are two thirds of the PC memory the card shares (run 104: 861
/// windows, 3,552 MB of 5,400), and every draw that takes vertices, indices
/// or constants from the title's own allocator reads them over the bus.
/// Shaders write none of them (run 91: "0.0 MB compared in 0 ranges of
/// windows"), so a window on the card needs only what a card copy has
/// already: the CPU's side takes title memory as before, and what changed
/// in it goes up before each submission. No hashes, no compare, no fetch,
/// unless a shader does declare a write to it one day.
///
/// A window goes to the card while there is room under this number and
/// while the card's use is under [`window_line`] and the card has room
/// ([`crate::resource::card_copy_fits`]): textures keep their room, and once
/// they have filled the card later windows stay where they are. The CPU's
/// side stays in the PC's memory, so the memory shared with the card does
/// not shrink by this alone; what moves is what shaders read.
///
/// Unset, it follows the card's budget ([`default_window_card_mb`]).
pub(super) fn window_card_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        let asked = std::env::var("VICTORY_CARD_WINDOWS_MB").ok().and_then(|v| v.trim().parse::<u64>().ok());
        let budget = || crate::host::host().and_then(|h| h.video_memory()).map(|[budget, ..]| budget);
        let mb = asked.unwrap_or_else(|| default_window_card_mb(budget()));
        tracing::info!(window_card_mb = mb, asked = asked.is_some(), "card room for windows");
        mb << 20
    })
}

/// The default of [`window_card_most`], in MiB, from the card's budget in
/// bytes: none when it is not known; 9% of it, at most 1024 MiB, from 8 GiB
/// on. 1024 on an RTX 4070 SUPER (budget 11,229 MB), with the copies of title
/// buffers at 2048 ([`default_card_limits_mb`]), moved the reads of the
/// title's allocator off the bus: the release build's gameplay went from
/// 3 to 21-25 fps (2026-11-26, log coolfox-20261126-140546).
///
/// Above 12 GiB, in the bands of [`default_card_limits_mb`], 2560 MiB (16 GB
/// cards) and from 20 GiB 5120 MiB (24 GB and more), as the 16 and 24 GB
/// tiers of crossducking/RAZDA4A-XEN (76b5813) have them. The windows came
/// to 3,552 MB in run 104, and the pages of title memory by address count
/// under this number too ([`by_address`]), so 1024 left most windows of a
/// 16 GB card in the PC's memory.
pub(super) fn default_window_card_mb(local_vram_budget: Option<u64>) -> u64 {
    match local_vram_budget.map(|b| b >> 20) {
        Some(mb) if mb >= 20 * 1024 => 5120,
        Some(mb) if mb > 12 * 1024 => 2560,
        Some(mb) if mb >= 8 * 1024 => (mb * 9 / 100).min(1024),
        _ => 0,
    }
}

/// The share of the card's budget, in percent, that [`window_line`] starts
/// from: `VICTORY_CARD_WINDOWS_PERCENT` (50 to 97) if set, else
/// [`default_window_card_percent`] of `budget`.
pub(super) fn window_card_percent(budget: u64) -> u64 {
    static SET: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    SET.get_or_init(|| {
        std::env::var("VICTORY_CARD_WINDOWS_PERCENT")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|percent| percent.clamp(50, 97))
    })
    .unwrap_or_else(|| default_window_card_percent(budget))
}

/// The default of [`window_card_percent`] for a budget of `budget` bytes:
/// 80 up to 12 GiB, as before; 89 above that and 91 from 20 GiB, as the 16
/// and 24 GB tiers of crossducking/RAZDA4A-XEN (76b5813) have them.
pub(super) fn default_window_card_percent(budget: u64) -> u64 {
    match budget >> 20 {
        mb if mb >= 20 * 1024 => 91,
        mb if mb > 12 * 1024 => 89,
        _ => 80,
    }
}

/// The card's use, in bytes of a budget of `budget`, up to which a window
/// goes to the card: `percent` of the budget less `kept`, what the texture
/// queue keeps free for card copies of title buffers and for render targets
/// not made yet ([`card_room_kept`], `resource::targets_room_kept`), and
/// not over `cap`, the texture queue's own line (`resource::room_line`);
/// never under four fifths of the budget (or `percent` of it, if less), the
/// line windows had before. A line of 89 % with nothing kept takes the room
/// of the targets the world makes in its first frame, which are made with
/// no room test; once they are made and that room is given up, windows have
/// all of it. The cap keeps what play leaves free for frame generation
/// (`VICTORY_TEXTURE_ROOM_PERCENT` 86 or 80, 1.5 to 2 GB) free of windows
/// too.
pub(super) fn window_line(budget: u64, percent: u64, kept: u64, cap: u64) -> u64 {
    let share = |percent: u64| budget / 100 * percent;
    share(percent).saturating_sub(kept).min(cap).max(share(percent.min(80)))
}

/// Bytes alive of windows' card sides ([`window_card_most`]).
pub(super) static WINDOW_CARD_BYTES: AtomicU64 = AtomicU64::new(0);

/// Bytes alive of the card sides of ray-tracing arenas of title memory by address
/// ([`by_address`]), held to their own most, not to [`window_card_most`]: they once were added to
/// [`WINDOW_CARD_BYTES`] and took the windows' room.
pub(super) static ARENA_CARD_BYTES: AtomicU64 = AtomicU64::new(0);

/// Bytes alive of arenas whose card side is in the PC's memory instead.
pub(super) static ARENA_SPILLED_BYTES: AtomicU64 = AtomicU64::new(0);

/// The most [`ARENA_CARD_BYTES`] may come to: 4 GiB unless `VICTORY_MEMORY_CARD_MB` says otherwise.
pub(super) fn arena_card_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        let mb = std::env::var("VICTORY_MEMORY_CARD_MB").ok().and_then(|v| v.trim().parse::<u64>().ok());
        mb.unwrap_or(4096) << 20
    })
}

/// `(on the card, in the PC's memory, at most on the card)`, in bytes, of the arenas alive.
pub(crate) fn arena_bytes() -> (u64, u64, u64) {
    (ARENA_CARD_BYTES.load(Ordering::Relaxed), ARENA_SPILLED_BYTES.load(Ordering::Relaxed), arena_card_most())
}

/// Adds `len` to `counter` if the sum stays within `most`; otherwise leaves it as it was.
pub(super) fn take_under(counter: &AtomicU64, len: u64, most: u64) -> bool {
    if counter.fetch_add(len, Ordering::Relaxed) + len > most {
        counter.fetch_sub(len, Ordering::Relaxed);
        return false;
    }
    true
}

/// A buffer in the card's memory for a window of `size` bytes, if it is to
/// be there ([`window_card_most`]).
pub(super) fn window_card_for(size: u64) -> Option<ID3D12Resource> {
    window_room_for(size)
}

/// The most bytes of windows outside buffers that lie in the card's memory
/// and are filled by the CPU through the bus (`VICTORY_WINDOWS_BAR_MB`; 0, the
/// default, none): one buffer (`D3D12_HEAP_TYPE_GPU_UPLOAD`), no CPU's side, no
/// copy to send and no list of changes, unlike [`window_card_most`]. The CPU
/// only writes them, as no shader is declared to write a window; if one were,
/// its snapshot and compare would read through the bus, right but slow. In a
/// captured frame the lists take 26 ms of the card instead of 29, the frame 32
/// instead of 36; filling them costs the CPU what it did.
///
/// Windows go there while a fifth of the card's budget is free, as with
/// [`window_room_for`], which this comes before.
/// Default `VICTORY_WINDOWS_BAR_MB` (in MiB) when `VICTORY_WC_BAR` is active on
/// a non-small host: `9,216 MiB` on `>= 20 GiB` VRAM GPUs (e.g. RTX 4090 / 4090 D)
/// so peak 360-deg streaming bursts (`~6.5–7.2 GiB`) stay inside `BarHeapPool`
/// instead of spilling into two-sided `window_card_for` (`file_cpu` NTFS churn +
/// `card_sync`/`relay`), and `6,144 MiB` on smaller cards (`alloc_bar_window_placed`
/// still hard-caps VRAM usage at 80% of budget).
pub(super) fn default_wc_bar_window_mb(local_vram_budget: Option<u64>) -> u64 {
    match local_vram_budget.map(|b| b >> 20) {
        Some(mb) if mb >= 20 * 1024 => 9216,
        _ => 6144,
    }
}

pub(super) fn window_mapped_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        // Unset: 4096 when the shared budget is small and card memory can be
        // mapped; else 3072 on a small host, by itself: Windows lets a card
        // share at most half the RAM, and the windows filled that on a 16 GB
        // PC (RTX 3060) about a minute into the world: `0x8007000E` on a host
        // command list, then a driver fault (issue #1520; PR #6, the
        // launcher's auto of 85a529b, lost when the script became a shim).
        // An explicit `VICTORY_WINDOWS_BAR_MB` (0 included) decides as before.
        // Bigger machines keep it off, as before.
        let unset = if crate::residency::shared_is_small() {
            4096
        } else if crate::residency::small_host_ram() {
            3072
        } else if !cfg!(test) && wc_bar_env().is_some_and(|v| v != "0") {
            let budget = crate::host::host().and_then(|h| h.video_memory()).map(|[b, ..]| b);
            default_wc_bar_window_mb(budget)
        } else {
            0
        };
        std::env::var("VICTORY_WINDOWS_BAR_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(unset) << 20
    })
}

/// Bytes alive of windows in card memory the CPU maps.
pub(super) static WINDOW_MAPPED_BYTES: AtomicU64 = AtomicU64::new(0);

/// Suballocation of loose `GPU_UPLOAD` BAR windows inside 12 MiB `ID3D12Heap`s
/// (`VICTORY_BAR_WINDOW_HEAP`, default on via `toggled!`). `12 MiB` =
/// `LCM(4, 6 MiB)` packs both `4 MiB` and `6 MiB` (`WINDOW + reach`) windows
/// with 0% waste while reclaiming empty heaps 2× finer than `24 MiB` and 5.3×
/// finer than `64 MiB`.
pub(super) const BAR_HEAP_BYTES: u64 = 12 << 20;
pub(super) const BAR_HEAP_ALIGN: u64 = 64 << 10;
/// Cap prewarmed spare BAR heaps to `4` (48 MiB, async-prewarmed on
/// `victory-bar-heaps`).
pub(super) const BAR_SPARE_HEAPS_MAX: usize = 4;
/// Minimum idle duration (10 s) before a Green-zone empty BAR heap block or
/// idle `cached_slots` entry is drained/released back to Windows.
pub(super) const BAR_EMPTY_IDLE_MS: u64 = 10_000;
/// Maximum empty BAR heap bytes released per Green-zone sweep (`64 MiB` = up to
/// `5 × 12 MiB` blocks), preserving the original `64 MiB/sweep` drain rate after
/// shrinking `BAR_HEAP_BYTES` from `64 -> 12 MiB`.
pub(super) const BAR_TRIM_BYTES_PER_SWEEP: u64 = 64 << 20;

pub(super) fn bar_window_heap_enabled() -> bool {
    crate::toggled!("VICTORY_BAR_WINDOW_HEAP")
}

pub(super) struct SendHeap(windows::Win32::Graphics::Direct3D12::ID3D12Heap);

// SAFETY: D3D12 `ID3D12Heap` is a free-threaded COM object.
unsafe impl Send for SendHeap {}
// SAFETY: D3D12 `ID3D12Heap` is a free-threaded COM object.
unsafe impl Sync for SendHeap {}

/// A retired, already-placed and persistently-mapped unique `ID3D12Resource`
/// cached inside its [`BarHeapBlock`] so steady-state reuse of identical-sized
/// BAR loose windows (`4 MiB` / `6 MiB`) executes 0 `CreatePlacedResource` and
/// 0 `ID3D12Resource::Map` (`DxgkLock2`) calls.
pub(super) struct CachedBarSlot {
    pub(super) offset: u64,
    pub(super) len: u64,
    pub(super) prezeroed: bool,
    pub(super) cached_at_ms: u64,
    pub(super) buffer: ID3D12Resource,
    pub(super) data: usize,
}

// SAFETY: `ID3D12Resource` is free-threaded and `data` is its uniquely owned
// persistent CPU mapping while parked inside `BAR_HEAPS`.
unsafe impl Send for CachedBarSlot {}

pub(super) struct BarHeapSlot {
    pub(super) heap_id: u64,
    pub(super) _heap: Arc<SendHeap>,
    pub(super) offset: u64,
    pub(super) len: u64,
    pub(super) prezeroed: bool,
    /// Populated only inside `Shadow::drop` (never while `Shadow` is live,
    /// preserving `host::references(&shadow.buffer) == 1`) so `BarHeapSlot::drop`
    /// returns the already-mapped unique `ID3D12Resource` to `BAR_HEAPS`.
    pub(super) cached: Option<(ID3D12Resource, usize)>,
}

// SAFETY: `BarHeapSlot::cached` holds a free-threaded `ID3D12Resource` and its
// persistent mapped address.
unsafe impl Send for BarHeapSlot {}

impl Drop for BarHeapSlot {
    fn drop(&mut self) {
        bar_heap_free(self.heap_id, self.offset, self.len, self.prezeroed, self.cached.take());
    }
}

pub(super) struct BarHeapBlock {
    pub(super) id: u64,
    pub(super) heap: Arc<SendHeap>,
    pub(super) size: u64,
    pub(super) bump: u64,
    /// `(offset, len, prezeroed)` free spans sorted by `offset`.
    pub(super) free: Vec<(u64, u64, bool)>,
    /// Retired exact-size placed+mapped unique `ID3D12Resource` slots ready for
    /// instant zero-`Map` reuse.
    pub(super) cached_slots: Vec<CachedBarSlot>,
    pub(super) in_use: u64,
    /// `host::now_ms()` when `in_use` dropped to `0` (`0` while non-empty).
    pub(super) empty_since_ms: u64,
}

impl BarHeapBlock {
    pub(super) fn alloc_cached(&mut self, len: u64) -> Option<(u64, bool, ID3D12Resource, *mut u8)> {
        let pos = self.cached_slots.iter().position(|s| s.len == len)?;
        let slot = self.cached_slots.swap_remove(pos);
        self.in_use += len;
        self.empty_since_ms = 0;
        Some((slot.offset, !slot.prezeroed, slot.buffer, slot.data as *mut u8))
    }

    pub(super) fn can_fit_direct(&self, len: u64) -> bool {
        self.bump + len <= self.size || self.free.iter().any(|&(_, flen, _)| flen >= len)
    }

    /// Pure check: whether coalescing `free` + `cached_slots` + tail bump can
    /// fit a contiguous span of `len` bytes, without dropping any COM resources.
    pub(super) fn can_fit_after_drain(&self, len: u64) -> bool {
        if self.can_fit_direct(len) {
            return true;
        }
        if self.cached_slots.is_empty() || self.free_bytes() < len {
            return false;
        }
        let mut spans: Vec<(u64, u64)> =
            Vec::with_capacity(self.free.len() + self.cached_slots.len() + 1);
        for &(o, l, _) in &self.free {
            spans.push((o, l));
        }
        for s in &self.cached_slots {
            spans.push((s.offset, s.len));
        }
        if self.bump < self.size {
            spans.push((self.bump, self.size - self.bump));
        }
        spans.sort_unstable_by_key(|&(o, _)| o);
        let mut cur_o = 0u64;
        let mut cur_l = 0u64;
        for (o, l) in spans {
            if cur_l > 0 && cur_o + cur_l == o {
                cur_l += l;
            } else {
                cur_o = o;
                cur_l = l;
            }
            if cur_l >= len {
                return true;
            }
        }
        false
    }

    fn return_slot_span_to_free(&mut self, offset: u64, len: u64, prezeroed: bool) {
        let pos = self.free.partition_point(|&(o, _, _)| o < offset);
        self.free.insert(pos, (offset, len, prezeroed));
        if pos + 1 < self.free.len() {
            let (a_o, a_l, a_c) = self.free[pos];
            let (b_o, b_l, b_c) = self.free[pos + 1];
            if a_o + a_l == b_o {
                self.free[pos] = (a_o, a_l + b_l, a_c && b_c);
                self.free.remove(pos + 1);
            }
        }
        if pos > 0 {
            let (a_o, a_l, a_c) = self.free[pos - 1];
            let (b_o, b_l, b_c) = self.free[pos];
            if a_o + a_l == b_o {
                self.free[pos - 1] = (a_o, a_l + b_l, a_c && b_c);
                self.free.remove(pos);
            }
        }
    }

    pub(super) fn drain_cached_into_free(&mut self, dropped_res: &mut Vec<ID3D12Resource>) {
        for slot in std::mem::take(&mut self.cached_slots) {
            // `in_use` was already decremented when the slot was cached; only
            // return its address range to `free` without double-decrementing.
            self.return_slot_span_to_free(slot.offset, slot.len, slot.prezeroed);
            dropped_res.push(slot.buffer);
        }
    }

    /// Drains `cached_slots` idle `>= min_idle_ms` into coalesced `free` spans
    /// even on partially-full blocks (`in_use > 0`) so dead odd-sized tail
    /// slots coalesce into reusable `4/6 MiB` runs.
    pub(super) fn drain_idle_cached(
        &mut self,
        now_ms: u64,
        min_idle_ms: u64,
        dropped_res: &mut Vec<ID3D12Resource>,
    ) {
        let mut i = 0;
        while i < self.cached_slots.len() {
            if now_ms.saturating_sub(self.cached_slots[i].cached_at_ms) >= min_idle_ms {
                let slot = self.cached_slots.swap_remove(i);
                self.return_slot_span_to_free(slot.offset, slot.len, slot.prezeroed);
                dropped_res.push(slot.buffer);
            } else {
                i += 1;
            }
        }
    }
    pub(super) fn alloc(&mut self, len: u64) -> Option<(u64, bool)> {
        if self.bump + len <= self.size {
            let off = self.bump;
            self.bump += len;
            self.in_use += len;
            self.empty_since_ms = 0;
            return Some((off, false));
        }
        let mut best: Option<(usize, u64)> = None;
        for (i, &(_, flen, _)) in self.free.iter().enumerate() {
            if flen >= len && best.is_none_or(|(_, blen)| flen < blen) {
                best = Some((i, flen));
                if flen == len {
                    break;
                }
            }
        }
        let (idx, flen) = best?;
        let (off, _, clean) = self.free[idx];
        if flen == len {
            self.free.remove(idx);
        } else {
            self.free[idx] = (off + len, flen - len, clean);
        }
        self.in_use += len;
        self.empty_since_ms = 0;
        Some((off, !clean))
    }

    pub(super) fn free_range(&mut self, offset: u64, len: u64, clean: bool) {
        self.in_use = self.in_use.saturating_sub(len);
        let pos = self.free.partition_point(|&(o, _, _)| o < offset);
        self.free.insert(pos, (offset, len, clean));
        if pos + 1 < self.free.len() {
            let (a_o, a_l, a_c) = self.free[pos];
            let (b_o, b_l, b_c) = self.free[pos + 1];
            if a_o + a_l == b_o {
                self.free[pos] = (a_o, a_l + b_l, a_c && b_c);
                self.free.remove(pos + 1);
            }
        }
        if pos > 0 {
            let (a_o, a_l, a_c) = self.free[pos - 1];
            let (b_o, b_l, b_c) = self.free[pos];
            if a_o + a_l == b_o {
                self.free[pos - 1] = (a_o, a_l + b_l, a_c && b_c);
                self.free.remove(pos);
            }
        }
    }

    pub(super) fn free_bytes(&self) -> u64 {
        (self.size - self.bump)
            + self.free.iter().map(|&(_, l, _)| l).sum::<u64>()
            + self.cached_slots.iter().map(|s| s.len).sum::<u64>()
    }
}

pub(super) struct BarHeapPool {
    pub(super) next_id: u64,
    pub(super) blocks: Vec<BarHeapBlock>,
    pub(super) spare_heaps: Vec<Arc<SendHeap>>,
    pub(super) total_heap_bytes: u64,
    pub(super) prewarm_in_flight: bool,
    pub(super) want_prewarm: bool,
    pub(super) unsupported: bool,
}

impl BarHeapPool {
    pub(super) const fn new() -> Self {
        Self {
            next_id: 1,
            blocks: Vec::new(),
            spare_heaps: Vec::new(),
            total_heap_bytes: 0,
            prewarm_in_flight: false,
            want_prewarm: false,
            unsupported: false,
        }
    }

    pub(super) fn available_bytes(&self) -> u64 {
        let block_free: u64 = self.blocks.iter().map(BarHeapBlock::free_bytes).sum();
        block_free + (self.spare_heaps.len() as u64) * BAR_HEAP_BYTES
    }
}

pub(super) static BAR_HEAPS: (Mutex<BarHeapPool>, std::sync::Condvar) =
    (Mutex::new(BarHeapPool::new()), std::sync::Condvar::new());
/// `[placed_fresh, placed_reused, heaps_created, heaps_released, fallbacks]`.
pub(super) static BAR_HEAP_STATS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// Whether allocating `alloc` bytes in Resizable BAR window VRAM fits within
/// local VRAM headroom (`<= 90%` and `>= 1.5 GiB` reserve on `>= 14 GiB` DXGI
/// budgets, `<= 80%` on smaller GPUs). Matches `host/cross.rs` and
/// `host/send.rs` so pre-drained textures (`~85%` VRAM) never shut off
/// `BarHeapPool` on 16–24 GiB+ cards and spill streaming windows to SysRAM.
pub(super) fn bar_window_vram_fits(budget: u64, used: u64, alloc: u64) -> bool {
    if budget == 0 {
        return true;
    }
    const FOURTEEN_GIB: u64 = 14 << 30;
    const RESERVE: u64 = 1536 << 20;
    let after = used.saturating_add(alloc);
    if budget >= FOURTEEN_GIB {
        u128::from(after) * 100 <= u128::from(budget) * 90 && budget.saturating_sub(after) >= RESERVE
    } else {
        after <= budget / 10 * 8
    }
}

pub(super) fn ensure_bar_prewarmer() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("victory-bar-heaps".into())
            .spawn(|| {
                crate::cores::keep_off_the_frames_cores("victory-bar-heaps");
                loop {
                    let most = window_mapped_most();
                    let do_alloc = {
                        let mut pool = BAR_HEAPS.0.lock().unwrap_or_else(|e| e.into_inner());
                        while !pool.want_prewarm || pool.unsupported {
                            pool = BAR_HEAPS.1.wait(pool).unwrap_or_else(|e| e.into_inner());
                        }
                        pool.want_prewarm = false;
                        // BAR heaps live in discrete VRAM (`GPU_UPLOAD`), not host RAM,
                        // so gate background prewarming on `critical_commit()` and VRAM
                        // headroom rather than soft host physical RAM `pressured()`.
                        if pool.spare_heaps.len() < BAR_SPARE_HEAPS_MAX
                            && pool.available_bytes() < 2 * BAR_HEAP_BYTES
                            && !crate::residency::critical_commit()
                            && pool.total_heap_bytes + BAR_HEAP_BYTES <= most
                        {
                            pool.prewarm_in_flight = true;
                            pool.total_heap_bytes += BAR_HEAP_BYTES;
                            true
                        } else {
                            false
                        }
                    };
                    if !do_alloc {
                        continue;
                    }
                    let heap = host().and_then(|h| {
                        if let Some([budget, used, ..]) = h.video_memory()
                            && !bar_window_vram_fits(budget, used, BAR_HEAP_BYTES)
                        {
                            return None;
                        }
                        h.mapped_card_heap(BAR_HEAP_BYTES)
                    });
                    let mut surplus: Option<windows::Win32::Graphics::Direct3D12::ID3D12Heap> = None;
                    {
                        let mut pool = BAR_HEAPS.0.lock().unwrap_or_else(|e| e.into_inner());
                        pool.prewarm_in_flight = false;
                        match heap {
                            Some(h) if pool.spare_heaps.len() < BAR_SPARE_HEAPS_MAX && !crate::residency::critical_commit() => {
                                pool.spare_heaps.push(Arc::new(SendHeap(h)));
                                BAR_HEAP_STATS[2].fetch_add(1, Ordering::Relaxed);
                            }
                            Some(h) => {
                                pool.total_heap_bytes = pool.total_heap_bytes.saturating_sub(BAR_HEAP_BYTES);
                                surplus = Some(h);
                            }
                            None => {
                                pool.total_heap_bytes = pool.total_heap_bytes.saturating_sub(BAR_HEAP_BYTES);
                            }
                        }
                        BAR_HEAPS.1.notify_all();
                    }
                    drop(surplus);
                }
            });
    });
}

pub(super) fn bar_heap_free(
    heap_id: u64,
    offset: u64,
    len: u64,
    clean: bool,
    cached: Option<(ID3D12Resource, usize)>,
) {
    let mut released_res: Vec<ID3D12Resource> = Vec::new();
    let mut released_heap: Option<Arc<SendHeap>> = None;
    {
        let mut pool = BAR_HEAPS.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = pool.blocks.iter().position(|b| b.id == heap_id) {
            if !crate::residency::critical_commit()
                && let Some((buffer, data)) = cached
            {
                let block = &mut pool.blocks[pos];
                block.in_use = block.in_use.saturating_sub(len);
                block.cached_slots.push(CachedBarSlot {
                    offset,
                    len,
                    prezeroed: clean,
                    cached_at_ms: crate::host::now_ms().max(1),
                    buffer,
                    data,
                });
            } else {
                if let Some((buffer, _)) = cached {
                    released_res.push(buffer);
                }
                pool.blocks[pos].free_range(offset, len, clean);
            }
            if pool.blocks[pos].in_use == 0 {
                if pool.blocks[pos].empty_since_ms == 0 {
                    pool.blocks[pos].empty_since_ms = crate::host::now_ms().max(1);
                }
                let empty_blocks = pool.blocks.iter().filter(|b| b.in_use == 0).count();
                if empty_blocks > 1 || crate::residency::critical_commit() {
                    let block = pool.blocks.swap_remove(pos);
                    pool.total_heap_bytes = pool.total_heap_bytes.saturating_sub(block.size);
                    BAR_HEAP_STATS[3].fetch_add(1, Ordering::Relaxed);
                    released_res.extend(block.cached_slots.into_iter().map(|s| s.buffer));
                    released_heap = Some(block.heap);
                }
            }
        } else if let Some((buffer, _)) = cached {
            released_res.push(buffer);
        }
    }
    // Always release placed resources before their parent `ID3D12Heap`.
    drop(released_res);
    drop(released_heap);
}

/// `[CARD_BYTES[0], WINDOW_MAPPED_BYTES, BAR_HEAPS.total_heap_bytes, WINDOW_CARD_BYTES, ARENA_CARD_BYTES]`
/// for `hostmem::log_line` (`Wave 21 Track E`).
pub(super) fn copies_card_breakdown() -> [u64; 5] {
    let bar_heaps = BAR_HEAPS
        .0
        .try_lock()
        .map_or(0, |p| p.total_heap_bytes);
    [
        CARD_BYTES[0].load(Ordering::Relaxed),
        WINDOW_MAPPED_BYTES.load(Ordering::Relaxed),
        bar_heaps,
        WINDOW_CARD_BYTES.load(Ordering::Relaxed),
        ARENA_CARD_BYTES.load(Ordering::Relaxed),
    ]
}

/// Returns `(bar_slack_bytes, sparse_heap_ids)` where `bar_slack_bytes` is
/// `total_heap_bytes - WINDOW_MAPPED_BYTES` and `sparse_heap_ids` contains the
/// IDs of active `BarHeapBlock`s that are non-empty (`in_use > 0`) yet hold at
/// most `max_in_use` bytes (`<= 4 MiB` on a `12 MiB` heap = `<= 33%` full).
/// Non-blocking (`try_lock`) so `victory-sweep` never stalls draw threads.
pub(super) fn sparse_bar_heap_ids(max_in_use: u64) -> (u64, std::collections::HashSet<u64>) {
    let Ok(pool) = BAR_HEAPS.0.try_lock() else {
        return (0, std::collections::HashSet::new());
    };
    let mapped = WINDOW_MAPPED_BYTES.load(Ordering::Relaxed);
    let slack = pool.total_heap_bytes.saturating_sub(mapped);
    let mut ids = std::collections::HashSet::new();
    for b in &pool.blocks {
        if b.in_use > 0 && b.in_use <= max_in_use {
            ids.insert(b.id);
        }
    }
    (slack, ids)
}

pub(super) fn trim_bar_heaps(pressured: bool) {
    let mut dropped_res: Vec<ID3D12Resource> = Vec::new();
    let mut dropped: Vec<Arc<SendHeap>> = Vec::new();
    {
        let mut pool = BAR_HEAPS.0.lock().unwrap_or_else(|e| e.into_inner());
        if pressured {
            let spares = std::mem::take(&mut pool.spare_heaps);
            pool.total_heap_bytes = pool
                .total_heap_bytes
                .saturating_sub((spares.len() as u64) * BAR_HEAP_BYTES);
            BAR_HEAP_STATS[3].fetch_add(spares.len() as u64, Ordering::Relaxed);
            dropped.extend(spares);
            let mut i = 0;
            while i < pool.blocks.len() {
                if pool.blocks[i].in_use == 0 {
                    let b = pool.blocks.swap_remove(i);
                    pool.total_heap_bytes = pool.total_heap_bytes.saturating_sub(b.size);
                    BAR_HEAP_STATS[3].fetch_add(1, Ordering::Relaxed);
                    dropped_res.extend(b.cached_slots.into_iter().map(|s| s.buffer));
                    dropped.push(b.heap);
                } else {
                    i += 1;
                }
            }
        } else {
            // Even in Green (`!card_pressured`), release empty blocks idle >= 10 s
            // down to 1 warm empty block (byte-paced up to `BAR_TRIM_BYTES_PER_SWEEP`
            // = 64 MiB/sweep, i.e. up to 5 × 12 MiB blocks) and drain idle
            // `cached_slots` (>= 10 s) on BOTH empty and partially-full blocks
            // so dead odd-sized tail slots coalesce into reusable 4/6 MiB runs.
            let now_ms = crate::host::now_ms();
            let mut empty_blocks = pool.blocks.iter().filter(|b| b.in_use == 0).count();
            let mut dropped_bytes = 0u64;
            let mut i = 0;
            while i < pool.blocks.len() {
                let b = &mut pool.blocks[i];
                if b.in_use == 0 {
                    if b.empty_since_ms == 0 {
                        b.empty_since_ms = now_ms.max(1);
                    }
                    let idle = now_ms.saturating_sub(b.empty_since_ms) >= BAR_EMPTY_IDLE_MS;
                    let fits_budget = dropped_bytes == 0
                        || dropped_bytes.saturating_add(b.size) <= BAR_TRIM_BYTES_PER_SWEEP;
                    if idle && empty_blocks > 1 && fits_budget {
                        let b = pool.blocks.swap_remove(i);
                        pool.total_heap_bytes = pool.total_heap_bytes.saturating_sub(b.size);
                        BAR_HEAP_STATS[3].fetch_add(1, Ordering::Relaxed);
                        dropped_bytes = dropped_bytes.saturating_add(b.size);
                        dropped_res.extend(b.cached_slots.into_iter().map(|s| s.buffer));
                        dropped.push(b.heap);
                        empty_blocks -= 1;
                        continue;
                    }
                    if idle && !b.cached_slots.is_empty() {
                        b.drain_cached_into_free(&mut dropped_res);
                    }
                } else if !b.cached_slots.is_empty() {
                    b.drain_idle_cached(now_ms, BAR_EMPTY_IDLE_MS, &mut dropped_res);
                }
                i += 1;
            }
        }
    }
    drop(dropped_res);
    drop(dropped);
}

pub(super) fn report_bar_heaps() {
    if !crate::watch::prof_refresh() {
        return;
    }
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(5)) {
            return;
        }
        *last = Some(std::time::Instant::now());
    }
    let fresh = BAR_HEAP_STATS[0].load(Ordering::Relaxed);
    let reused = BAR_HEAP_STATS[1].load(Ordering::Relaxed);
    if fresh + reused == 0 {
        return;
    }
    let (blocks, spares, heap_mb) = {
        let pool = BAR_HEAPS.0.lock().unwrap_or_else(|e| e.into_inner());
        (pool.blocks.len(), pool.spare_heaps.len(), pool.total_heap_bytes >> 20)
    };
    tracing::info!(
        placed_fresh = fresh,
        placed_reused = reused,
        heaps_created = BAR_HEAP_STATS[2].load(Ordering::Relaxed),
        heaps_released = BAR_HEAP_STATS[3].load(Ordering::Relaxed),
        fallbacks = BAR_HEAP_STATS[4].load(Ordering::Relaxed),
        live_blocks = blocks,
        spare_heaps = spares,
        heap_mb,
        live_window_mb = WINDOW_MAPPED_BYTES.load(Ordering::Relaxed) >> 20,
        "BAR window heap pool (VICTORY_BAR_WINDOW_HEAP=1)"
    );
}

pub(super) fn alloc_bar_window_placed(
    host: &crate::host::Host,
    size: u64,
    most: u64,
) -> Option<(ID3D12Resource, *mut u8, BarHeapSlot)> {
    if !bar_window_heap_enabled() || size == 0 || size > BAR_HEAP_BYTES || most < BAR_HEAP_BYTES {
        return None;
    }
    let alloc_size = size.next_multiple_of(BAR_HEAP_ALIGN);
    ensure_bar_prewarmer();
    let mut evicted_res: Vec<ID3D12Resource> = Vec::new();
    let claim = {
        let mut pool = BAR_HEAPS.0.lock().unwrap_or_else(|e| e.into_inner());
        if pool.unsupported {
            return None;
        }
        // Priority order (`Wave 21B-1`):
        // 1. Exact `cached_slots` hit in fullest non-empty block (`in_use > 0`).
        // 2. `can_fit_direct` in fullest non-empty block (`in_use > 0`).
        // 3. Loop over non-empty blocks sorted by `in_use` descending where
        //    `!cached_slots.is_empty() && can_fit_after_drain(alloc_size)` ->
        //    `drain_cached_into_free` + `alloc` (guaranteed contiguous fit!).
        // 4. Any warm empty block (`in_use == 0`), then `spare_heaps.pop()`,
        //    then `CreateHeap(24 MiB)`.
        let mut found = None;
        if let Some(best_idx) = pool
            .blocks
            .iter()
            .enumerate()
            .filter(|(_, b)| b.in_use > 0 && b.cached_slots.iter().any(|s| s.len == alloc_size))
            .max_by_key(|(_, b)| b.in_use)
            .map(|(i, _)| i)
        {
            let b = &mut pool.blocks[best_idx];
            if let Some((off, needs_zero, buffer, data)) = b.alloc_cached(alloc_size) {
                found = Some((b.id, b.heap.clone(), off, needs_zero, true, Some((buffer, data))));
            }
        }
        if found.is_none()
            && let Some(best_idx) = pool
                .blocks
                .iter()
                .enumerate()
                .filter(|(_, b)| b.in_use > 0 && b.can_fit_direct(alloc_size))
                .max_by_key(|(_, b)| b.in_use)
                .map(|(i, _)| i)
        {
            let b = &mut pool.blocks[best_idx];
            let was_bump = b.bump + alloc_size <= b.size;
            if let Some((off, needs_zero)) = b.alloc(alloc_size) {
                found = Some((b.id, b.heap.clone(), off, needs_zero, !was_bump, None));
            }
        }
        if found.is_none() {
            let mut drain_candidates: Vec<(u64, usize)> = pool
                .blocks
                .iter()
                .enumerate()
                .filter(|(_, b)| {
                    b.in_use > 0 && !b.cached_slots.is_empty() && b.can_fit_after_drain(alloc_size)
                })
                .map(|(i, b)| (b.in_use, i))
                .collect();
            drain_candidates.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
            for (_, idx) in drain_candidates {
                let b = &mut pool.blocks[idx];
                b.drain_cached_into_free(&mut evicted_res);
                if let Some((off, needs_zero)) = b.alloc(alloc_size) {
                    found = Some((b.id, b.heap.clone(), off, needs_zero, true, None));
                    break;
                }
            }
        }
        if found.is_none()
            && let Some(empty_idx) = pool.blocks.iter().position(|b| b.in_use == 0)
        {
            let b = &mut pool.blocks[empty_idx];
            if let Some((off, needs_zero, buffer, data)) = b.alloc_cached(alloc_size) {
                found = Some((b.id, b.heap.clone(), off, needs_zero, true, Some((buffer, data))));
            } else {
                if !b.can_fit_direct(alloc_size) && !b.cached_slots.is_empty() {
                    b.drain_cached_into_free(&mut evicted_res);
                }
                let was_bump = b.bump + alloc_size <= b.size;
                if let Some((off, needs_zero)) = b.alloc(alloc_size) {
                    found = Some((b.id, b.heap.clone(), off, needs_zero, !was_bump, None));
                }
            }
        }
        if found.is_none()
            && let Some(spare) = pool.spare_heaps.pop()
        {
            let id = pool.next_id;
            pool.next_id += 1;
            pool.blocks.push(BarHeapBlock {
                id,
                heap: spare.clone(),
                size: BAR_HEAP_BYTES,
                bump: alloc_size,
                free: Vec::new(),
                cached_slots: Vec::new(),
                in_use: alloc_size,
                empty_since_ms: 0,
            });
            found = Some((id, spare, 0, false, false, None));
        }
        if let Some(got) = found {
            if pool.available_bytes() < 2 * BAR_HEAP_BYTES
                && !pool.prewarm_in_flight
                && pool.spare_heaps.len() < BAR_SPARE_HEAPS_MAX
            {
                pool.want_prewarm = true;
                BAR_HEAPS.1.notify_one();
            }
            Ok(got)
        } else if pool.total_heap_bytes + BAR_HEAP_BYTES <= most {
            // Reserve budget before dropping the lock to create a 64 MiB heap.
            pool.total_heap_bytes += BAR_HEAP_BYTES;
            Err(true)
        } else {
            Err(false)
        }
    };
    drop(evicted_res);
    let (heap_id, heap, off, needs_zero, reused, cached_pair) = match claim {
        Ok(got) => got,
        Err(false) => return None,
        Err(true) => {
            let vram_ok = host
                .video_memory()
                .is_none_or(|[budget, used, ..]| bar_window_vram_fits(budget, used, BAR_HEAP_BYTES));
            let new_heap = if vram_ok { host.mapped_card_heap(BAR_HEAP_BYTES) } else { None };
            let Some(new_heap) = new_heap else {
                let mut pool = BAR_HEAPS.0.lock().unwrap_or_else(|e| e.into_inner());
                pool.total_heap_bytes = pool.total_heap_bytes.saturating_sub(BAR_HEAP_BYTES);
                if vram_ok && pool.blocks.is_empty() {
                    pool.unsupported = true;
                }
                BAR_HEAP_STATS[4].fetch_add(1, Ordering::Relaxed);
                return None;
            };
            let arc = Arc::new(SendHeap(new_heap));
            BAR_HEAP_STATS[2].fetch_add(1, Ordering::Relaxed);
            let mut pool = BAR_HEAPS.0.lock().unwrap_or_else(|e| e.into_inner());
            let id = pool.next_id;
            pool.next_id += 1;
            pool.blocks.push(BarHeapBlock {
                id,
                heap: arc.clone(),
                size: BAR_HEAP_BYTES,
                bump: alloc_size,
                free: Vec::new(),
                cached_slots: Vec::new(),
                in_use: alloc_size,
                empty_since_ms: 0,
            });
            if pool.available_bytes() < 2 * BAR_HEAP_BYTES
                && !pool.prewarm_in_flight
                && pool.spare_heaps.len() < BAR_SPARE_HEAPS_MAX
            {
                pool.want_prewarm = true;
                BAR_HEAPS.1.notify_one();
            }
            (id, arc, 0, false, false, None)
        }
    };
    let slot = BarHeapSlot {
        heap_id,
        _heap: heap.clone(),
        offset: off,
        len: alloc_size,
        prezeroed: false,
        cached: None,
    };
    let (buffer, data) = match cached_pair {
        Some(pair) => pair,
        None => match host.placed_mapped_card_buffer(&heap.0, off, size, true) {
            Some(pair) => pair,
            None => {
                drop(slot);
                BAR_HEAP_STATS[4].fetch_add(1, Ordering::Relaxed);
                return None;
            }
        },
    };
    if needs_zero {
        // SAFETY: `data` is a uniquely owned persistent mapping of `size` bytes
        // inside a recycled retired slot that was not pre-zeroed; zeroing matches
        // fresh D3D12 buffers.
        unsafe { std::ptr::write_bytes(data, 0, size as usize) };
    }
    if reused {
        BAR_HEAP_STATS[1].fetch_add(1, Ordering::Relaxed);
    } else {
        BAR_HEAP_STATS[0].fetch_add(1, Ordering::Relaxed);
    }
    Some((buffer, data, slot))
}

/// A buffer for a window of `size` bytes in card memory the CPU maps, if it is
/// to be there ([`window_mapped_most`]).
pub(super) fn window_mapped_for(size: u64) -> Option<(ID3D12Resource, *mut u8, Option<BarHeapSlot>)> {
    let most = window_mapped_most();
    if most == 0 {
        return None;
    }
    let host = host()?;
    if WINDOW_MAPPED_BYTES.fetch_add(size, Ordering::Relaxed) + size > most {
        WINDOW_MAPPED_BYTES.fetch_sub(size, Ordering::Relaxed);
        return None;
    }
    if let Some((buffer, data, slot)) = alloc_bar_window_placed(host, size, most) {
        return Some((buffer, data, Some(slot)));
    }
    if let Some([budget, used, ..]) = host.video_memory()
        && !bar_window_vram_fits(budget, used, size)
    {
        WINDOW_MAPPED_BYTES.fetch_sub(size, Ordering::Relaxed);
        return None;
    }
    let made = host.mapped_card_buffer(size, true);
    if made.is_none() {
        WINDOW_MAPPED_BYTES.fetch_sub(size, Ordering::Relaxed);
    }
    made.map(|(buffer, data)| (buffer, data, None))
}

/// [`window_card_for`] in the card's own memory.
pub(super) fn window_room_for(size: u64) -> Option<ID3D12Resource> {
    let most = window_card_most();
    if most == 0 || !cards() {
        return None;
    }
    let host = host()?;
    if !host.card_ready() {
        return None;
    }
    // Windows stay under their line ([`window_line`]: a share of the budget by the card's
    // size, less the room kept) and never pass the texture line either.
    let memory = host.video_memory();
    if let Some([budget, used, ..]) = memory
        && (used + size
            > window_line(
                budget,
                window_card_percent(budget),
                card_room_kept() + crate::resource::targets_room_kept(memory),
                crate::resource::room_line(budget),
            )
            || !crate::resource::card_copy_fits(budget, used, size))
    {
        WINDOW_ROOM_REFUSED[0].fetch_add(1, Ordering::Relaxed);
        WINDOW_ROOM_REFUSED[1].fetch_add(size, Ordering::Relaxed);
        return None;
    }
    if WINDOW_CARD_BYTES.fetch_add(size, Ordering::Relaxed) + size > most {
        WINDOW_CARD_BYTES.fetch_sub(size, Ordering::Relaxed);
        WINDOW_ROOM_REFUSED[0].fetch_add(1, Ordering::Relaxed);
        WINDOW_ROOM_REFUSED[1].fetch_add(size, Ordering::Relaxed);
        return None;
    }
    let buffer = host.uav_buffer(size);
    if buffer.is_none() {
        WINDOW_CARD_BYTES.fetch_sub(size, Ordering::Relaxed);
    }
    buffer
}

pub(crate) type DirtyRanges = Arc<Vec<(usize, usize)>>;

/// Windows get their side in the card's own memory ([`window_room_for`])
/// only once asked for in this many frames after the one they were made in,
/// those asked for in the most frames first (`VICTORY_CARD_WINDOWS_LATE`;
/// "1" is 2 frames, another number that many; unset or 0, when made, as
/// before). Made with the window, the room went to whichever came first,
/// and many windows are read in one frame only.
pub(super) fn card_late() -> u32 {
    static FRAMES: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *FRAMES.get_or_init(|| {
        match std::env::var("VICTORY_CARD_WINDOWS_LATE").ok().and_then(|v| v.trim().parse::<u32>().ok()) {
            Some(1) => 2,
            Some(frames) => frames,
            None => 0,
        }
    })
}

/// Most windows [`card_late_windows`] moves at one submission: each is a
/// buffer made on the card, and its window copied again and sent up whole.
pub(super) const LATE_AT_ONCE: usize = 8;

/// Gives the windows due ([`card_late`]) their side on the card. The window
/// becomes a new copy whose CPU's side is the old copy's buffer, with the
/// same bytes: slots made earlier still show that buffer, and as the new
/// copy is brought up to date there they read what they read before, over
/// the bus. Slots made after, root views and the copy's own refreshes take
/// the new copy and its card side.
///
/// Only windows that only the table holds (no list, no pass), that were
/// asked for in the last frame, that shaders never wrote, and with no side
/// of their own. The buffers are made with no lock held; a window handed
/// out in the meantime stays as it is. Called by [`let_go_idle`].
pub(super) fn card_late_windows() {
    let late = card_late();
    if late == 0 || !cards() || WINDOW_CARD_BYTES.load(Ordering::Relaxed) >= window_card_most() {
        return;
    }
    let frame = crate::host::moment() >> 32;
    let mut due: Vec<((u64, u64), Arc<Shadow>)> = {
        let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
        map.iter()
            .filter(|(_, s)| {
                s.window
                    && s.card.is_none()
                    && s.place.is_none()
                    && !s.mapped
                    && !s.written.load(Ordering::Relaxed)
                    && s.frames.load(Ordering::Relaxed) >= late
                    && frame.saturating_sub(s.used.load(Ordering::Relaxed) >> 32) <= 1
                    && Arc::strong_count(s) == 1
            })
            .map(|(key, s)| (*key, s.clone()))
            .collect()
    };
    if due.is_empty() {
        return;
    }
    due.sort_unstable_by_key(|(_, s)| std::cmp::Reverse(s.frames.load(Ordering::Relaxed)));
    due.truncate(LATE_AT_ONCE);
    let mut made = Vec::new();
    for (key, old) in due {
        let Some(on_card) = window_room_for(old.len) else {
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::CardLateRefused, 1);
            break;
        };
        let (start, len) = (old.start, old.len);
        crate::host::name(&on_card, || format!("title memory {start:#x}+{len:#x} on the card"));
        // SAFETY: a live buffer.
        let gpu = unsafe { on_card.GetGPUVirtualAddress() };
        let mut shadow = Shadow::new(on_card, old.data, gpu, start, len);
        shadow.window = true;
        shadow.card = Some(Card {
            staging: CardCpu::Shared(old.buffer.clone()),
            before: std::sync::OnceLock::new(),
            before_lock: Mutex::new(()),
            dirty: Mutex::default(),
            sent: Mutex::default(),
            touched: Default::default(),
            me: std::sync::OnceLock::new(),
            size: len,
            arena: Arena::No,
        });
        for (to, from) in [
            (&shadow.used, &old.used),
            (&shadow.asked[0], &old.asked[0]),
            (&shadow.asked[1], &old.asked[1]),
            (&shadow.unsized_asks, &old.unsized_asks),
        ] {
            to.store(from.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        shadow.frames.store(old.frames.load(Ordering::Relaxed), Ordering::Relaxed);
        made.push((key, old, Arc::new(shadow)));
    }
    let mut moved = Vec::new();
    let mut unused = Vec::new();
    {
        let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        if !made.is_empty() {
            LOOSE_CHANGED.fetch_add(1, Ordering::SeqCst);
        }
        for (key, old, shadow) in made {
            // Ours and the table's: nothing took it since.
            if map.get(&key).is_some_and(|s| Arc::ptr_eq(s, &old)) && Arc::strong_count(&old) == 2 {
                carded(&shadow);
                map.insert(key, shadow);
                moved.push(old);
            } else {
                unused.push(shadow);
            }
        }
    }
    drop(unused);
    for old in moved {
        #[cfg(feature = "diagnostics")]
        {
            crate::copystat::add(crate::copystat::C::CardLateMoved, 1);
            crate::copystat::add(crate::copystat::C::CardLateMovedBytes, old.len);
        }
        crate::host::retire(old);
    }
}

/// Windows turned away from the card's memory since the start, by its budget
/// or by [`window_card_most`]: copies and bytes.
pub(super) static WINDOW_ROOM_REFUSED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// How long a window with a side in the card's memory may be held by no list
/// and no slot before it is let go, in milliseconds
/// (`VICTORY_CARD_WINDOWS_IDLE_MS`; 0, the default: as other windows, five
/// minutes while the PC has RAM free).
///
/// Windows get card room in the order draws first ask for them, until a fifth
/// of the card's budget is left. Most of the windows on the card can sit
/// idle for a long time while every window made after them is read over the
/// bus. One idle this long gives its room back to the next window made.
pub(super) fn card_windows_idle_ms() -> u64 {
    static MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("VICTORY_CARD_WINDOWS_IDLE_MS").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0)
    })
}

