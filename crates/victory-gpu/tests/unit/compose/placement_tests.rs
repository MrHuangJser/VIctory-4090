use super::Placement;

#[test]
fn placements_are_texture_coordinates_and_screen_fractions() {
    assert!(Placement::WHOLE.is_whole(1920, 1080));
    // A source rectangle that is the whole texture is whole too.
    let all = Placement { source: Some([0, 0, 1920, 1080]), dest: Some([0.0, 0.0, 1.0, 1.0]) };
    assert!(all.is_whole(1920, 1080));
    // A dynamic resolution's 1280x720 of a 1920x1080 texture.
    let part = Placement { source: Some([0, 0, 1280, 720]), dest: None };
    assert!(!part.is_whole(1920, 1080));
    let uv = part.uv(1920, 1080);
    assert!((uv[2] - 2.0 / 3.0).abs() < 1e-6 && (uv[3] - 2.0 / 3.0).abs() < 1e-6, "{uv:?}");
    assert_eq!(&uv[4..], &[0.0, 0.0, 1.0, 1.0]);
    let placed = Placement { source: None, dest: Some([0.25, 0.0, 0.75, 1.0]) };
    assert_eq!(placed.uv(8, 8), [0.0, 0.0, 1.0, 1.0, 0.25, 0.0, 0.75, 1.0]);
}
