use super::*;

#[test]
fn the_switch_is_on_unless_asked_off() {
    assert!(asked_for(None));
    assert!(asked_for(Some("1")));
    assert!(!asked_for(Some("0")));
}

#[cfg(windows)]
#[test]
fn a_request_is_taken_and_let_go() {
    // Some hosts refuse it; the guard is then `None` and the run goes on.
    if let Some(held) = hold() {
        drop(held);
    }
    // A second one after the first was cleared.
    if let Some(held) = hold() {
        drop(held);
    }
}
