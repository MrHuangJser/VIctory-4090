use super::{PadControl, fallback_key};

#[test]
fn every_control_has_a_key_of_its_own() {
    let mut keys: Vec<u8> = PadControl::ALL.iter().map(|&c| fallback_key(c)).collect();
    keys.sort_unstable();
    keys.dedup();

    assert_eq!(keys.len(), 24);
}
