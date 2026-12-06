use super::*;

#[test]
fn switches_and_seconds_are_read_and_frames_summed_up() {
    let a = parse("10, VICTORY_A,VICTORY_B").unwrap();
    assert_eq!((a.seconds, a.switches), (10.0, vec!["VICTORY_A".to_string(), "VICTORY_B".to_string()]));
    assert!(parse("10").is_none());
    assert!(parse("x,VICTORY_A").is_none());
    assert!(parse("0,VICTORY_A").is_none());
    assert_eq!(summary(&mut [30.0, 10.0, 20.0]), (20.0, 20.0, 30.0));
    assert_eq!(summary(&mut []), (0.0, 0.0, 0.0));
    assert_eq!(pick("VICTORY_NONE_SUCH"), None);
}
