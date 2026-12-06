#[test]
fn size_pages_are_recorded_and_found_by_the_page() {
    // (Addresses of their own: the pages are kept for the process.)
    assert!(!super::in_size_pages(0x7777_1000, 8));
    super::size_page(0x7777_1234);
    assert!(super::in_size_pages(0x7777_1230, 8));
    assert!(super::in_size_pages(0x7777_1000, 4096));
    assert!(!super::in_size_pages(0x7777_1ffc, 8));
    assert!(!super::in_size_pages(0x7777_1230, 0));
    super::size_page(0x7777_2000);
    assert!(super::in_size_pages(0x7777_1ffc, 8));
    assert!(!super::in_size_pages(0x7777_2ffc, 8));
}

use super::*;

/// A timed call is counted once with its time, and taking the numbers
/// leaves them at zero for the next line.
#[test]
fn timings_are_taken_once() {
    use std::sync::atomic::AtomicU64;
    static WHAT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    drop(timing::Timed::new(&WHAT));
    {
        let _timed = timing::Timed::new(&WHAT);
        std::hint::black_box(0);
    }
    let (calls, _nanos) = timing::take(&WHAT);
    assert_eq!(calls, 2);
    assert_eq!(timing::take(&WHAT), (0, 0));
}

#[test]
fn a_piece_takes_what_changed() {
    let mut title = [7u8; PIECE];
    let mut ours = vec![0u8; PIECE];
    assert_eq!(merge(&title, &mut ours, true), PIECE / 4);
    assert_eq!(ours, title);
    assert_eq!(merge(&title, &mut ours, false), 0);
    // A dword of it.
    title[41] = 8;
    assert_eq!(merge(&title, &mut ours, false), 1);
    assert_eq!(ours, title);
}

#[test]
fn a_packed_structure_is_known_by_its_header() {
    let header = |version: u32, nodes: u32| u64::from(version) | u64::from(nodes) << 32;
    assert_eq!(packed_len(header(0x8102_0006, 0x9a1a)), Some(0x9a1b * 64));
    // Unpacked, a top level, another version, no size, too big.
    assert_eq!(packed_len(header(0x8002_0006, 0x9a1a)), None);
    assert_eq!(packed_len(header(0x0000_0006, 5)), None);
    assert_eq!(packed_len(header(0x8102_0007, 5)), None);
    assert_eq!(packed_len(header(0x8102_0006, 0)), None);
    assert_eq!(packed_len(header(0x8102_0006, 1 << 21)), None);
}

#[test]
fn fault_budget_and_switch_have_sane_defaults() {
    assert_eq!(fault_pages(None), 16 << 10);
    assert_eq!(fault_pages(Some(" 2 ")), 32);
    assert_eq!(fault_pages(Some("0")), 16 << 10);
    assert_eq!(fault_pages(Some("nope")), 16 << 10);
    assert!(recycle_faults(None));
    assert!(recycle_faults(Some("1")));
    assert!(!recycle_faults(Some(" 0 ")));
}

#[test]
fn the_oldest_idle_fault_pages_go_back_first() {
    let mut held = Faults::default();
    for page in 1..=4 {
        held.add(page);
    }
    let gone = held.retire(2, |page| page == 2);
    assert_eq!(gone, [1, 3]);
    assert_eq!(held.len(), 2);
    assert!(held.live.contains(&2) && held.live.contains(&4));

    // A page given back with its packed structure is not counted twice.
    held.forgot(4);
    held.add(5);
    let gone = held.retire(1, |page| page == 5);
    assert_eq!(gone, [2]);
    assert_eq!(held.len(), 1);
    assert!(held.live.contains(&5));
}
