use super::{HEAP_ROUND, HeapRanges};

/// Round by round every slot is looked at again once, whatever was
/// written between, and what a slot holds is what was found last.
#[test]
fn every_slot_is_looked_at_again_in_a_round() {
    const SLOTS: u32 = 1000;
    let mut ranges = HeapRanges::default();
    ranges.set(7, None);
    assert_eq!(ranges.ranges().count(), 0);
    for slot in (0..SLOTS).step_by(3) {
        ranges.set(slot, Some(((), 0, 1)));
    }
    let parts = HEAP_ROUND as u32;
    for pass in 1..=HEAP_ROUND {
        let part = (pass % HEAP_ROUND) as u32;
        ranges.forget_part(part, parts);
        for slot in (0..SLOTS).step_by(3).filter(|slot| slot % parts == part) {
            assert!(ranges.is_none(slot), "slot {slot} not forgotten");
            ranges.set(slot, Some(((), pass, pass)));
        }
        assert_eq!(ranges.ranges().count(), SLOTS.div_ceil(3) as usize);
    }
    assert!(ranges.ranges().all(|r| r.1 != 0), "a slot not looked at in a round");
    ranges.set(3, None);
    assert_eq!(ranges.ranges().count(), SLOTS.div_ceil(3) as usize - 1);
}

/// The spans of 4,400 copies from the ranges of 72,000 slots, as a pass
/// makes them, by slot and from the table they were in. Run with
/// `--ignored --nocapture`.
#[test]
#[ignore]
fn spans_of_a_pass() {
    use std::collections::HashMap;
    use std::sync::Arc;
    let copies: Vec<Arc<u64>> = (0..4400).map(Arc::new).collect();
    let (mut table, mut slots) = (HashMap::new(), HeapRanges::default());
    for slot in 0..72_000u32 {
        let copy = &copies[slot as usize * 7919 % 4400];
        table.insert(slot, (copy.clone(), u64::from(slot), u64::from(slot) + 64));
        slots.set(slot, Some((copy.clone(), u64::from(slot), u64::from(slot) + 64)));
    }
    fn join<S: std::hash::BuildHasher + Default>(ranges: &mut dyn Iterator<Item = &(Arc<u64>, u64, u64)>) -> usize {
        let mut spans: HashMap<usize, (Arc<u64>, u64, u64), S> = HashMap::default();
        for (copy, from, to) in ranges {
            let span = spans.entry(Arc::as_ptr(copy) as usize).or_insert_with(|| (copy.clone(), *from, *to));
            span.1 = span.1.min(*from);
            span.2 = span.2.max(*to);
        }
        spans.len()
    }
    let best = |f: &mut dyn FnMut() -> usize| {
        (0..30)
            .map(|_| {
                let t = std::time::Instant::now();
                assert_eq!(f(), 4400);
                t.elapsed().as_secs_f64() * 1e3
            })
            .fold(f64::MAX, f64::min)
    };
    println!(
        "{:.2} ms from the table, {:.2} ms by slot",
        best(&mut || join::<std::hash::RandomState>(&mut table.values())),
        best(&mut || join::<std::hash::BuildHasherDefault<crate::host::AddressHash>>(&mut slots.ranges())),
    );
}
