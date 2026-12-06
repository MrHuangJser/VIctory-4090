use super::*;

#[test]
fn card_if_ready_stays_inert_without_starting_ahead_thread() {
    if !CARD_WANTED.load(Ordering::Relaxed) {
        assert!(card_if_ready().is_none());
        assert!(!CARD_WANTED.load(Ordering::Relaxed));
    }
}
