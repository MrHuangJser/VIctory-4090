use super::*;

#[test]
fn a_line_reads_back_as_its_sampler() {
    let w: Words = [0x15, 3, 3, 3, 0, 1, 1, 0, 0, 0x4140_0000];
    assert_eq!(parse(&line(&w)), Some(w));
    assert_eq!(parse("15 3 3"), None);
    assert_eq!(parse("15 3 3 3 0 1 1 0 0 41400000 7"), None);
    assert_eq!(parse(""), None);
}
