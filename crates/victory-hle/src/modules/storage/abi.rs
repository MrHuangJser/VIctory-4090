use super::*;

#[test]
fn layouts_match_the_gdk() {
    assert_layout!(SpaceInfo, 32, { available_free: 0, total_free: 8, used: 16, total: 24 });
}
