use super::*;

#[test]
fn notice_fits_the_picture() {
    for line in NO_OUTPUT_NOTICE {
        assert!(line.len() <= 52, "{line}");
        assert!(
            line.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || " .,:()/-+".contains(c)),
            "{line}"
        );
    }
}

#[test]
fn asking_does_not_fail() {
    // Whatever this machine has, the question gets an answer or none, without a panic.
    let _ = has_playback_device();
}
