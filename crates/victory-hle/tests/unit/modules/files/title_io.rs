use super::*;

#[test]
fn read_only_opens_lose_no_buffering_and_random_access() {
    const READ: u32 = 0x8000_0000;
    assert_eq!(sent(READ, NO_BUFFERING, true), 0);
    assert_eq!(sent(READ, NO_BUFFERING | RANDOM_ACCESS | 0x80, true), 0x80);
    // An overlapped open keeps its flags (`ReadFileScatter` needs no buffering).
    assert_eq!(
        sent(READ, OVERLAPPED | NO_BUFFERING, true),
        OVERLAPPED | NO_BUFFERING
    );
    assert_eq!(sent(READ, NO_BUFFERING, false), NO_BUFFERING);
    // An open that may write keeps its flags.
    assert_eq!(sent(READ | 0x4000_0000, NO_BUFFERING, true), NO_BUFFERING);
    assert_eq!(sent(0x0000_0002, NO_BUFFERING, true), NO_BUFFERING);
}
