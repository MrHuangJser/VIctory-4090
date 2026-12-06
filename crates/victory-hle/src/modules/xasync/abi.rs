use super::*;

#[test]
fn layouts_match_the_gdk() {
    assert_layout!(AsyncBlock, 56, { queue: 0, context: 8, callback: 16, internal: 24 });
    assert_layout!(ProviderData, 32, { block: 0, buffer_size: 8, buffer: 16, context: 24 });
}
