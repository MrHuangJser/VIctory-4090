use super::*;

/// A round asked for and not begun is one that begins after now; one
/// that may be running is not.
#[test]
fn a_round_is_one_that_begins_after_now() {
    // Nothing asked: ask for round 1.
    assert_eq!(round_after(0, 0), (1, true));
    // Round 3 asked for, 2 done: 3 may be running, ask for 4.
    assert_eq!(round_after(3, 2), (4, true));
    // Rounds up to 5 asked for, 2 done: 3 runs or waits, 5 cannot have
    // begun.
    assert_eq!(round_after(5, 2), (5, false));
    assert_eq!(round_after(4, 2), (4, false));
    // Everything done: ask anew.
    assert_eq!(round_after(7, 7), (8, true));
}

/// A simulation of the rounds' thread: whatever the times of asking,
/// the round a caller is given begins after its call.
#[test]
fn the_round_given_begins_after_the_call() {
    let (mut asked, mut done) = (0u64, 0u64);
    // When each round began (in calls), and each caller's (call, round).
    let mut began: std::collections::HashMap<u64, u64> = Default::default();
    let mut given: Vec<(u64, u64)> = Vec::new();
    let mut running: Option<u64> = None;
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    for call in 1..5000u64 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        match seed % 3 {
            0 => {
                let (round, ask) = round_after(asked, done);
                if ask {
                    asked += 1;
                }
                given.push((call, round));
            }
            1 => {
                if let Some(r) = running.take() {
                    done = r;
                }
            }
            _ => {
                if running.is_none() && asked > done {
                    running = Some(done + 1);
                    began.insert(done + 1, call);
                }
            }
        }
    }
    for (call, round) in given {
        if let Some(&at) = began.get(&round) {
            assert!(at > call, "round {round} began at {at}, before the call at {call}");
        }
    }
}
