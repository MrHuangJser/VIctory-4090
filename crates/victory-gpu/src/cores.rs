//! Which processors our own threads run on, where a processor has two kinds
//! of cores, and the whole process where it has two sizes of last-level cache
//! (`VICTORY_CACHE_CORES`). `cpu_sets` and `keep_on_fast_cores` are fxceless/victory-fork's
//! (`framelog.rs`, commit 0b0074e0, GPL-3.0-or-later, as this).

/// The system's processor sets of group 0: each one's id, its efficiency
/// class (higher is faster), its logical processor and its physical core index.
fn cpu_sets() -> Vec<(u32, u8, u8, u8)> {
    use windows_sys::Win32::System::SystemInformation::{GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut bytes = 0u32;
    // SAFETY: a size query, then the call into a buffer of that size.
    unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut bytes, GetCurrentProcess(), 0) };
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
    // SAFETY: as above; the buffer holds `bytes` bytes, aligned for the records.
    let ok = unsafe { GetSystemCpuSetInformation(buffer.as_mut_ptr().cast(), bytes, &mut bytes, GetCurrentProcess(), 0) };
    let mut sets = Vec::new();
    let mut at = 0usize;
    while ok != 0 && at + size_of::<SYSTEM_CPU_SET_INFORMATION>() <= bytes as usize {
        // SAFETY: a record inside the buffer; each says its own size.
        let info = unsafe { &*(buffer.as_ptr().cast::<u8>().add(at).cast::<SYSTEM_CPU_SET_INFORMATION>()) };
        if info.Size == 0 {
            break;
        }
        // SAFETY: the record's type is CpuSet (the only one there is).
        let set = unsafe { &info.Anonymous.CpuSet };
        if set.Group == 0 {
            sets.push((set.Id, set.EfficiencyClass, set.LogicalProcessorIndex, set.CoreIndex));
        }
        at += info.Size as usize;
    }
    sets
}

/// The sets of the fastest class, if there are slower ones too.
fn fast_of(sets: &[(u32, u8)]) -> Vec<u32> {
    let best = sets.iter().map(|c| c.1).max().unwrap_or(0);
    let fast: Vec<u32> = sets.iter().filter(|c| c.1 == best).map(|c| c.0).collect();
    if fast.len() == sets.len() { Vec::new() } else { fast }
}

/// The sets of the fastest class from logical processor `from` on, if there
/// are slower ones too.
fn fast_from(sets: &[(u32, u8, u8, u8)], from: u8) -> Vec<u32> {
    let classes: Vec<(u32, u8)> = sets.iter().map(|c| (c.0, c.1)).collect();
    let fast = fast_of(&classes);
    sets.iter().filter(|c| c.2 >= from && fast.contains(&c.0)).map(|c| c.0).collect()
}

/// Group 0's last-level caches: the logical processors under each (a mask)
/// and its bytes.
fn last_level_caches() -> Vec<(usize, u32)> {
    use windows_sys::Win32::System::SystemInformation::{
        CACHE_RELATIONSHIP, GetLogicalProcessorInformationEx, RelationCache, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
    };
    let mut bytes = 0u32;
    // SAFETY: a size query, then the call into a buffer of that size.
    unsafe { GetLogicalProcessorInformationEx(RelationCache, std::ptr::null_mut(), &mut bytes) };
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
    // SAFETY: as above; the buffer holds `bytes` bytes, aligned for the records.
    let ok = unsafe { GetLogicalProcessorInformationEx(RelationCache, buffer.as_mut_ptr().cast(), &mut bytes) };
    let (start, bytes) = (buffer.as_ptr().cast::<u8>(), bytes as usize);
    // A record is shorter than its type (a union of the kinds): its fields are read one by one.
    let body = std::mem::offset_of!(SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX, Anonymous);
    let mut caches: Vec<(u8, usize, u32)> = Vec::new();
    let mut at = 0usize;
    while ok != 0 && at + body <= bytes {
        // SAFETY: a record's relationship and size, inside the buffer.
        let (relationship, size) = unsafe { (start.add(at).cast::<i32>().read_unaligned(), start.add(at + 4).cast::<u32>().read_unaligned() as usize) };
        if size == 0 || at + size > bytes {
            break;
        }
        if relationship == RelationCache && size >= body + size_of::<CACHE_RELATIONSHIP>() {
            // SAFETY: a cache's record, whole inside the buffer; its first mask.
            let (cache, mask) = unsafe {
                let cache = start.add(at + body).cast::<CACHE_RELATIONSHIP>().read_unaligned();
                (cache, cache.Anonymous.GroupMask)
            };
            if mask.Group == 0 {
                caches.push((cache.Level, mask.Mask, cache.CacheSize));
            }
        }
        at += size;
    }
    let last = caches.iter().map(|c| c.0).max().unwrap_or(0);
    caches.into_iter().filter(|c| c.0 == last).map(|c| (c.1, c.2)).collect()
}

/// The sets (id, logical processor) under the largest last-level cache, if
/// others have a smaller one: the half with 3D V-Cache of a processor that has it on one only.
fn big_cache_of(sets: &[(u32, u8)], caches: &[(usize, u32)]) -> Vec<u32> {
    let most = caches.iter().map(|c| c.1).max().unwrap_or(0);
    let under = caches.iter().filter(|c| c.1 == most).fold(0usize, |all, c| all | c.0);
    let big: Vec<u32> = sets.iter().filter(|s| u32::from(s.1) < usize::BITS && under >> s.1 & 1 != 0).map(|s| s.0).collect();
    if big.len() == sets.len() { Vec::new() } else { big }
}

/// The ids of `sets` (id, class, logical processor, core index) under the largest of `caches` (mask, bytes) and the others,
/// where all cores are of one class and that part has 12 or more and no fewer than the rest (3D V-Cache: 7900X3D 12+12, 7950X3D/9950X3D 16+16).
fn split(sets: &[(u32, u8, u8, u8)], caches: &[(usize, u32)]) -> Option<(Vec<u32>, Vec<u32>)> {
    let classes: Vec<(u32, u8)> = sets.iter().map(|s| (s.0, s.1)).collect();
    if !fast_of(&classes).is_empty() {
        return None;
    }
    let places: Vec<(u32, u8)> = sets.iter().map(|s| (s.0, s.2)).collect();
    let big = big_cache_of(&places, caches);
    let rest: Vec<u32> = places.iter().map(|p| p.0).filter(|id| !big.contains(id)).collect();
    (big.len() >= 12 && big.len() >= rest.len()).then_some((big, rest))
}

/// How the submitting thread is placed on a dual-CCD V-Cache processor
/// (`VICTORY_SUBMIT_CORE`: `1` (default) = own dedicated physical core on the V-Cache half,
/// `0` = share all V-Cache cores, `ccd1` = dedicated physical core on the frequency half).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SubmitCore {
    Off,
    VcacheCore,
    OtherCore,
}

fn submit_core_mode() -> SubmitCore {
    static MODE: std::sync::OnceLock<SubmitCore> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VICTORY_SUBMIT_CORE").ok().as_deref().map(str::trim) {
        Some("0") => SubmitCore::Off,
        Some("ccd1") | Some("other") => SubmitCore::OtherCore,
        _ => SubmitCore::VcacheCore,
    })
}

/// Splits one dedicated physical core (its primary logical processor's CPU set id)
/// out of `group` (removing both SMT siblings of that physical core from the remainder).
fn carve_core(sets: &[(u32, u8, u8, u8)], group: &[u32]) -> Option<(u32, Vec<u32>)> {
    let &(primary_id, _, _, core_idx) = sets.iter().find(|s| group.contains(&s.0))?;
    let others: Vec<u32> = sets
        .iter()
        .filter(|s| group.contains(&s.0) && s.3 != core_idx)
        .map(|s| s.0)
        .collect();
    (!others.is_empty()).then_some((primary_id, others))
}

/// Splits the last physical core (its primary logical processor's CPU set id
/// and logical bitmask) out of `group` (removing both SMT siblings of that
/// physical core from the remainder).
fn carve_last_core(sets: &[(u32, u8, u8, u8)], group: &[u32]) -> Option<(u32, usize, Vec<u32>, usize)> {
    let core_idx = sets.iter().filter(|s| group.contains(&s.0)).map(|s| s.3).max()?;
    let &(primary_id, _, primary_lp, _) =
        sets.iter().filter(|s| group.contains(&s.0) && s.3 == core_idx).min_by_key(|s| s.2)?;
    let others: Vec<u32> = sets
        .iter()
        .filter(|s| group.contains(&s.0) && s.3 != core_idx)
        .map(|s| s.0)
        .collect();
    let others_mask = sets
        .iter()
        .filter(|s| others.contains(&s.0) && u32::from(s.2) < usize::BITS)
        .fold(0usize, |m, s| m | (1usize << s.2));
    let submit_mask = if u32::from(primary_lp) < usize::BITS { 1usize << primary_lp } else { 0 };
    (!others.is_empty()).then_some((primary_id, submit_mask, others, others_mask))
}

/// How VIctory's Rust worker threads are isolated onto the non-V-Cache CCD
/// (`VICTORY_OFF_TITLE_CCD`):
/// - `1`: title gets 100% of V-Cache CCD, `victory-submit` owns last physical
///   core on worker CCD, other Rust workers use remaining worker-CCD cores.
/// - `vcache`: `victory-submit` owns a dedicated physical core on the V-Cache
///   CCD (last core, zero SMT sibling, keeping 96 MB L3 hot and avoiding Core 0
///   interrupts), the title plus title-memory sweepers (`victory-wide`,
///   `victory-wide-sub`, `victory-land`, `victory-relay`) share the remaining
///   V-Cache cores (`0x3ff` on 7900X3D) so 88 MB/f refreshes hit local 96 MB L3
///   without Infinity Fabric traffic, and command-list translators plus async
///   helpers (`victory-list-*`, `victory-ask`, `victory-send`, `victory-heap-sync`,
///   pipelines, DirectStorage, D3D compiles) get 100% of the other CCD
///   (`0xfff000`, 6C/12T @ 5.6 GHz) without demoting `victory-list-*` to
///   `BELOW_NORMAL`.
/// - `vcache_all`: legacy split that also moves `victory-wide`/`land`/`relay`
///   onto the worker CCD.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum OffTitleCcd {
    Off,
    WorkerCcd,
    VcacheSubmit,
    VcacheAll,
}

fn off_title_ccd_mode() -> OffTitleCcd {
    static MODE: std::sync::OnceLock<OffTitleCcd> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VICTORY_OFF_TITLE_CCD").ok().as_deref().map(str::trim) {
        Some("0") | Some("off") | Some("OFF") | Some("false") | Some("none") => OffTitleCcd::Off,
        Some("1") => OffTitleCcd::WorkerCcd,
        Some("vcache") | Some("vcache_submit") => OffTitleCcd::VcacheSubmit,
        Some("vcache_all") => OffTitleCcd::VcacheAll,
        None if !cfg!(test) => OffTitleCcd::VcacheAll,
        _ => OffTitleCcd::Off,
    })
}

/// Number of physical cores on the non-title worker CCD when dual-CCD
/// isolation (`VICTORY_OFF_TITLE_CCD`) is active, so worker pools can match
/// the worker CCD's physical core count automatically.
pub(crate) fn worker_physical_cores() -> Option<usize> {
    WORKER_CORES.get().map(Vec::len).filter(|&n| n > 0)
}

/// Workers that scan or merge title memory directly benefit from sharing the
/// 96 MB 3D V-Cache CCD with the title instead of crossing Infinity Fabric and
/// saturating the 6-core worker CCD alongside `victory-list-*`.
fn stays_on_title_vcache(mode: OffTitleCcd, what: &str) -> bool {
    mode == OffTitleCcd::VcacheSubmit
        && matches!(what, "victory-wide" | "victory-wide-sub" | "victory-land" | "victory-relay")
}

/// This PC's [`split`].
fn halves() -> Option<&'static (Vec<u32>, Vec<u32>)> {
    static HALVES: std::sync::OnceLock<Option<(Vec<u32>, Vec<u32>)>> = std::sync::OnceLock::new();
    HALVES.get_or_init(|| split(&cpu_sets(), &last_level_caches())).as_ref()
}

/// Whether [`place_process`] put the process on one half.
static PLACED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Returns the SMT sibling `(cpu_set_id, lp_bitmask)` of the last physical core
/// carved by [`carve_last_core`] (e.g. `C11 = 0x800` on a 7900X3D where `C10`
/// is `victory-submit`). Offloads low-duty submit-adjacent helpers
/// (`victory-send`, `victory-heap-sync`, `victory-ask` = ~13.7 thread-ms/frame)
/// off saturated CCD1 onto the otherwise 100% idle `C11` V-Cache thread without
/// touching any title core (`C0..C9`).
fn submit_sibling_of(sets: &[(u32, u8, u8, u8)], group: &[u32]) -> Option<(u32, usize)> {
    let core_idx = sets.iter().filter(|s| group.contains(&s.0)).map(|s| s.3).max()?;
    let mut on_core: Vec<(u8, u32)> = sets
        .iter()
        .filter(|s| group.contains(&s.0) && s.3 == core_idx)
        .map(|s| (s.2, s.0))
        .collect();
    on_core.sort_unstable();
    let &(sib_lp, sib_id) = on_core.get(1)?;
    let sib_mask = if u32::from(sib_lp) < usize::BITS { 1usize << sib_lp } else { 0 };
    (sib_mask != 0).then_some((sib_id, sib_mask))
}

/// Pure env-value parser for `VICTORY_SUBMIT_SIBLING` (off by default: pinning
/// `victory-send` + `victory-ask` + `victory-heap-sync` onto `victory-submit`'s
/// SMT sibling starved Core 5 and doubled `SEND record_card_ms`; opt in with `=1`).
fn submit_sibling_for(val: Option<&str>) -> bool {
    val.map(str::trim) == Some("1")
}

fn submit_sibling_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| submit_sibling_for(std::env::var("VICTORY_SUBMIT_SIBLING").ok().as_deref()))
}

/// Reserved CPU set id for `victory-submit` when [`submit_core_mode`] carves a dedicated core.
static SUBMIT_SET: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Hard affinity bitmask for `victory-submit` under `VICTORY_OFF_TITLE_CCD=1`.
static SUBMIT_MASK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// SMT sibling `(cpu_set_id, lp_bitmask)` of `victory-submit`'s dedicated core
/// (`C11 = 0x800` on 7900X3D), used for `victory-send` / `victory-heap-sync` /
/// `victory-ask` when `VICTORY_SUBMIT_SIBLING=1`.
static SUBMIT_SIBLING: std::sync::OnceLock<(u32, usize)> = std::sync::OnceLock::new();
/// Worker CPU sets on the non-title CCD (excluding `victory-submit`'s dedicated core).
static OFF_TITLE_SETS: std::sync::OnceLock<(Vec<u32>, usize)> = std::sync::OnceLock::new();
/// Per-physical-core `(cpu_set_ids, lp_bitmask)` buckets on the worker CCD,
/// ordered from highest physical core down to lowest (e.g. Core 11..Core 6 on
/// 7900X3D) so hard-affinitizing worker threads across distinct physical cores
/// forces Windows 11 / AMD 3D V-Cache PPM to unpark every CCD1 core instead of
/// piling all workers onto the 2 unparked cores `C12..C15`.
static WORKER_CORES: std::sync::OnceLock<Vec<(Vec<u32>, usize)>> = std::sync::OnceLock::new();

fn ccd1_core_pin() -> bool {
    crate::toggled!("VICTORY_CCD1_CORE_PIN")
}

/// Pins the calling worker thread to one physical core (both SMT siblings) on
/// the worker CCD across [`WORKER_CORES`], forcing Windows core parking (AMD
/// 3D V-Cache PPM) to unpark all CCD1 physical cores while keeping per-thread
/// TLS caches L2-resident. When `wrap` is `false`, threads beyond
/// `WORKER_CORES.len()` return `false` so overflow workers (e.g. `list-6..7` on
/// a 6-core CCD1) float across the full unparked CCD1 instead of doubling up
/// on the same physical core.
fn pin_worker_physical_core(
    what: &str,
    counter: &std::sync::atomic::AtomicUsize,
    wrap: bool,
) -> bool {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadAffinityMask, SetThreadSelectedCpuSets,
    };
    if !ccd1_core_pin() {
        return false;
    }
    let Some(cores) = WORKER_CORES.get() else {
        return false;
    };
    if cores.is_empty() {
        return false;
    }
    let idx = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if !wrap && idx >= cores.len() {
        return false;
    }
    let (set_ids, mask) = &cores[idx % cores.len()];
    // SAFETY: our own thread and valid single-core CPU set IDs / bitmask.
    let _ = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), set_ids.as_ptr(), set_ids.len() as u32) };
    if *mask != 0 {
        // SAFETY: our own thread and valid single-core affinity bitmask.
        let _ = unsafe { SetThreadAffinityMask(GetCurrentThread(), *mask) };
    }
    static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        let masks: Vec<String> = cores.iter().map(|(_, m)| format!("{m:#x}")).collect();
        tracing::info!(
            what,
            physical_cores = cores.len(),
            core_masks = ?masks,
            "CCD1 physical-core pinning active (VICTORY_CCD1_CORE_PIN=1): unparking all worker-CCD cores"
        );
    }
    true
}
/// Hard affinity mask covering all cores except `victory-submit`'s dedicated core
/// (`title_mask | workers_mask` = `0xfff3ff` on 7900X3D), paired with all 22
/// non-submit CPU set IDs and worker-CCD logical processor indices (physical
/// cores first) so `victory-list-*` can softly prefer CCD1 via
/// `SetThreadIdealProcessor` while freely spilling onto idle V-Cache cores
/// without ever touching `victory-submit`'s physical core.
static ALL_BUT_SUBMIT: std::sync::OnceLock<(Vec<u32>, usize, Vec<u8>)> = std::sync::OnceLock::new();
/// Default CPU sets actually given to the process (for tests).
static PROCESS_SETS: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();

/// The whole process, the title's threads too, on the part with the larger cache ([`halves`]),
/// with `VICTORY_CACHE_CORES=1` (off by default), unless the process was started with an
/// affinity mask.
///
/// With `VICTORY_OFF_TITLE_CCD=1` on a dual-CCD V-Cache CPU (e.g. Ryzen 9 7900X3D
/// 12C/24T), the process default runs on 100% of the V-Cache CCD (CCD0, all 6
/// physical cores / 12 threads), `victory-submit` gets its own dedicated physical
/// core on CCD1 (no SMT sibling), and all other Victory Rust workers run on the
/// remaining CCD1 cores — eliminating all cross-CCD thrashing and guest/worker
/// preemption.
pub(crate) fn place_process() {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessAffinityMask, SetProcessDefaultCpuSets};
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let Some((big, rest)) = halves() else {
            tracing::info!("no larger cache on a part of 12 logical processors or more: the process is not placed");
            carve_submit_core_alone();
            return;
        };
        let sets = cpu_sets();
        match off_title_ccd_mode() {
            OffTitleCcd::WorkerCcd | OffTitleCcd::VcacheSubmit | OffTitleCcd::VcacheAll => {
                let mode = off_title_ccd_mode();
                let every = sets.iter().fold(0usize, |m, s| m | (1usize << s.2));
                let (mut ours, mut all) = (0usize, 0usize);
                // SAFETY: this process's own masks.
                let masked = unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut ours, &mut all) } != 0
                    && (ours & every) != every;
                if masked {
                    tracing::warn!(mask = %format!("{ours:#x}"), "the process was started with an affinity mask: off-title-CCD isolation skipped");
                    return;
                }
                let plan = match mode {
                    OffTitleCcd::WorkerCcd => carve_last_core(&sets, rest).map(|(sub_id, sub_mask, w_sets, w_mask)| {
                        let t_mask = sets.iter().filter(|s| big.contains(&s.0)).fold(0usize, |m, s| m | (1usize << s.2));
                        (big.clone(), t_mask, sub_id, sub_mask, w_sets, w_mask)
                    }),
                    OffTitleCcd::VcacheSubmit | OffTitleCcd::VcacheAll => carve_last_core(&sets, big).map(|(sub_id, sub_mask, t_sets, t_mask)| {
                        let w_mask = sets.iter().filter(|s| rest.contains(&s.0)).fold(0usize, |m, s| m | (1usize << s.2));
                        (t_sets, t_mask, sub_id, sub_mask, rest.clone(), w_mask)
                    }),
                    OffTitleCcd::Off => None,
                };
                if let Some((proc_sets, title_mask, sub_id, sub_mask, workers_sets, workers_mask)) = plan {
                    // SAFETY: our own process and a list of the system's own set ids.
                    if unsafe { SetProcessDefaultCpuSets(GetCurrentProcess(), proc_sets.as_ptr(), proc_sets.len() as u32) } != 0 {
                        let mut all_sets = Vec::with_capacity(proc_sets.len() + workers_sets.len());
                        all_sets.extend_from_slice(&proc_sets);
                        all_sets.extend_from_slice(&workers_sets);
                        // Order worker-CCD logical processors with primary (even)
                        // physical cores first, then SMT siblings, for ideal-processor hints.
                        let mut worker_lps: Vec<(u8, u8)> = sets
                            .iter()
                            .filter(|s| workers_sets.contains(&s.0))
                            .map(|s| (s.3, s.2))
                            .collect();
                        worker_lps.sort_unstable();
                        let mut primary = Vec::new();
                        let mut smt = Vec::new();
                        let mut seen_core = u8::MAX;
                        for (core, lp) in worker_lps {
                            if core != seen_core {
                                primary.push(lp);
                                seen_core = core;
                            } else {
                                smt.push(lp);
                            }
                        }
                        primary.extend(smt);
                        let mut worker_cores_map: std::collections::BTreeMap<u8, (Vec<u32>, usize)> =
                            std::collections::BTreeMap::new();
                        for s in sets.iter().filter(|s| workers_sets.contains(&s.0)) {
                            let entry = worker_cores_map.entry(s.3).or_insert_with(|| (Vec::new(), 0usize));
                            entry.0.push(s.0);
                            if u32::from(s.2) < usize::BITS {
                                entry.1 |= 1usize << s.2;
                            }
                        }
                        // Highest physical core first (C22,C23 -> C12,C13 on 7900X3D) so
                        // cores parked first by AMD 3D V-Cache PPM get workers first.
                        let worker_cores: Vec<(Vec<u32>, usize)> =
                            worker_cores_map.into_values().rev().collect();
                        let _ = WORKER_CORES.set(worker_cores);
                        let _ = ALL_BUT_SUBMIT.set((all_sets, title_mask | workers_mask, primary));
                        let _ = PROCESS_SETS.set(proc_sets);
                        let _ = OFF_TITLE_SETS.set((workers_sets, workers_mask));
                        let sib_group = match mode {
                            OffTitleCcd::WorkerCcd => rest.as_slice(),
                            OffTitleCcd::VcacheSubmit | OffTitleCcd::VcacheAll => big.as_slice(),
                            OffTitleCcd::Off => &[],
                        };
                        if let Some(sib) = submit_sibling_of(&sets, sib_group) {
                            let _ = SUBMIT_SIBLING.set(sib);
                        }
                        SUBMIT_SET.store(sub_id, std::sync::atomic::Ordering::Release);
                        SUBMIT_MASK.store(sub_mask, std::sync::atomic::Ordering::Release);
                        SUBMIT_ALONE.store(true, std::sync::atomic::Ordering::Release);
                        PLACED.store(true, std::sync::atomic::Ordering::Release);
                        tracing::info!(
                            mode = ?mode,
                            title_ccd = %format!("{title_mask:#x}"),
                            worker_ccd = %format!("{workers_mask:#x}"),
                            submit_core = %format!("{sub_mask:#x}"),
                            submit_set = sub_id,
                            "dual-CCD isolation active (VICTORY_OFF_TITLE_CCD): title on V-Cache CCD, Rust workers on other CCD, victory-submit on dedicated core"
                        );
                        let watch = std::thread::Builder::new().name("victory-cores".to_owned()).spawn(|| {
                            keep_off_the_frames_cores("victory-cores");
                            loop {
                                keep_runtime_compiles_off_the_frames_cores();
                                std::thread::sleep(std::time::Duration::from_secs(2));
                            }
                        });
                        if let Err(error) = watch {
                            tracing::warn!(%error, "the runtime's background compiles stay on the frames' cores");
                        }
                        return;
                    }
                }
            }
            OffTitleCcd::Off => {}
        }
        let mode = submit_core_mode();
        let (proc_sets, carved) = match mode {
            SubmitCore::VcacheCore => match carve_core(&sets, big) {
                Some((id, others)) => (others, Some(id)),
                None => (big.clone(), None),
            },
            SubmitCore::OtherCore => (big.clone(), carve_core(&sets, rest).map(|(id, _)| id)),
            SubmitCore::Off => (big.clone(), None),
        };
        let lps = sets.iter().filter(|s| proc_sets.contains(&s.0)).fold(0usize, |m, s| m | 1 << s.2);
        let every = sets.iter().fold(0usize, |m, s| m | 1 << s.2);
        let on = format!("{lps:#x}");
        if std::env::var_os("VICTORY_CACHE_CORES").is_none_or(|v| v != "1") {
            tracing::info!(on, "the process is not put on the logical processors under the larger cache (VICTORY_CACHE_CORES=1: it is)");
            carve_submit_core_alone();
            return;
        }
        let (mut ours, mut all) = (0usize, 0usize);
        // SAFETY: this process's own masks.
        if unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut ours, &mut all) } != 0 && ours & every != every {
            tracing::warn!(on, mask = %format!("{ours:#x}"), "the process was started with an affinity mask: it is not placed");
            return;
        }
        // SAFETY: our own process and a list of the system's own set ids.
        if unsafe { SetProcessDefaultCpuSets(GetCurrentProcess(), proc_sets.as_ptr(), proc_sets.len() as u32) } == 0 {
            tracing::warn!(error = %std::io::Error::last_os_error(), "the process could not be put on the larger cache's processors");
            return;
        }
        let _ = PROCESS_SETS.set(proc_sets);
        if let Some(id) = carved {
            SUBMIT_SET.store(id, std::sync::atomic::Ordering::Release);
        }
        PLACED.store(true, std::sync::atomic::Ordering::Release);
        tracing::info!(
            on,
            others = rest.len(),
            submit_core = ?mode,
            submit_set = carved.unwrap_or(0),
            "the process runs on the logical processors under the larger cache, pipeline makers, DirectStorage and the runtime's background compiles on the others (VICTORY_CACHE_CORES=1)"
        );
        let watch = std::thread::Builder::new().name("victory-cores".to_owned()).spawn(|| {
            keep_off_the_frames_cores("victory-cores");
            loop {
                keep_runtime_compiles_off_the_frames_cores();
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
        });
        if let Err(error) = watch {
            tracing::warn!(%error, "the runtime's background compiles stay on the frames' cores");
        }
    });
}

/// Where the process is not put on one half ([`place_process`]): on a processor of one core class
/// with two logical processors a core and six cores or more, one physical core (both its logical
/// processors) is kept for `victory-submit` alone, every other thread of the process off it, as
/// [`SubmitCore::VcacheCore`] does on a V-Cache half. The frame waits for that one thread; with an
/// SMT sibling running the title's or the translating threads it ran slower (Ryzen 7 H 260, 8 cores,
/// 16 threads: the submitting thread 50 ms a frame, the card idle behind it 16-63 ms).
/// The last core is taken (core 0 takes most interrupts). Off unless `VICTORY_SUBMIT_CORE_ALONE=1`
/// (and never with `VICTORY_SUBMIT_CORE=0`): on that laptop, median fps 19.0 with it against 19.6
/// without (one run each, inside the run-to-run noise of about 1.5 fps), 20.2-20.5 with it and
/// `VICTORY_WAIT_SPIN=500`; not shown to help yet.
/// Pure core-selection logic for [`carve_submit_core_alone`].
/// On a dual-CCD V-Cache CPU (`vcache` is `Some(big)`), picks the last physical
/// core on the V-Cache CCD (avoiding core 0 interrupts while keeping `victory-submit`
/// on the 96 MB 3D V-Cache) and returns ALL other cores across BOTH CCDs as
/// `others`, so the title and workers are never starved on a 6-core CCD.
/// On a uniform CPU (`vcache` is `None`), picks the last physical core overall.
fn pick_submit_core_alone(
    sets: &[(u32, u8, u8, u8)],
    vcache: Option<&[u32]>,
) -> Option<(u8, u32, usize, Vec<u32>)> {
    let mut cores: Vec<u8> = sets.iter().map(|s| s.3).collect();
    cores.sort_unstable();
    cores.dedup();
    if cores.len() < 6 || sets.len() < cores.len() * 2 {
        return None;
    }
    let core = vcache
        .and_then(|big| sets.iter().filter(|s| big.contains(&s.0)).map(|s| s.3).max())
        .unwrap_or_else(|| *cores.last().expect("six cores or more"));
    let &(id, _, primary_lp, _) = sets.iter().filter(|s| s.3 == core).min_by_key(|s| s.2)?;
    let others: Vec<u32> = sets.iter().filter(|s| s.3 != core).map(|s| s.0).collect();
    let mask = if u32::from(primary_lp) < usize::BITS { 1usize << primary_lp } else { 0 };
    (!others.is_empty()).then_some((core, id, mask, others))
}

fn carve_submit_core_alone() {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessAffinityMask, SetProcessDefaultCpuSets};
    if submit_core_mode() == SubmitCore::Off || !crate::prod_default!("VICTORY_SUBMIT_CORE_ALONE") {
        return;
    }
    let sets = cpu_sets();
    let classes: Vec<(u32, u8)> = sets.iter().map(|s| (s.0, s.1)).collect();
    // Two kinds of cores: the submitting thread is kept on the fast ones already.
    if !fast_of(&classes).is_empty() {
        return;
    }
    let vcache = halves().map(|(big, _)| big.as_slice());
    let Some((core, id, mask, others)) = pick_submit_core_alone(&sets, vcache) else {
        tracing::info!(logical = sets.len(), "no core kept for the submitting thread: fewer than six cores, or no SMT");
        return;
    };
    let every = sets.iter().fold(0usize, |m, s| m | 1 << s.2);
    let (mut ours, mut all) = (0usize, 0usize);
    // SAFETY: this process's own masks.
    if unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut ours, &mut all) } != 0 && ours & every != every {
        tracing::warn!(mask = %format!("{ours:#x}"), "the process was started with an affinity mask: no core kept for the submitting thread");
        return;
    }
    // SAFETY: our own process and a list of the system's own set ids.
    if unsafe { SetProcessDefaultCpuSets(GetCurrentProcess(), others.as_ptr(), others.len() as u32) } == 0 {
        tracing::warn!(error = %std::io::Error::last_os_error(), "no core kept for the submitting thread: the process's sets were refused");
        return;
    }
    let _ = PROCESS_SETS.set(others);
    SUBMIT_SET.store(id, std::sync::atomic::Ordering::Release);
    SUBMIT_MASK.store(mask, std::sync::atomic::Ordering::Release);
    SUBMIT_ALONE.store(true, std::sync::atomic::Ordering::Release);
    tracing::info!(
        core,
        set = id,
        mask = %format!("{mask:#x}"),
        vcache = vcache.is_some(),
        "a physical core kept for the submitting thread alone, every other thread across all remaining cores (VICTORY_SUBMIT_CORE_ALONE=1)"
    );
}

/// Whether [`carve_submit_core_alone`] kept a core for the submitting thread.
static SUBMIT_ALONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The runtime's "D3D Background Thread"s (shaders compiled again, for minutes after pipelines are
/// made or loaded) on the other half too: as threads of the process they take its default sets.
fn keep_runtime_compiles_off_the_frames_cores() {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, GetThreadDescription, OpenThread, SetThreadSelectedCpuSets, THREAD_QUERY_LIMITED_INFORMATION,
        THREAD_SET_LIMITED_INFORMATION,
    };
    static MOVED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let rest: &[u32] = if let Some((workers, _)) = OFF_TITLE_SETS.get() {
        workers.as_slice()
    } else if let Some((_, rest)) = placed() {
        rest.as_slice()
    } else {
        return;
    };
    let mut moved = 0;
    // SAFETY: a snapshot of our own, walked with a sized entry; handles opened here are closed, names freed as asked.
    unsafe {
        let own = GetCurrentProcessId();
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return;
        }
        let mut entry = THREADENTRY32 { dwSize: size_of::<THREADENTRY32>() as u32, ..Default::default() };
        let mut more = Thread32First(snapshot, &mut entry) != 0;
        while more {
            let thread = if entry.th32OwnerProcessID == own {
                OpenThread(THREAD_QUERY_LIMITED_INFORMATION | THREAD_SET_LIMITED_INFORMATION, 0, entry.th32ThreadID)
            } else {
                std::ptr::null_mut()
            };
            if !thread.is_null() {
                let mut name = std::ptr::null_mut();
                if GetThreadDescription(thread, &mut name) >= 0 && !name.is_null() {
                    let len = (0..).take_while(|&i| *name.add(i) != 0).count();
                    let text = String::from_utf16_lossy(std::slice::from_raw_parts(name, len));
                    LocalFree(name.cast());
                    if text.starts_with("D3D") && text.to_lowercase().contains("background") {
                        moved += usize::from(SetThreadSelectedCpuSets(thread, rest.as_ptr(), rest.len() as u32) != 0);
                    }
                }
                CloseHandle(thread);
            }
            more = Thread32Next(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    if moved > MOVED.swap(moved, std::sync::atomic::Ordering::Relaxed) {
        tracing::info!(threads = moved, "the runtime's background compiles run on the half the frames' are not on");
    }
}

/// The half the process was put on and the other one; `None` where it was not put on one.
fn placed() -> Option<&'static (Vec<u32>, Vec<u32>)> {
    halves().filter(|_| PLACED.load(std::sync::atomic::Ordering::Relaxed))
}

/// Asks the system to run the calling thread, one below the frame's in priority (a pipeline maker, DirectStorage's), on
/// the half the process was not put on ([`place_process`]); nothing where it was not. Parking goes before it.
pub(crate) fn keep_off_the_frames_cores(what: &str) {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadAffinityMask, SetThreadSelectedCpuSets,
    };
    if let Some((workers, mask)) = OFF_TITLE_SETS.get() {
        static BG_CORE_NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        if pin_worker_physical_core(what, &BG_CORE_NEXT, true) {
            return;
        }
        // SAFETY: our own thread and valid system CPU set ids / mask on the worker CCD.
        let _ = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), workers.as_ptr(), workers.len() as u32) };
        if *mask != 0 {
            // SAFETY: our own thread and valid host CPU bitmask.
            let _ = unsafe { SetThreadAffinityMask(GetCurrentThread(), *mask) };
        }
        return;
    }
    let Some((_, rest)) = placed() else { return };
    // SAFETY: our own thread and a list of the system's own set ids.
    if unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), rest.as_ptr(), rest.len() as u32) } == 0 {
        tracing::warn!(what, error = %std::io::Error::last_os_error(), "the thread could not be kept off the frames' cores");
    }
}

/// `VICTORY_PIPELINE_FAST_CORES=n`: a pipeline worker making one that took
/// 10 s or more before (the slow list's time) is kept on the fast cores from
/// logical processor `n` on while it makes it, and let go after; the `n`
/// below it are left to other programs. Unset: off. A program that takes
/// minutes to translate can otherwise end up on a slow core.
pub(crate) fn hold_long_on_fast_cores() -> bool {
    long_from().is_some()
}

fn long_from() -> Option<u8> {
    static FROM: std::sync::OnceLock<Option<u8>> = std::sync::OnceLock::new();
    *FROM.get_or_init(|| {
        let v = std::env::var("VICTORY_PIPELINE_FAST_CORES").ok()?;
        v.trim().parse().ok()
    })
}

/// Keeps the calling thread on those cores (`hold`), or puts it back where
/// [`keep_off_the_frames_cores`] had it.
pub(crate) fn hold_on_fast_cores(hold: bool) {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadSelectedCpuSets};
    static FAST: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    let fast = FAST.get_or_init(|| {
        let from = long_from().unwrap_or(0);
        let mut fast = fast_from(&cpu_sets(), from);
        if let Some((_, rest)) = placed() {
            fast.retain(|id| rest.contains(id));
        }
        tracing::info!(fast = fast.len(), from, "long pipelines are kept on the fast cores");
        fast
    });
    if fast.is_empty() {
        return;
    }
    let back = placed().map(|h| &h.1);
    let (list, n) = match (hold, back) {
        (true, _) => (fast.as_ptr(), fast.len() as u32),
        (false, Some(rest)) => (rest.as_ptr(), rest.len() as u32),
        (false, None) => (std::ptr::null(), 0),
    };
    // SAFETY: our own thread and a list of the system's own set ids (or none,
    // which clears the selection).
    if unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), list, n) } == 0 {
        tracing::warn!(hold, error = %std::io::Error::last_os_error(), "the pipeline worker's processors could not be set");
    }
}

/// The logical-processor bitmask covering the non-title worker CCD (e.g.
/// `0x00fff000` on a 7900X3D) when dual-CCD placement is active, or `None` on
/// uniform / unplaced CPUs. Used to keep background helper threads and child
/// processes (such as `ffmpeg` during GPU recording) strictly off the title's
/// V-Cache cores without pinning them to a single physical core.
pub(crate) fn off_frames_affinity_mask() -> Option<usize> {
    if let Some((_, mask)) = OFF_TITLE_SETS.get()
        && *mask != 0
    {
        return Some(*mask);
    }
    let (_, rest) = placed()?;
    let sets = cpu_sets();
    let mask = sets
        .iter()
        .filter(|s| rest.contains(&s.0) && u32::from(s.2) < usize::BITS)
        .fold(0usize, |m, s| m | (1usize << s.2));
    (mask != 0).then_some(mask)
}

/// Keeps a low-priority background thread (such as `victory-record`) across
/// the whole non-title worker CCD at `THREAD_PRIORITY_BELOW_NORMAL` so it
/// never steals CCD0 V-Cache cycles from the title or `victory-submit`, while
/// letting the Windows scheduler pick whichever worker-CCD core is least busy.
pub(crate) fn keep_low_priority_off_title(what: &str) {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadAffinityMask, SetThreadPriority, SetThreadSelectedCpuSets,
        THREAD_PRIORITY_BELOW_NORMAL,
    };
    // SAFETY: lowering only our own background thread's priority.
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
    if let Some((workers, mask)) = OFF_TITLE_SETS.get() {
        // SAFETY: our own thread and valid worker-CCD CPU set IDs / mask.
        unsafe {
            let _ = SetThreadSelectedCpuSets(GetCurrentThread(), workers.as_ptr(), workers.len() as u32);
            if *mask != 0 {
                let _ = SetThreadAffinityMask(GetCurrentThread(), *mask);
            }
        }
        tracing::debug!(what, mask = %format!("{mask:#x}"), "low-priority worker isolated to non-title CCD");
        return;
    }
    if let Some((_, rest)) = placed() {
        // SAFETY: our own thread and valid non-title CPU set IDs.
        let _ = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), rest.as_ptr(), rest.len() as u32) };
        if let Some(mask) = off_frames_affinity_mask() {
            // SAFETY: our own thread and valid non-title bitmask.
            let _ = unsafe { SetThreadAffinityMask(GetCurrentThread(), mask) };
        }
    }
}

/// Pure env-value parser for `VICTORY_STREAMING_SPILL` (enabled by default;
/// only `"0"` disables it).
fn streaming_spill_for(val: Option<&str>) -> bool {
    val.map(str::trim) != Some("0")
}

/// Whether background streaming workers (`dstorage`, `uploads ahead`,
/// `victory-heap-textures`, `victory-tex-prep`) may spill onto idle V-Cache
/// cores when the worker CCD is saturated (`VICTORY_STREAMING_SPILL`, on by
/// default; set `=0` to pin streaming strictly to CCD1), using soft CCD1
/// ideal-processor hints and `BELOW_NORMAL` priority while strictly excluding
/// `victory-submit`'s dedicated core and SMT sibling (`ALL_BUT_SUBMIT`).
pub(crate) fn streaming_spill_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| streaming_spill_for(std::env::var("VICTORY_STREAMING_SPILL").ok().as_deref()))
}

fn streaming_spill_on() -> bool {
    streaming_spill_enabled()
}

/// Places a streaming I/O or texture-upload worker thread: when dual-CCD
/// isolation carved `ALL_BUT_SUBMIT`, allows the thread on all non-submit
/// cores across both CCDs with a soft `SetThreadIdealProcessor` preference
/// toward worker-CCD cores and sets its priority (typically `BELOW_NORMAL` so
/// it uses idle CCD0 headroom during driving bursts without preempting
/// `NORMAL` title threads or ever touching `victory-submit`'s dedicated core).
pub(crate) fn keep_streaming_worker(what: &str, priority: i32) {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadAffinityMask, SetThreadIdealProcessor, SetThreadPriority,
        SetThreadSelectedCpuSets,
    };
    // Guard against 8C/16T audio crackling & `prep_ms` priority inversion
    // (`3ab56a9`): background streaming workers must never exceed `NORMAL` (0)
    // on <=16T CPUs where they would otherwise preempt audio or `Host::submit`.
    let max_prio = if std::thread::available_parallelism().map_or(16, |n| n.get()) <= 16 { 0 } else { 2 };
    let clamped = priority.clamp(-2, max_prio);
    if streaming_spill_on()
        && let Some((all_sets, mask, worker_lps)) = ALL_BUT_SUBMIT.get()
    {
        // SAFETY: our own thread and valid system CPU set IDs / mask excluding `victory-submit`.
        unsafe {
            let _ = SetThreadSelectedCpuSets(GetCurrentThread(), all_sets.as_ptr(), all_sets.len() as u32);
            if *mask != 0 {
                let _ = SetThreadAffinityMask(GetCurrentThread(), *mask);
            }
            if !worker_lps.is_empty() {
                static NEXT_IDEAL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                let idx = NEXT_IDEAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let lp = u32::from(worker_lps[idx % worker_lps.len()]);
                let _ = SetThreadIdealProcessor(GetCurrentThread(), lp);
            }
            SetThreadPriority(GetCurrentThread(), clamped);
        }
        static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::info!(
                what,
                sets = all_sets.len(),
                mask = %format!("{mask:#x}"),
                priority = clamped,
                "streaming workers allowed on all non-submit cores with soft CCD1 hints (VICTORY_STREAMING_SPILL=1)"
            );
        }
        return;
    }
    keep_off_the_frames_cores(what);
    // SAFETY: setting our own thread's priority.
    unsafe {
        SetThreadPriority(GetCurrentThread(), clamped);
    }
}

/// Constrains a spawned child process (by Win32 `HANDLE`, e.g. `ffmpeg.exe`)
/// to all non-submit logical cores across both CCDs at `BELOW_NORMAL` priority
/// when `ALL_BUT_SUBMIT` is available (so recording floats onto idle V-Cache
/// logical cores without stealing saturated worker-CCD cores from `victory-list-*`
/// / `victory-wide`, without preempting `NORMAL` title threads, and without ever
/// touching `victory-submit`'s dedicated core). Falls back to worker-CCD pinning.
pub(crate) fn pin_child_process_off_submit(process_handle: *mut std::ffi::c_void, what: &str) {
    use windows_sys::Win32::System::Threading::{
        BELOW_NORMAL_PRIORITY_CLASS, SetPriorityClass, SetProcessAffinityMask,
    };
    if process_handle.is_null() {
        return;
    }
    // SAFETY: `process_handle` is a live Win32 process handle owned by the caller.
    let _ = unsafe { SetPriorityClass(process_handle, BELOW_NORMAL_PRIORITY_CLASS) };
    if let Some((_, mask, _)) = ALL_BUT_SUBMIT.get()
        && *mask != 0
    {
        // SAFETY: valid process handle and non-submit logical-processor bitmask.
        let ok = unsafe { SetProcessAffinityMask(process_handle, *mask) } != 0;
        if ok {
            tracing::info!(what, mask = %format!("{mask:#x}"), "child process placed off submit core at BELOW_NORMAL");
        } else {
            tracing::warn!(what, mask = %format!("{mask:#x}"), error = %std::io::Error::last_os_error(), "could not place child process off submit core");
        }
        return;
    }
    pin_child_process_off_title(process_handle, what);
}

/// Places the background GPU recorder thread (`victory-record`) across all
/// non-submit logical cores at `THREAD_PRIORITY_BELOW_NORMAL` when
/// `ALL_BUT_SUBMIT` is available, preventing pipe/NV12 I/O from competing with
/// saturated CCD1 list-translation/refresh workers while never touching
/// `victory-submit`'s dedicated core or preempting `NORMAL` title threads.
pub(crate) fn keep_recorder_off_submit(what: &str) {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadAffinityMask, SetThreadPriority, SetThreadSelectedCpuSets,
        THREAD_PRIORITY_BELOW_NORMAL,
    };
    if let Some((all_sets, mask, _)) = ALL_BUT_SUBMIT.get() {
        // SAFETY: our own thread and valid non-submit CPU set IDs / bitmask.
        unsafe {
            let _ = SetThreadSelectedCpuSets(GetCurrentThread(), all_sets.as_ptr(), all_sets.len() as u32);
            if *mask != 0 {
                let _ = SetThreadAffinityMask(GetCurrentThread(), *mask);
            }
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        }
        tracing::info!(what, mask = %format!("{mask:#x}"), "recorder worker placed off submit core at BELOW_NORMAL");
        return;
    }
    keep_low_priority_off_title(what);
}

/// Constrains a spawned child process (by Win32 `HANDLE`, e.g. `ffmpeg.exe`)
/// to the non-title worker CCD bitmask when dual-CCD isolation is active.
pub(crate) fn pin_child_process_off_title(process_handle: *mut std::ffi::c_void, what: &str) {
    use windows_sys::Win32::System::Threading::SetProcessAffinityMask;
    let Some(mask) = off_frames_affinity_mask() else {
        return;
    };
    if process_handle.is_null() {
        return;
    }
    // SAFETY: `process_handle` is a live Win32 process handle owned by the caller
    // and `mask` is a valid non-zero group-0 logical-processor affinity mask.
    let ok = unsafe { SetProcessAffinityMask(process_handle, mask) } != 0;
    if ok {
        tracing::info!(what, mask = %format!("{mask:#x}"), "child process isolated to non-title CCD");
    } else {
        tracing::warn!(what, mask = %format!("{mask:#x}"), error = %std::io::Error::last_os_error(), "could not isolate child process to non-title CCD");
    }
}

/// The logical processors [`keep_off_the_frames_cores`] puts a thread on: the other half where
/// the process was placed, else all of them.
pub(crate) fn off_the_frames_cores() -> usize {
    placed().map_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()), |h| h.1.len())
}

/// `VICTORY_FAST_CORES`: 0: no thread asks; 1: the threads a frame waits for
/// one by one; 2 (the default): the threads they share their work with too;
/// 3: those that work beside the rest as well (lists translated, descriptors
/// made): more threads by then than the fast cores run at a time, while the
/// slow ones stood idle.
fn stage() -> u32 {
    static STAGE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *STAGE.get_or_init(|| std::env::var("VICTORY_FAST_CORES").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(2))
}

/// Places the single submitting thread (`victory-submit`): on a dual-CCD V-Cache processor
/// with [`SubmitCore::VcacheCore`] / [`SubmitCore::OtherCore`], gives it its own dedicated
/// physical core (no SMT sibling contention) and `THREAD_PRIORITY_HIGHEST` (unless
/// `VICTORY_SUBMIT_PRIORITY` overrides it).
pub(crate) fn keep_submit_core(what: &str) {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadAffinityMask, SetThreadPriority, SetThreadSelectedCpuSets,
        THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_HIGHEST,
    };
    keep_on_fast_cores(what);
    let prio = match std::env::var("VICTORY_SUBMIT_PRIORITY").ok().and_then(|v| v.trim().parse::<i32>().ok()) {
        Some(p) => p.clamp(-2, 2),
        None => {
            if PLACED.load(std::sync::atomic::Ordering::Acquire) || SUBMIT_ALONE.load(std::sync::atomic::Ordering::Acquire) {
                THREAD_PRIORITY_HIGHEST
            } else {
                THREAD_PRIORITY_ABOVE_NORMAL
            }
        }
    };
    // SAFETY: our own thread.
    unsafe { SetThreadPriority(GetCurrentThread(), prio) };
    let id = SUBMIT_SET.load(std::sync::atomic::Ordering::Acquire);
    let mask = SUBMIT_MASK.load(std::sync::atomic::Ordering::Acquire);
    if id != 0 {
        let ids = [id];
        // SAFETY: our own thread and a valid system CPU set id.
        let set_ok = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), 1) } != 0;
        if mask != 0 {
            // SAFETY: our own thread and dedicated submit-core bitmask.
            let _ = unsafe { SetThreadAffinityMask(GetCurrentThread(), mask) };
        }
        if set_ok {
            tracing::info!(what, set = id, mask = %format!("{mask:#x}"), priority = prio, "submitting thread placed on dedicated core (VICTORY_SUBMIT_CORE)");
        } else {
            tracing::warn!(what, error = %std::io::Error::last_os_error(), "could not pin submitting thread to dedicated core");
        }
    }
}

/// Asks the system to run the calling thread, which a frame waits for, on
/// the fast cores only, where the processor has two kinds. That fork's submit
/// thread was found on a slow one in 1,529 looks of 24,021. (A selection holds
/// unless its processors are parked.) The title's threads are not asked for.
pub(crate) fn keep_on_fast_cores(what: &str) {
    ask(what, 1);
}

/// Placement policy for the write-watch asking thread (`victory-ask`) via
/// `VICTORY_ASK_CORE`:
/// - `sibling` (default): pin `victory-ask` onto `victory-submit`'s otherwise
///   idle SMT sibling (`SUBMIT_SIBLING`, e.g. `0x800` LP 11 on CCD0 Core 5) at
///   `THREAD_PRIORITY_HIGHEST`, eliminating CCD1 worker contention and cross-CCD
///   Infinity Fabric bounce on `AskSlot`/`JOURNAL`/`WRITTEN_EPOCHS`.
/// - `core`: pin onto `WORKER_CORES[0]` (highest CCD1 physical core) at
///   `THREAD_PRIORITY_HIGHEST`.
/// - `ccd1` / `off`: existing floating CCD1 (`0xfff000`) path for 0-rebuild A/B.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum AskCore {
    Sibling,
    Core,
    Ccd1,
}

fn ask_core_mode_for(val: Option<&str>) -> AskCore {
    match val.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("core") | Some("ccd1_core") => AskCore::Core,
        Some("ccd1") | Some("off") | Some("0") => AskCore::Ccd1,
        Some("sibling") | Some("sib") | Some("1") | None => AskCore::Sibling,
        _ => AskCore::Sibling,
    }
}

fn ask_core_mode() -> AskCore {
    static MODE: std::sync::OnceLock<AskCore> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| ask_core_mode_for(std::env::var("VICTORY_ASK_CORE").ok().as_deref()))
}

/// Places the write-watch asking thread (`victory-ask`): runs at
/// `THREAD_PRIORITY_HIGHEST` so it wakes immediately without queueing behind
/// background command-list translators while `victory-submit` spins waiting.
pub(crate) fn keep_ask_core(what: &str) {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadAffinityMask, SetThreadPriority, SetThreadSelectedCpuSets,
        THREAD_PRIORITY_HIGHEST,
    };
    if !submit_sibling_on() {
        match ask_core_mode() {
            AskCore::Sibling => {
                if let Some(&(sib_id, sib_mask)) = SUBMIT_SIBLING.get() {
                    let ids = [sib_id];
                    // SAFETY: our own thread and valid SMT-sibling CPU set ID / bitmask.
                    let _ = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), 1) };
                    if sib_mask != 0 {
                        // SAFETY: our own thread and valid SMT-sibling bitmask.
                        let _ = unsafe { SetThreadAffinityMask(GetCurrentThread(), sib_mask) };
                    }
                    // SAFETY: our own thread.
                    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
                    tracing::info!(
                        what,
                        set = sib_id,
                        mask = %format!("{sib_mask:#x}"),
                        mode = "sibling",
                        "victory-ask placed on submit core SMT sibling (VICTORY_ASK_CORE=sibling)"
                    );
                    return;
                }
            }
            AskCore::Core => {
                if let Some(cores) = WORKER_CORES.get()
                    && let Some((set_ids, mask)) = cores.first()
                {
                    // SAFETY: our own thread and valid single-core CPU set IDs / bitmask.
                    let _ = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), set_ids.as_ptr(), set_ids.len() as u32) };
                    if *mask != 0 {
                        // SAFETY: our own thread and valid single-core bitmask.
                        let _ = unsafe { SetThreadAffinityMask(GetCurrentThread(), *mask) };
                    }
                    // SAFETY: our own thread.
                    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
                    tracing::info!(
                        what,
                        mask = %format!("{mask:#x}"),
                        mode = "core",
                        "victory-ask placed on dedicated worker core (VICTORY_ASK_CORE=core)"
                    );
                    return;
                }
            }
            AskCore::Ccd1 => {}
        }
    }
    keep_on_fast_cores(what);
    // SAFETY: our own thread.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
}

/// [`keep_on_fast_cores`] for background copy-back / landing workers
/// (`victory-relay`, `victory-land`). When dual-CCD isolation places workers on
/// the worker CCD, keeps them at `THREAD_PRIORITY_NORMAL` so background readback
/// never preempts critical-path `victory-wide`, `victory-send`, or `victory-ask`.
pub(crate) fn keep_background_on_fast_cores(what: &str) {
    if OFF_TITLE_SETS.get().is_some() && !stays_on_title_vcache(off_title_ccd_mode(), what) {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_NORMAL};
        select_fast_cores(what, 2);
        // SAFETY: our own thread.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL) };
        return;
    }
    ask(what, 2);
}

/// [`keep_on_fast_cores`] for one of the threads a submission's preparing or
/// a landing shares its work with.
pub(crate) fn keep_helper_on_fast_cores(what: &str) {
    ask(what, 2);
}

/// [`keep_on_fast_cores`] for one of many threads whose work is ahead of what
/// a frame waits for.
pub(crate) fn keep_many_on_fast_cores(what: &str) {
    ask(what, 3);
}

/// `VICTORY_LIST_PRIORITY` (`-2..=2`) if set; else `BELOW_NORMAL` when placed
/// on one V-Cache CCD, or `helper_prio` (`VICTORY_HELPER_PRIORITY`) otherwise.
fn list_priority_for(is_placed: bool, override_val: Option<&str>, helper_prio: Option<i32>) -> Option<i32> {
    if let Some(p) = override_val.and_then(|v| v.trim().parse::<i32>().ok()) {
        return Some(p.clamp(-2, 2));
    }
    if is_placed {
        Some(windows_sys::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL)
    } else {
        helper_prio
    }
}

/// Whether command-list translators (`victory-list-*`) should run on the
/// non-V-Cache CCD (`VICTORY_LIST_CCD=other` or `1`) when the process is placed
/// on the V-Cache CCD (`VICTORY_CACHE_CORES=1`). Unlike `VICTORY_OFF_TITLE_CCD`,
/// this keeps `victory-wide`, `victory-relay`, `victory-land`, and `victory-send`
/// on the V-Cache CCD alongside `victory-submit` and the title (avoiding cross-CCD
/// `GUARDS`/`Shadow` cache bouncing) while offloading ~250 thread-ms/frame of
/// independent command-list translation onto the idle 6C/12T frequency CCD.
fn list_on_other_ccd() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        matches!(
            std::env::var("VICTORY_LIST_CCD").ok().as_deref().map(str::trim),
            Some("1") | Some("other") | Some("ccd1")
        )
    })
}

/// Opt-in soft-CCD1 placement for `victory-list-*` (`VICTORY_LIST_SOFT_CCD=1`,
/// default off: hard CCD1 isolation in `VcacheSubmit` avoids stealing V-Cache
/// cores from `victory-wide`, measured `a143b`).
fn list_soft_ccd() -> bool {
    crate::asked_for!("VICTORY_LIST_SOFT_CCD")
}

/// Priority and core selection for command-list translators (`victory-list-*`).
/// When placed on one V-Cache CCD, inherits its CPU sets and yields via `BELOW_NORMAL`,
/// unless `VICTORY_LIST_CCD=other` isolates them onto the other CCD at full priority.
pub(crate) fn keep_list_worker(what: &str) {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadAffinityMask, SetThreadIdealProcessor, SetThreadPriority,
        SetThreadSelectedCpuSets, THREAD_PRIORITY_NORMAL,
    };
    let isolated_other = list_on_other_ccd() && placed().is_some() && OFF_TITLE_SETS.get().is_none();
    let soft_vcache_list = matches!(
        off_title_ccd_mode(),
        OffTitleCcd::VcacheSubmit | OffTitleCcd::VcacheAll
    ) && list_soft_ccd()
        && ALL_BUT_SUBMIT.get().is_some();
    if soft_vcache_list
        && let Some((all_sets, mask, worker_lps)) = ALL_BUT_SUBMIT.get()
    {
        // Note: on Windows, `SetThreadSelectedCpuSets` and `SetThreadAffinityMask`
        // intersect as HARD constraints. Pass ALL non-submit CPU sets (22 LPs on
        // 7900X3D) so the thread can freely spill onto idle CCD0 cores, and use
        // `SetThreadIdealProcessor` for a true SOFT preference toward CCD1 cores.
        // SAFETY: our own thread and valid system CPU set ids / bitmask excluding submit core.
        let _ = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), all_sets.as_ptr(), all_sets.len() as u32) };
        if *mask != 0 {
            // SAFETY: our own thread and valid non-submit affinity mask.
            let _ = unsafe { SetThreadAffinityMask(GetCurrentThread(), *mask) };
        }
        if !worker_lps.is_empty() {
            static NEXT_IDEAL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let idx = NEXT_IDEAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let lp = u32::from(worker_lps[idx % worker_lps.len()]);
            // SAFETY: our own thread and a valid group-0 logical processor index.
            let _ = unsafe { SetThreadIdealProcessor(GetCurrentThread(), lp) };
        }
        static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::info!(
                what,
                sets = all_sets.len(),
                mask = %format!("{mask:#x}"),
                worker_lps = ?worker_lps,
                "list translators allowed on all non-submit cores with soft CCD1 ideal-processor hints (VICTORY_LIST_SOFT_CCD=1)"
            );
        }
    } else if isolated_other {
        keep_off_the_frames_cores(what);
    } else if OFF_TITLE_SETS.get().is_some() {
        static LIST_CORE_NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        if !pin_worker_physical_core(what, &LIST_CORE_NEXT, false) {
            select_fast_cores(what, 3);
        }
    } else {
        select_fast_cores(what, 3);
    }
    let env = std::env::var("VICTORY_LIST_PRIORITY").ok();
    // When spilling onto CCD0 under `soft_vcache_list`, run at NORMAL (0) so
    // title threads are never preempted; under dual-CCD worker isolation
    // (`OFF_TITLE_SETS.is_some()`), also keep `victory-list-*` at NORMAL (0)
    // strictly below critical-path `victory-wide`/`victory-send` (+1) and
    // `victory-ask` (+2) so background list translation never preempts
    // synchronous submit-thread refresh waves (measured on RTX 4090 D
    // `PID 20924` vs `12952`: `cpu_submit 23.40 -> 21.16 ms`, `refreshes 10.48
    // -> 9.37 ms`, `gpu_gap_behind 6.73 -> 5.59 ms`, `DRIVE 1% Low 9.94 -> 14.34 FPS`).
    let shares_title_ccd =
        PLACED.load(std::sync::atomic::Ordering::Acquire) && OFF_TITLE_SETS.get().is_none() && !isolated_other;
    let default_prio = if soft_vcache_list || OFF_TITLE_SETS.get().is_some() {
        Some(THREAD_PRIORITY_NORMAL)
    } else {
        helper_priority()
    };
    if let Some(priority) = list_priority_for(shares_title_ccd, env.as_deref(), default_prio) {
        // SAFETY: this thread's own priority.
        let set = unsafe { SetThreadPriority(GetCurrentThread(), priority) } != 0;
        tracing::debug!(what, priority, set, isolated_other, soft_vcache_list, "list translator priority (VICTORY_LIST_PRIORITY)");
    }
}

/// The priority our own threads that a frame waits for, and those they share
/// their work with, run at (`VICTORY_HELPER_PRIORITY=<n>`, a thread priority
/// from -2 to 2; not given: as made, normal, the submitting thread above
/// normal). On a placed V-Cache CCD, [`keep_list_worker`] overrides list
/// translators to `BELOW_NORMAL` so they yield to submit helpers and title work.
fn helper_priority() -> Option<i32> {
    static PRIORITY: std::sync::OnceLock<Option<i32>> = std::sync::OnceLock::new();
    *PRIORITY.get_or_init(|| match std::env::var("VICTORY_HELPER_PRIORITY") {
        Ok(v) => v.trim().parse::<i32>().ok().map(|p| p.clamp(-2, 2)),
        Err(_) if !cfg!(test) => Some(1),
        Err(_) => None,
    })
}

fn ask(what: &str, from: u32) {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority};
    if let Some(priority) = helper_priority() {
        // SAFETY: this thread's own priority.
        let set = unsafe { SetThreadPriority(GetCurrentThread(), priority) } != 0;
        tracing::debug!(what, priority, set, "the thread's priority (VICTORY_HELPER_PRIORITY)");
    }
    select_fast_cores(what, from);
}

fn select_fast_cores(what: &str, from: u32) {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadAffinityMask, SetThreadSelectedCpuSets,
    };
    if submit_sibling_on()
        && matches!(what, "victory-send" | "victory-heap-sync" | "victory-ask")
        && let Some(&(sib_id, sib_mask)) = SUBMIT_SIBLING.get()
    {
        let ids = [sib_id];
        // SAFETY: our own thread and valid SMT-sibling CPU set ID / bitmask.
        let _ = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), 1) };
        let _ = unsafe { SetThreadAffinityMask(GetCurrentThread(), sib_mask) };
        tracing::info!(
            what,
            set = sib_id,
            mask = %format!("{sib_mask:#x}"),
            "submit-adjacent helper placed on submit core SMT sibling (VICTORY_SUBMIT_SIBLING=1)"
        );
        return;
    }
    if what != "victory-submit"
        && !stays_on_title_vcache(off_title_ccd_mode(), what)
        && let Some((workers, mask)) = OFF_TITLE_SETS.get()
    {
        // SAFETY: our own thread and valid system CPU set ids / mask on the worker CCD.
        let _ = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), workers.as_ptr(), workers.len() as u32) };
        if *mask != 0 {
            // SAFETY: our own thread and valid worker-CCD bitmask.
            let _ = unsafe { SetThreadAffinityMask(GetCurrentThread(), *mask) };
        }
        return;
    }
    if stage() < from {
        return;
    }
    static FAST: std::sync::OnceLock<(Vec<u32>, usize)> = std::sync::OnceLock::new();
    let (fast, of) = FAST.get_or_init(|| {
        let sets = cpu_sets();
        let classes: Vec<(u32, u8)> = sets.iter().map(|s| (s.0, s.1)).collect();
        (fast_of(&classes), sets.len())
    });
    // All alike (or nothing known): nothing to ask for.
    if fast.is_empty() {
        return;
    }
    // SAFETY: our own thread and a list of the system's own set ids.
    let ok = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), fast.as_ptr(), fast.len() as u32) };
    if ok == 0 {
        tracing::warn!(what, error = %std::io::Error::last_os_error(), "the thread could not be kept on the fast cores");
    } else {
        tracing::info!(what, fast = fast.len(), of, "the thread is kept on the fast cores (VICTORY_FAST_CORES=0: not)");
    }
}

/// Whether the threads the submitting thread waits for run at its priority
/// (`VICTORY_HELPER_PRIORITY`, on unless `0`; `VICTORY_AB` can flip it while
/// the title runs): above normal, ahead of the title's threads and of the
/// threads that translate lists. They are the threads that spread its work
/// (`shadow::wide`, the pools of `land`), the one that makes the heaps'
/// records and the one that passes over the heap's views beside the lists.
///
/// On a processor with six cores (i5-12400F, 12 threads) the title's threads
/// and eight translating lists kept every core busy, and the submitting
/// thread (above normal since `queue::behind`) stood waiting for helpers at
/// normal priority that were not running. Measured with `VICTORY_AB` in one
/// run (run10, Series S at 540p, medians of 5-second windows in the world,
/// off / on): 8.6 / 9.6 fps, refreshes 23.1 / 17.6 ms a frame, waiting for
/// the heaps' records 6.2 / 2.5 ms, the card idle behind the submitting
/// thread 24.7 / 13.2 ms. Lowering the translating threads below normal as
/// well made each list call about 5 % slower, with no clear gain of its own.
fn helpers_raised() -> bool {
    crate::toggled!("VICTORY_HELPER_PRIORITY")
}

/// A helper's priority ([`helpers_raised`]). [`Self::keep`] is called before
/// each piece of work; it asks the system only when the switch has changed.
pub(crate) struct Priority {
    applied: Option<bool>,
    background: bool,
}

impl Priority {
    pub(crate) fn new() -> Self {
        let mut priority = Self { applied: None, background: false };
        priority.keep();
        priority
    }

    /// Background helper priority (`victory-land`): stays `NORMAL` when isolated
    /// onto the worker CCD so readback merges never preempt `victory-wide` or
    /// `victory-send`, while preserving `VICTORY_HELPER_PRIORITY` on single-CCD CPUs.
    pub(crate) fn background() -> Self {
        let mut priority = Self { applied: None, background: true };
        priority.keep();
        priority
    }

    pub(crate) fn keep(&mut self) {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_NORMAL,
        };
        let on = helpers_raised() && !(self.background && OFF_TITLE_SETS.get().is_some());
        if self.applied == Some(on) {
            return;
        }
        let priority = if on {
            helper_priority().unwrap_or(THREAD_PRIORITY_ABOVE_NORMAL)
        } else {
            THREAD_PRIORITY_NORMAL
        };
        // SAFETY: our own thread.
        unsafe { SetThreadPriority(GetCurrentThread(), priority) };
        self.applied = Some(on);
    }
}

/// `VICTORY_CPU_LOG=1`: once a second, for the title memory copies and the
/// heap pass, the time each thread spent at them by the logical processor it
/// was on when a piece ended (`GetCurrentProcessorNumber`), and the share of
/// it on the fast cores. Off by default.
pub(crate) mod log {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, LazyLock, Mutex};

    pub(crate) const COPIES: usize = 0;
    pub(crate) const HEAP: usize = 1;
    const WHAT: [&str; 2] = ["copies", "heap pass"];
    const CPUS: usize = 64;

    static ON: LazyLock<bool> = LazyLock::new(|| std::env::var_os("VICTORY_CPU_LOG").is_some_and(|v| v == "1"));

    struct Thread {
        name: String,
        micros: [[AtomicU64; CPUS]; 2],
    }

    static THREADS: Mutex<Vec<Arc<Thread>>> = Mutex::new(Vec::new());

    thread_local! {
        static THIS: Arc<Thread> = {
            let this = Arc::new(Thread {
                name: std::thread::current().name().unwrap_or("title").to_owned(),
                micros: std::array::from_fn(|_| std::array::from_fn(|_| AtomicU64::new(0))),
            });
            THREADS.lock().unwrap_or_else(|e| e.into_inner()).push(this.clone());
            this
        };
    }

    /// `us` spent at `what` by the calling thread.
    pub(crate) fn note(what: usize, us: u64) {
        if !*ON {
            return;
        }
        static WATCHER: std::sync::Once = std::sync::Once::new();
        WATCHER.call_once(|| {
            std::thread::Builder::new().name("victory-cpu-log".into()).spawn(watch).ok();
        });
        // SAFETY: no arguments; the calling thread's processor number.
        let cpu = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcessorNumber() } as usize;
        THIS.with(|t| t.micros[what][cpu.min(CPUS - 1)].fetch_add(us, Ordering::Relaxed));
    }

    fn watch() {
        let sets = super::cpu_sets();
        let best = sets.iter().map(|c| c.1).max().unwrap_or(0);
        let fast = |cpu: usize| sets.iter().any(|c| c.2 as usize == cpu && c.1 == best);
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let threads = THREADS.lock().unwrap_or_else(|e| e.into_inner()).clone();
            for (what, name) in WHAT.iter().enumerate() {
                let (mut all, mut on_fast) = (0u64, 0u64);
                let mut by = std::collections::BTreeMap::<&str, ([u64; CPUS], usize)>::new();
                for t in &threads {
                    let taken: Vec<u64> = t.micros[what].iter().map(|m| m.swap(0, Ordering::Relaxed)).collect();
                    if taken.iter().all(|&us| us == 0) {
                        continue;
                    }
                    let entry = by.entry(&t.name).or_insert(([0; CPUS], 0));
                    entry.1 += 1;
                    for (cpu, &us) in taken.iter().enumerate() {
                        entry.0[cpu] += us;
                        all += us;
                        if fast(cpu) {
                            on_fast += us;
                        }
                    }
                }
                if all == 0 {
                    continue;
                }
                let threads: Vec<String> = by
                    .iter()
                    .map(|(name, (cpus, n))| {
                        let at: Vec<String> = cpus
                            .iter()
                            .enumerate()
                            .filter(|&(_, &us)| us >= 100)
                            .map(|(cpu, &us)| format!("{cpu}:{:.1}", us as f64 / 1e3))
                            .collect();
                        format!("{name} x{n} {:.1} ms [{}]", cpus.iter().sum::<u64>() as f64 / 1e3, at.join(" "))
                    })
                    .collect();
                tracing::info!(
                    "cpu {name} {:.1} ms, {:.0}% on the fast cores: {}",
                    all as f64 / 1e3,
                    on_fast as f64 * 100.0 / all as f64,
                    threads.join("; ")
                );
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/cores.rs"]
mod tests;
