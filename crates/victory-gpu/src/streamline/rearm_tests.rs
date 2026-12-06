use super::{REARM_TRIES, Stuck, stuck_step};

const FRESH: Stuck = Stuck { count: 0, tries: 0 };

/// Frame generation asked for 2 that shows one frame a present for `limit` presents in a
/// row is switched off and on again once; a present with 2 shown starts the count again.
#[test]
fn frame_generation_showing_one_frame_too_long_is_switched_again() {
    let mut was = FRESH;
    for _ in 0..89 {
        let (next, rearm) = stuck_step(was, 2, 1, 90);
        assert!(!rearm);
        was = next;
    }
    assert_eq!(stuck_step(was, 2, 1, 90), (Stuck { count: 0, tries: 1 }, true));
    // A present that shows two frames starts the counts again.
    assert_eq!(stuck_step(Stuck { count: 89, tries: 2 }, 2, 2, 90), (FRESH, false));
    assert_eq!(stuck_step(Stuck { count: 89, tries: 0 }, 4, 3, 90), (FRESH, false));
}

/// Off, or the switch off by its setting: never counted.
#[test]
fn frame_generation_off_or_unwatched_is_not_counted() {
    assert_eq!(stuck_step(Stuck { count: 89, tries: 0 }, 0, 1, 90), (FRESH, false));
    assert_eq!(stuck_step(Stuck { count: 89, tries: 0 }, 2, 1, 0), (FRESH, false));
    // The first presents after a switch on show one frame: counted, not switched yet.
    assert_eq!(stuck_step(FRESH, 2, 1, 90), (Stuck { count: 1, tries: 0 }, false));
}

/// Switches that do not bring the generated frames back (the window without focus) stop
/// after REARM_TRIES in a row, until a present shows more than one frame again.
#[test]
fn switching_that_does_not_help_stops_until_frames_come_back() {
    let mut was = FRESH;
    let mut switches = 0;
    for _ in 0..90 * 10 {
        let (next, rearm) = stuck_step(was, 2, 1, 90);
        switches += u32::from(rearm);
        was = next;
    }
    assert_eq!(switches, REARM_TRIES);
    assert_eq!(was.tries, REARM_TRIES);
    // Generated frames again: the watch starts over and may switch again later.
    let (was, _) = stuck_step(was, 2, 2, 90);
    assert_eq!(was, FRESH);
    let switched = (0..90).any(|_| stuck_step(Stuck { count: 89, ..was }, 2, 1, 90).1);
    assert!(switched);
}
