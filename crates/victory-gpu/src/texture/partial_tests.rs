use super::partial_due;

/// A partly mapped texture read with the bytes its pages held before
/// its texels landed is read again the frame after the guards see the
/// write, not 30 frames later; with no write, every 30th frame.
#[test]
fn a_partly_mapped_texture_is_read_again_after_a_write() {
    assert!(partial_due(None, 100, false));
    assert!(partial_due(None, 100, true));
    assert!(!partial_due(Some(100), 100, true));
    assert!(partial_due(Some(100), 101, true));
    assert!(!partial_due(Some(100), 101, false));
    assert!(!partial_due(Some(100), 129, false));
    assert!(partial_due(Some(100), 130, false));
}
