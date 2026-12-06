use super::*;

#[test]
fn layouts_match_the_gdk() {
    assert_layout!(Progress, 32, {
        total_bytes: 0, installed_bytes: 8, launch_bytes: 16, launchable: 24, completed: 25,
    });
    // XPackage.h: four uint64_t.
    assert_layout!(WriteStats, 32, { interval: 0, budget: 8, elapsed: 16, bytes_written: 24 });
    // XPackage.h's XPackageDetails, by its fields' sizes and alignment.
    assert_layout!(Details, 80, {
        identifier: 0, version: 8, kind: 16, display_name: 24, description: 32, publisher: 40,
        store_id: 48, installing: 56, index: 60, count: 64, age_restricted: 68, title_id: 72,
    });
}
