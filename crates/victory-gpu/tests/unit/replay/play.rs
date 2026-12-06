use super::*;

#[test]
fn captures_are_found() {
    let dir = tempfile::tempdir().unwrap();
    assert!(find(dir.path()).is_err());
    for n in [1, 2, 10, 11] {
        std::fs::create_dir(dir.path().join(format!("capture-{n}"))).unwrap();
    }
    for n in [1, 2, 10] {
        std::fs::write(dir.path().join(format!("capture-{n}/frame.bin")), "").unwrap();
    }
    // The last complete one; itself when named.
    assert_eq!(find(dir.path()).unwrap(), dir.path().join("capture-10"));
    assert_eq!(
        find(&dir.path().join("capture-2")).unwrap(),
        dir.path().join("capture-2")
    );
}

#[test]
fn reports() {
    assert_eq!(median(&[]), 0.0);
    assert_eq!(median(&[3.0, 1.0, 2.0]), 2.0);
    let r = Report {
        frame_ms: vec![10.0, 12.0, 11.0],
        busy_ms: vec![9.0; 3],
        delta_ms: vec![0.5; 3],
        submits: vec![(2, 9.0)],
        picture: Some((40.0, false)),
        ..Default::default()
    };
    let t = r.text("a frame");
    assert!(t.contains("a frame: 11.00 ms"), "{t}");
    assert!(t.contains("between submissions 1.50 ms"), "{t}");
    assert!(t.contains("PSNR 40.0 dB"), "{t}");
    let o = Options {
        skip_clamps: true,
        buffers: Buffers::Card,
        ..Default::default()
    };
    assert!(o.edited() && !o.plain().edited() && o.plain().buffers == Buffers::Card);
}
