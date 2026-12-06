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
