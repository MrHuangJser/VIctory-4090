use super::*;

#[test]
fn late_receipts_and_menu_changes_are_isolated_per_child() {
    let base = TrainerSettings::default();
    let a = Link::create(base).unwrap();
    let b = Link::create(base).unwrap();
    let child = Link::open(a.name().into(), false).unwrap();
    assert_ne!(a.name(), b.name());
    child.page().mfg.store(LOADED, Release);
    let changed = TrainerSettings { look: 150, quiet_pad: true, ..base };
    child.page().controls.store(pack(changed), Release);
    child.page().menu.store(STARTED, Release);
    assert_eq!(a.page().snapshot(), [LOADED, 0, 0, 0, pack(changed), STARTED]);
    assert_eq!(b.page().snapshot(), [0, 0, 0, 0, pack(base), 0]);
    let mut got = base;
    unpack(&mut got, a.page().snapshot()[4]);
    assert_eq!(got, changed);
    let name = a.name().to_owned();
    drop(child);
    drop(a);
    assert!(Link::open(name, false).is_err());
}

#[test]
fn malformed_shared_values_cannot_supply_arbitrary_input() {
    let mut t = TrainerSettings::default();
    unpack(&mut t, u32::MAX);
    assert_eq!((t.movement, t.throttle, t.look), (100, 100, 200));
    assert!(!t.enabled);
    assert!(Link::open("other".into(), false).is_err());
}

#[test]
#[ignore = "requires a Windows desktop and a child process; no title, SDK or external module"]
fn desktop_receipt_control_round_trip_in_a_clean_process() {
    use std::time::{Duration, Instant};
    use victory_hle::modules::gameinput::trainer as input;
    let settings = TrainerSettings { enabled: true, ..Default::default() };
    if std::env::var_os("VICTORY_TEST_RECEIPT").is_some() {
        let remote = child().unwrap();
        crate::play::load_mfg_if_requested();
        assert_eq!(remote.snapshot()[0], REJECTED);
        assert!(!victory_hle::streamline::mfg_loaded());
        let guard = crate::launcher::trainer::start(None).unwrap();
        let start = Instant::now();
        while !input::free_look() && start.elapsed() < Duration::from_secs(6) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(input::free_look());
        drop(guard);
        assert!(!input::free_look());
        return;
    }
    let link = Link::create(settings).unwrap();
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("mfg-unlocker").join(crate::play::MFG_DLL);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, "not a real module").unwrap();
    let mut proc = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "session::tests::desktop_receipt_control_round_trip_in_a_clean_process",
            "--ignored",
            "--nocapture",
        ])
        .env(ENV, link.name())
        .env("VICTORY_TEST_RECEIPT", "1")
        .env("VICTORY_HOME", home.path())
        .env("VICTORY_TRAINER", "1")
        .env("VICTORY_FRAMEGEN", "1")
        .env("VICTORY_MFG_UNLOCKER", "1")
        .env_remove("VICTORY_MFG_UNLOCKER_DLL")
        .env_remove("VICTORY_LIVE_CONFIG")
        .spawn()
        .unwrap();
    let start = Instant::now();
    while link.page().snapshot()[3] == 0 && start.elapsed() < Duration::from_secs(4) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let initial = link.page().snapshot();
    link.page().controls.store(pack(TrainerSettings { free_look: true, ..settings }), Release);
    assert!(proc.wait().unwrap().success());
    assert_eq!(initial, [REJECTED, 0, 0, HOST_ONLY, pack(settings), 0]);
}
