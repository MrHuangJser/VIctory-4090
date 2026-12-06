use super::*;

#[test]
fn layouts_match_the_gdk() {
    assert_layout!(GameLicense, 104, {
        sku_store_id: 0, is_active: 18, is_trial_owned_by_this_user: 19, is_disc_license: 20,
        is_trial: 21, trial_seconds_remaining: 24, trial_unique_id: 28, expiration: 96,
    });
}
