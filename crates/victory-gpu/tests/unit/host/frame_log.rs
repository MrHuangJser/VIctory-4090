use super::*;
use std::time::Duration;

#[test]
fn csv_records_intervals_and_draw_deltas_without_replacing_a_capture() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("frames.csv");
    let start = Instant::now();
    let mut log = FrameLog::create(&path, start, 10).unwrap();
    log.present(start + Duration::from_millis(12), 14).unwrap();
    log.present(start + Duration::from_millis(27), 19).unwrap();
    drop(log);
    assert!(FrameLog::create(&path, start, 10).is_err());
    let csv = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        csv,
        "frame,elapsed_ms,frame_ms,draws\n1,12.000,12.000,4\n2,27.000,15.000,5\n"
    );
}
