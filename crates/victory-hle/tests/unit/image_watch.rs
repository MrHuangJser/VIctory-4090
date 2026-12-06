use super::*;

#[test]
fn words_are_read_where_they_are_named() {
    let all = words("used=98d26d8:8, failed = 0x10:1,odd=3:3,none");
    assert_eq!(all.len(), 2);
    assert_eq!((all[0].name.as_str(), all[0].offset, all[0].bytes), ("used", 0x98d_26d8, 8));
    assert_eq!((all[1].name.as_str(), all[1].offset, all[1].bytes), ("failed", 0x10, 1));
    let memory = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
    let word = |offset, bytes| Word { name: String::new(), offset, bytes };
    let base = memory.as_ptr() as usize;
    assert_eq!(read(base, &word(0, 4)), Some(0x4433_2211));
    assert_eq!(read(base, &word(2, 1)), Some(0x33));
    assert_eq!(read(8, &word(0, 8)), None);
}

#[test]
fn held_words_are_written() {
    let all = held("hour=10:4=12, minute = 14:1=0x2a,bad=1:4,odd=3:3=1");
    assert_eq!(all.len(), 2);
    assert_eq!((all[0].0.name.as_str(), all[0].0.offset, all[0].0.bytes, all[0].1), ("hour", 0x10, 4, 12));
    assert_eq!((all[1].0.name.as_str(), all[1].0.offset, all[1].0.bytes, all[1].1), ("minute", 0x14, 1, 42));
    let mut memory = [0u8; 8];
    let base = memory.as_mut_ptr() as usize;
    assert!(write(base, &Word { name: String::new(), offset: 2, bytes: 2 }, 0xbeef));
    assert_eq!(memory, [0, 0, 0xef, 0xbe, 0, 0, 0, 0]);
}
