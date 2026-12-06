use super::claim_upload;
use std::sync::atomic::{AtomicBool, Ordering::Release};

/// The first upload is claimed, a second list of the submission skips,
/// an unchanged texture skips, a changed one is claimed in the same
/// submission, every time it changes.
#[test]
fn first_upload_clean_skip_and_immediate_same_frame_reupload() {
    let uploaded = AtomicBool::new(false);
    let dirty = AtomicBool::new(true);
    assert_eq!(claim_upload(&uploaded, &dirty), Some(true));
    assert_eq!(claim_upload(&uploaded, &dirty), None);
    assert_eq!(claim_upload(&uploaded, &dirty), None);
    dirty.store(true, Release);
    assert_eq!(claim_upload(&uploaded, &dirty), Some(false));
    dirty.store(true, Release);
    assert_eq!(claim_upload(&uploaded, &dirty), Some(false));
}

/// A ring of three buffers written in turn (a video's) never shows a
/// picture older than the one its buffer holds, a held picture
/// included.
#[test]
fn three_buffer_ring_never_displays_stale_frame() {
    let ring: [(AtomicBool, AtomicBool); 3] = std::array::from_fn(|_| (AtomicBool::new(false), AtomicBool::new(true)));
    let mut shown = [0u32; 3];
    let schedule = [
        (0, 1, true),
        (1, 2, true),
        (2, 3, true),
        (0, 4, true),
        (1, 5, true),
        (1, 5, false),
        (2, 6, true),
        (0, 7, true),
        (1, 8, true),
        (2, 9, true),
        (0, 10, true),
        (1, 11, true),
    ];
    for (slot, picture, changed) in schedule {
        let (uploaded, dirty) = &ring[slot];
        if changed {
            dirty.store(true, Release);
        }
        if claim_upload(uploaded, dirty).is_some() {
            shown[slot] = picture;
        }
        assert_eq!(shown[slot], picture, "slot {slot} shows picture {} instead of {picture}", shown[slot]);
    }
}
