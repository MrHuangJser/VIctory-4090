//! Optional host-private residency sampling on the process-memory worker. The
//! census already collected virtual regions; the kernel query inspects only
//! page metadata. It neither reads the sampled bytes nor moves data to the GPU.
//!
//! (From the aio branch's d0ff75df, which also split the estimate by whether
//! mimalloc's page map recognized each sampled page. This tree links no
//! mimalloc and has no switchable allocator, so the estimate is one total.)

use super::{HOST, Kind, Region};
use std::time::Instant;
use windows_sys::Win32::System::ProcessStatus::{K32QueryWorkingSetEx, PSAPI_WORKING_SET_EX_INFORMATION};
use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const MAX_SAMPLES: u64 = 32_768;
const BATCH: usize = 1024;

/// Clip before sampling so that even a reservation crossing the cutoff only
/// contributes its host-address pages. VirtualQuery gives page-aligned regions.
fn host_range(r: &Region) -> Option<(usize, usize)> {
    if r.kind != Kind::Private { return None; }
    let end = r.base.checked_add(usize::try_from(r.size).ok()?)?;
    let start = r.base.max(HOST);
    (end > start).then(|| (start, end - start))
}

/// Choose one page uniformly within each stratum of the concatenated private
/// ranges. This bounds the calls even with thousands of tiny regions. Each
/// result represents exactly its stratum's bytes, including the final stratum.
fn samples(regions: &[Region], page: usize, limit: u64, mut seed: u64) -> Vec<(usize, u64)> {
    let mut ranges = regions.iter().filter_map(host_range).map(|(start, size)| (start, (size / page) as u64));
    let pages: u64 = ranges.clone().map(|(_, n)| n).sum();
    let count = pages.min(limit);
    if count == 0 { return Vec::new(); }
    let mut out = Vec::with_capacity(count as usize);
    let mut region_end = 0;
    let mut base = 0;
    let mut region_start = 0;
    let mut first = 0;
    for i in 0..count {
        let n = pages / count + u64::from(i < pages % count);
        // SplitMix64; vary pages between walks without an OS RNG per sample.
        seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut x = seed;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        let index = first + ((x ^ (x >> 31)) % n);
        while index >= region_end {
            region_start = region_end;
            let (next_base, length) = ranges.next().expect("sample index lies in the census");
            region_end += length;
            base = next_base;
        }
        out.push((base + (index - region_start) as usize * page, n * page as u64));
        first += n;
    }
    out
}

#[derive(Default)]
struct Totals {
    bytes: u64,
    resident: u64,
    query_failed: u64,
}

impl Totals {
    fn add(&mut self, weight: u64, valid: Option<bool>) {
        self.bytes += weight;
        match valid {
            Some(true) => self.resident += weight,
            None => self.query_failed += weight,
            Some(false) => {}
        }
    }
}

fn query_pages(entries: &mut [PSAPI_WORKING_SET_EX_INFORMATION]) -> bool {
    // SAFETY: the entries describe addresses in this process, with writable
    // output and an exact byte size. The pages themselves need not be valid.
    unsafe { K32QueryWorkingSetEx(GetCurrentProcess(), entries.as_mut_ptr().cast(), size_of_val(entries) as u32) != 0 }
}

/// `VICTORY_PRIVATE_RESIDENCY=1`: estimate which host-private committed
/// pages are in this process's working set: NT heaps, driver allocations and
/// stacks alike. Walking live NT heaps would lock them; the separate
/// `VICTORY_PROCESS_HEAPS` census remains opt-in.
pub(super) fn report(regions: &[Region], iteration: u64) {
    if !crate::asked_for!("VICTORY_PRIVATE_RESIDENCY") { return; }
    let began = Instant::now();
    let mut system = SYSTEM_INFO::default();
    // SAFETY: GetSystemInfo fills the supplied structure.
    unsafe { GetSystemInfo(&mut system) };
    let page = system.dwPageSize as usize;
    if page == 0 { return; }
    let sampled = samples(regions, page, MAX_SAMPLES, iteration);
    let mut host = Totals::default();
    let mut query = vec![PSAPI_WORKING_SET_EX_INFORMATION::default(); BATCH];
    for batch in sampled.chunks(BATCH) {
        let entries = &mut query[..batch.len()];
        for (entry, &(address, _)) in entries.iter_mut().zip(batch) {
            entry.VirtualAddress = address as *mut _;
        }
        let ok = query_pages(entries);
        for (entry, &(_, weight)) in entries.iter().zip(batch) {
            // SAFETY: every entry starts zeroed, so the union always holds Flags; its
            // value is only used when the query succeeded. Bit 0 is Valid.
            let valid = ok.then_some(unsafe { entry.VirtualAttributes.Flags } & 1 != 0);
            host.add(weight, valid);
        }
    }
    tracing::info!(samples = sampled.len(), sample_page_bytes = page,
        host_private_committed_bytes = host.bytes, est_resident_bytes = host.resident,
        unqueried_bytes = host.query_failed,
        elapsed_ms = began.elapsed().as_millis() as u64, "sampled host-private working set");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_weights_cover_disjoint_committed_host_pages() {
        let page = 4096;
        let region = |base, pages, kind| Region { base, size: (pages * page) as u64, kind };
        let ranges = [region(HOST - page, 2, Kind::Private), region(HOST + page, 6, Kind::Mapped),
            region(HOST + 10 * page, 1, Kind::Private), region(HOST + 32 * page, 9, Kind::Private)];
        let exact = samples(&ranges, page, MAX_SAMPLES, 0);
        assert_eq!(exact.len(), 11);
        for seed in 0..20 {
            let limited = samples(&ranges, page, 3, seed);
            assert_eq!(limited.len(), 3);
            assert_eq!(limited.iter().map(|&(_, w)| w).sum::<u64>(), 11 * page as u64);
            assert!(limited.windows(2).all(|p| p[0].0 < p[1].0));
            assert!(limited.iter().all(|(address, _)| exact.contains(&(*address, page as u64))));
        }
        assert!(samples(&[], page, 3, 0).is_empty());
    }

    #[test]
    fn kernel_query_reports_a_live_stack_page() {
        let mut byte = std::hint::black_box(23u8);
        let mut info = [PSAPI_WORKING_SET_EX_INFORMATION { VirtualAddress: (&raw mut byte).cast(), ..Default::default() }];
        assert!(query_pages(&mut info));
        // SAFETY: QueryWorkingSetEx initialized Flags for this address.
        assert_ne!(unsafe { info[0].VirtualAttributes.Flags } & 1, 0);
        assert_eq!(byte, 23);
    }

    #[test]
    fn failed_queries_stay_separate_from_nonresident_pages() {
        let mut t = Totals::default();
        t.add(20, Some(true)); t.add(8, Some(false)); t.add(12, None);
        assert_eq!((t.bytes, t.resident, t.query_failed), (40, 20, 12));
    }
}
