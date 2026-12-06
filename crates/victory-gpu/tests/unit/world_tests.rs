#[test]
fn a_frame_of_500_draws_is_the_world() {
    assert!(!super::world_reached(0, 499));
    assert!(super::world_reached(0, 500));
    assert!(super::world_reached(10_000, 10_600));
    // A counter that went back (never expected) is not a world frame.
    assert!(!super::world_reached(10_000, 20));
}
