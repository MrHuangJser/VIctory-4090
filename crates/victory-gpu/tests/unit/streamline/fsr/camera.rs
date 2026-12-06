use super::*;

fn words() -> [f32; 52] {
    let mut words = [0.0; 52];
    words[..16].copy_from_slice(&[
        0.0, -1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]);
    words[16] = 1.2;
    words[21] = 2.0;
    words[24] = -0.5 / 1920.0;
    words[25] = 0.75 / 1080.0;
    words[27] = -1.0;
    words[32..48].copy_from_slice(&[
        0.0, 1.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]);
    words[48..].copy_from_slice(&[20.0, 40.0, -10.0, 1.0]);
    words
}

#[test]
fn decodes_world_axes_and_rejects_non_inverse_matrices() {
    let mut words = words();
    let sample = Sample::decode(&words, [1920.0, 1080.0]).unwrap();
    assert_eq!(sample.pose.position, [20.0, 40.0, -10.0]);
    assert_eq!(sample.pose.right, [0.0, 1.0, 0.0]);
    assert_eq!(sample.pose.up, [-1.0, 0.0, 0.0]);
    assert_eq!(sample.pose.forward, [0.0, 0.0, -1.0]);
    words[4] = -1.0;
    assert!(Sample::decode(&words, [1920.0, 1080.0]).is_none());
}

#[test]
fn partners_a_pose_only_with_a_matching_unambiguous_upscale() {
    let size = [1920, 1080];
    let jitter = [0.25, -0.375];
    let sample = Sample::decode(&words(), [1920.0, 1080.0]).unwrap();
    assert_eq!(unique_match(&[sample], size, jitter), Some(sample.pose));
    assert_eq!(unique_match(&[sample], [2560, 1440], jitter), None);
    assert_eq!(unique_match(&[sample], size, [0.0; 2]), None);
    let mut other = sample;
    other.pose.position[0] += 5.0;
    assert_eq!(unique_match(&[sample, other], size, jitter), None);
}

#[test]
fn a_camera_after_the_last_upscale_belongs_to_the_next_list() {
    clear();
    let dimensions = [1920, 1080];
    let jitter = [0.25, -0.375];
    let sample = Sample::decode(&words(), [1920.0, 1080.0]).unwrap();
    let mut first = Recording::default();
    first.mark_upscale();
    add_sample(&mut first.after, sample);
    assert_eq!(first.submitted(Some((dimensions, jitter))), None);
    let mut second = Recording::default();
    second.mark_upscale();
    assert_eq!(second.submitted(Some((dimensions, jitter))), Some(sample.pose));
    let mut third = Recording::default();
    third.mark_upscale();
    assert_eq!(third.submitted(Some((dimensions, jitter))), None);
}

#[test]
fn warns_once_only_after_a_sustained_stretch_without_a_camera() {
    let mut warning = MissingCameraWarning::default();
    for _ in 1..WARNING_AFTER_UPSCALES {
        assert!(!warning.observe(false));
    }
    assert!(!warning.observe(true));
    for _ in 1..WARNING_AFTER_UPSCALES {
        assert!(!warning.observe(false));
    }
    assert!(warning.observe(false));
    assert!(!warning.observe(true));
    for _ in 0..WARNING_AFTER_UPSCALES {
        assert!(!warning.observe(false));
    }
}
