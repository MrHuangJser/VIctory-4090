use super::*;

#[test]
fn layouts_match_the_console() {
    assert_layout!(QueueDesc, 32, {
        source_type: 0, capacity: 8, priority: 10, name: 16, options: 24,
    });
    assert_layout!(Request, 72, {
        options: 0, destination: 8, page_offset: 16, destination_size: 24, source: 32,
        offset: 40, source_size: 48, intermediate_size: 52, tag: 56, name: 64,
    });
    // DSTORAGE_ERROR_RECORD: FirstFailure at 8, its request arm at 16.
    assert_layout!(ErrorRecord, 656, {
        failure_count: 0, hresult: 8, command_type: 12, options: 16, destination: 24,
        destination_size: 32, filename: 36, file_offset: 560, source: 568,
        source_size: 576, tag: 584, name: 592,
    });
}
