use super::*;

#[test]
fn layouts_match_the_gdk() {
    assert_layout!(Version, 8, { major: 0, minor: 2, build: 4, revision: 6 });
    assert_layout!(AnalyticsInfo, 144, { os: 0, hosting_os: 8, family: 16, form: 80 });
}
