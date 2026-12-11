use super::{Few, RecordHash};

#[test]
fn a_few_things_are_kept_in_order_however_many() {
    for n in 0..10u32 {
        let mut few: Few<u32, 4> = Few::default();
        (0..n).for_each(|i| few.push(n - i));
        assert_eq!(few.to_vec(), (0..n).map(|i| n - i).collect::<Vec<_>>());
        few.sort_unstable();
        assert_eq!(few.to_vec(), (1..=n).collect::<Vec<_>>());
    }
}

#[test]
fn records_that_differ_hash_apart() {
    let of = |records: &[[u32; 3]]| {
        let mut h = RecordHash::default();
        records.iter().for_each(|r| h.add(*r));
        h.0
    };
    let mut seen = std::collections::HashSet::new();
    // One record, one word or two of it different; runs of zeros; order.
    for a in 0..64u32 {
        for b in 0..64u32 {
            for c in [0, 1, 0x8000_0000, u32::MAX] {
                assert!(seen.insert(of(&[[a, b, c]])));
                assert!(seen.insert(of(&[[1, 2, 3], [a, b, c]])));
                assert!(seen.insert(of(&[[a, b, c], [1, 2, 3], [0, 0, 0]])));
            }
        }
    }
    assert!(seen.insert(of(&[])));
    // (One record of zeros is among the above.)
    let zeros: Vec<u64> = (2..100).map(|n| of(&vec![[0; 3]; n])).collect();
    assert!(zeros.iter().all(|h| seen.insert(*h)));
}

#[test]
fn bake_pass_budget_skips_full_heap_when_sources_on() {
    assert_eq!(super::resolve_bake_ms(None, true), 0);
    assert_eq!(super::resolve_bake_ms(None, false), 1500);
    assert_eq!(super::resolve_bake_ms(Some(250), true), 250);
    assert_eq!(super::resolve_bake_ms(Some(0), false), 0);
}

#[test]
fn hash_slots_discriminates_words_order_and_zero_runs() {
    let of = |records: &[[u32; 3]]| {
        let mut slots = vec![[0u32; 8]; records.len().max(1)];
        for (dst, src) in slots.iter_mut().zip(records) {
            dst[0] = src[0];
            dst[1] = src[1];
            dst[2] = src[2];
        }
        // SAFETY: `slots` holds at least `records.len()` 32-byte slots.
        unsafe { RecordHash::hash_slots(slots.as_ptr() as u64, records.len() as u32) }
    };
    let mut seen = std::collections::HashSet::new();
    for a in 0..64u32 {
        for b in 0..64u32 {
            for c in [0, 1, 0x8000_0000, u32::MAX] {
                assert!(seen.insert(of(&[[a, b, c]])));
                assert!(seen.insert(of(&[[1, 2, 3], [a, b, c]])));
                assert!(seen.insert(of(&[[a, b, c], [1, 2, 3], [0, 0, 0]])));
            }
        }
    }
    assert!(seen.insert(of(&[])));
    let zeros: Vec<u64> = (2..100).map(|n| of(&vec![[0; 3]; n])).collect();
    assert!(zeros.iter().all(|h| seen.insert(*h)));
}
