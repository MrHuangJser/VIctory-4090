use super::*;

#[test]
fn session_changes_never_alter_launch_preferences() {
    let base = TrainerSettings { enabled: true, ..Default::default() };
    let mut cur = base;
    change(&mut cur, base, 0, false);
    change(&mut cur, base, 1, false);
    change(&mut cur, base, 2, true);
    change(&mut cur, base, 3, true);
    change(&mut cur, base, 4, true);
    assert_eq!((cur.movement, cur.throttle, cur.look), (75, 75, 150));
    assert!(cur.quiet_pad && cur.free_look);
    assert_eq!(base.movement, 100);
    change(&mut cur, base, 5, true);
    change(&mut cur, base, 6, true);
    assert_eq!((cur.scene_gamma, cur.blur_percent), (Some(10), Some(25)));
    let mut remote = base;
    session::unpack(&mut remote, session::pack(cur));
    assert_eq!(remote, cur);
    change(&mut cur, base, ROWS - 1, true);
    assert_eq!(cur, base);
}
