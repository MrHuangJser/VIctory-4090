use super::WriteLog;

#[test]
fn write_log() {
    let mut log = WriteLog::default();
    assert!(!log.touches(0x1000, 16));
    log.note(0x1000, 0x100);
    log.note(0x1000, 0x100);
    log.note(0x1080, 0x100);
    assert_eq!(log.ranges, [(0x1000, 0x1180)]);
    assert!(log.touches(0x1170, 16));
    assert!(log.touches(0xff8, 16));
    assert!(!log.touches(0x1180, 16));
    assert!(!log.touches(0xff0, 16));
    log.note(0x8000, 0);
    assert!(!log.touches(0x8000, 4));
    log.note(0x9000, 0x10);
    log.note(0x1010, 0x10);
    assert_eq!(log.ranges, [(0x1000, 0x1180), (0x9000, 0x9010)]);
}

#[test]
fn write_log_full() {
    let mut log = WriteLog::default();
    for i in 0..WriteLog::MOST as u64 {
        log.note(i * 0x100, 0x10);
    }
    assert!(!log.touches(0x80, 16));
    log.note(u64::MAX - 0x100, 0x10);
    assert!(log.full);
    assert!(log.touches(0x80, 16));
}
