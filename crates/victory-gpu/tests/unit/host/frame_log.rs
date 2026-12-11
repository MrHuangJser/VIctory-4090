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

#[test]
fn frameview_csv_formats_headers_and_cached_telemetry_rows() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(FrameViewCsv::resolve_path("0", Some(dir.path()), 42), None);
    assert_eq!(FrameViewCsv::resolve_path("", Some(dir.path()), 42), None);
    assert_eq!(
        FrameViewCsv::resolve_path("1", Some(dir.path()), 42),
        Some(dir.path().join("logs").join("frametimes-42.csv"))
    );

    let path = dir.path().join("frameview.csv");
    let start = Instant::now();
    let mut csv = FrameViewCsv::create(&path, start).unwrap();
    csv.update_telemetry(18.5, 11.2, 16_400, 29_800);
    csv.present(start + Duration::from_millis(20)).unwrap();
    csv.present(start + Duration::from_millis(45)).unwrap();
    drop(csv);

    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[0],
        "TimeInSeconds,MsBetweenPresents,GPUActiveMs,CPUSubmitMs,VRAMUsedMB,RAMCommitMB,FPS"
    );
    assert_eq!(lines[1], "0.0200,20.000,18.500,11.200,16400,29800,50.0");
    assert_eq!(lines[2], "0.0450,25.000,18.500,11.200,16400,29800,40.0");
}
