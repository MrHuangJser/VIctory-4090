use super::{CLOSE, Plain, repeats};

/// A stream holding one call, and where it begins (behind another word).
fn written(op: u64, args: &[u64]) -> (Vec<u64>, Option<usize>) {
    let mut words = vec![7, op | (args.len() as u64) << 16];
    words.extend_from_slice(args);
    (words, Some(1))
}

fn after(first: (u64, &[u64]), op: u64, args: &[u64]) -> bool {
    let (words, last) = written(first.0, first.1);
    repeats(&words, last, op, args)
}

#[test]
fn a_state_call_written_again_is_a_repeat() {
    let pipeline = Plain::SET_PIPELINE as u64;
    let table = Plain::GRAPHICS_TABLE as u64;
    assert!(after((pipeline, &[0x1000]), pipeline, &[0x1000]));
    assert!(after((table, &[2, 0x5000]), table, &[2, 0x5000]));
}

#[test]
fn another_call_or_other_words_are_not() {
    let table = Plain::GRAPHICS_TABLE as u64;
    assert!(!after((table, &[2, 0x5000]), table, &[2, 0x5008]));
    assert!(!after(
        (table, &[2, 0x5000]),
        Plain::COMPUTE_TABLE as u64,
        &[2, 0x5000]
    ));
    // The words that end a call are not taken for a call: a draw whose
    // base vertex is 4 and first instance 0 (TOPOLOGY's number), then
    // topology 4.
    let draw = Plain::DRAW_INDEXED as u64;
    assert!(!after(
        (draw, &[36, 1, 0, 4, 0]),
        Plain::TOPOLOGY as u64,
        &[4]
    ));
    // A constant at the offset that is CLOSE's number, then the close.
    assert!(!after(
        (Plain::COMPUTE_CONSTANT as u64, &[0, 7, CLOSE]),
        CLOSE,
        &[]
    ));
}

#[test]
fn work_is_done_each_time() {
    for op in [
        Plain::DRAW,
        Plain::DISPATCH,
        Plain::COPY_RESOURCE,
        Plain::WRITE32,
        Plain::SYNC,
    ] {
        let op = op as u64;
        assert!(!after((op, &[1, 1, 1]), op, &[1, 1, 1]));
    }
    assert!(!after((CLOSE, &[]), CLOSE, &[]));
}

#[test]
fn nothing_may_be_written_between() {
    let table = Plain::GRAPHICS_TABLE as u64;
    let (mut words, last) = written(table, &[2, 0x5000]);
    words.push(0);
    assert!(!repeats(&words, last, table, &[2, 0x5000]));
    assert!(!repeats(&words, None, table, &[2, 0x5000]));
}
