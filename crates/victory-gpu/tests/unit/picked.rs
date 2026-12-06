use super::*;

fn state(sizes: &[u64]) -> State {
    let mut state = State::default();
    for (i, &n) in sizes.iter().enumerate() {
        let from = (i as u64 + 1) << 32;
        state.shown.insert(i as u64 * 3 + 2, Shown { copy: Weak::new(), from, to: from + n });
    }
    state
}

/// Every byte in turn, none left out, whatever the slice.
#[test]
fn all_buffers_are_looked_at_in_turn() {
    let sizes = [100u64, 7, 1000, 1, 350];
    let total: u64 = sizes.iter().sum();
    for most in [1u64, 10, 99, 350, 1000, 5000] {
        let mut s = state(&sizes);
        let mut seen = std::collections::BTreeMap::<u64, u64>::new();
        // (A turn ends with the list: it may take one more.)
        let turns = total.div_ceil(most) + sizes.len() as u64 + 1;
        for _ in 0..turns {
            let turn = s.turn(most);
            assert!(turn.iter().map(|r| r.2).sum::<u64>() <= most);
            for (id, at, n) in turn {
                let from = s.shown[&id].from;
                for b in at - from..at - from + n.min(2000) {
                    *seen.entry(id << 32 | b).or_default() += 1;
                }
            }
        }
        assert_eq!(seen.len() as u64, total, "slices of {most}");
    }
}

#[test]
fn what_was_found_has_no_turn() {
    let mut s = state(&[64, 64, 64]);
    s.found.insert(5);
    let turn = s.turn(1000);
    assert_eq!(turn.iter().map(|r| r.0).collect::<Vec<_>>(), [2, 8]);
    assert!(state(&[]).turn(10).is_empty());
    let mut all = state(&[64]);
    all.found.insert(2);
    assert!(all.turn(10).is_empty());
}
