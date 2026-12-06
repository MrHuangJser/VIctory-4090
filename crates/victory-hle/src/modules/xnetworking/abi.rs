use super::*;

#[test]
fn layouts_match_the_gdk() {
    assert_layout!(ConnectivityHint, 16, {
        level: 0, cost: 4, interface_type: 8, initialized: 12,
        approaching_data_limit: 13, over_data_limit: 14, roaming: 15,
    });
}
