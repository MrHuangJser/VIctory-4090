use super::*;

#[test]
fn component_checks_use_fetcher_pins_and_reject_partial_installations() {
    let home = tempfile::tempdir().unwrap();
    let module = home.path().join("mfg-unlocker").join(play::MFG_DLL);
    assert!(!module.exists());
    assert!(play::checked_mfg(&module).is_err());
    std::fs::create_dir_all(module.parent().unwrap()).unwrap();
    std::fs::write(&module, b"not an add-on").unwrap();
    assert!(play::checked_mfg(&module).unwrap_err().to_string().contains("SHA-256"));
    assert_eq!(mfg_version(), "1.7.2");
    assert_eq!(play::pin(play::FETCH_MFG, "$module").unwrap().len(), 64);
    assert_eq!(play::pin(play::FETCH_DLSS, "$StreamlineTag"), Some("v2.14.16"));
    for name in NVIDIA {
        assert!(play::FETCH_DLSS.contains(name));
    }
    let cfg = LauncherConfig { home_dir: home.path().to_string_lossy().into_owned(), ..Default::default() };
    let inv = Inventory::scan(&cfg, home.path()).unwrap();
    assert!(inv.mfg == Health::Bad);
    assert!(!inv.ready(Component::Mfg));
}

#[test]
fn cancel_waiting_child_is_scoped_to_the_component_job() {
    // No downloader, game or network. This secondary test process just
    // blocks on the private pipe until the parent closes its job.
    if std::env::var_os("VICTORY_TEST_BLOCKED_CHILD").is_some() {
        let mut marker = [0];
        let _ = std::io::stdin().read_exact(&mut marker);
        return;
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "launcher::jobs::tests::cancel_waiting_child_is_scoped_to_the_component_job",
            "--nocapture",
        ])
        .env("VICTORY_TEST_BLOCKED_CHILD", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000)
        .spawn()
        .unwrap();
    let group = ProcessGroup::attach(&child).unwrap();
    group.cancel();
    let code = child.wait().unwrap();
    assert!(!code.success());
}
