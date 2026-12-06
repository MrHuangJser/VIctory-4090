use super::*;

#[test]
fn the_store_is_the_titles_own() {
    assert_eq!(set_flag_code(), [0xc6, 0x05, 0xd5, 0x5f, 0x2e, 0x05, 0x01, 0xeb, 0x1e]);
    assert_eq!(set_flag_code().len(), ARGV_TEST_BYTES.len());
    // The jl in the bytes replaced goes to the same epilogue.
    assert_eq!(ARGV_TEST + 5 + ARGV_TEST_BYTES[4] as u32, EPILOGUE);
}

#[test]
fn settings() {
    assert!(patches("").is_empty());
    assert!(patches("0").is_empty());
    assert_eq!(patches("1").len(), 1);
    let all = patches("all");
    assert_eq!(all.len(), 3);
    assert_eq!(all[1].2, [0xf6, 0x46, 0x7c, 0x01, 0x90, 0x90]);
}
