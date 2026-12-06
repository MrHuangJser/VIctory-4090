use super::*;

#[test]
fn parses() {
    assert_eq!(parse(""), Ok(Mode::Off));
    assert_eq!(parse("off"), Ok(Mode::Off));
    assert_eq!(parse(" AUTO "), Ok(Mode::Auto));
    assert_eq!(parse("140,940"), Ok(Mode::Manual(Edge::Px(140), Edge::Px(940))));
    assert_eq!(parse("12%, 88%"), Ok(Mode::Manual(Edge::Percent(12.0), Edge::Percent(88.0))));
    assert!(parse("12").is_err());
    assert!(parse("a,b").is_err());
    assert!(parse("120%,5").is_err());
}

#[test]
fn manual_bands() {
    let p = |t, b| manual_band(Edge::Percent(t), Edge::Percent(b), 1080);
    assert_eq!(p(12.0, 88.0), Some((130, 950)));
    assert_eq!(p(0.0, 100.0), None);
    assert_eq!(p(60.0, 40.0), None);
    assert_eq!(manual_band(Edge::Px(0), Edge::Px(2000), 1080), None);
    assert_eq!(manual_band(Edge::Px(100), Edge::Px(2000), 1080), Some((100, 1080)));
}

#[test]
fn runs() {
    let rows = |n: u32, h: u32| move |y: u32| y < n || y >= h - n;
    assert_eq!(bar_run(rows(40, 540), 540, false, 162), 40);
    assert_eq!(bar_run(rows(40, 540), 540, true, 162), 40);
    assert_eq!(bar_run(rows(1, 540), 540, false, 162), 0);
    assert_eq!(bar_run(rows(0, 540), 540, false, 162), 0);
    // All flat: not a bar.
    assert_eq!(bar_run(|_| true, 540, false, 162), 0);
}

#[test]
fn detects() {
    // 40 of 540 texture rows each side, on a 1080 display: 80 rows.
    assert_eq!(detected([(40, 540), (40, 540)], [(40, 540), (40, 540)], 1080), Some((80, 1000)));
    // The less sure of depth and motion counts.
    assert_eq!(detected([(40, 540), (20, 540)], [(0, 540), (0, 540)], 1080), Some((40, 1080)));
    assert_eq!(detected([(0, 540), (0, 540)], [(0, 540), (0, 540)], 1080), None);
    // Rounded in.
    assert_eq!(detected([(1, 540), (1, 540)], [(0, 540), (0, 540)], 1000), Some((2, 1000)));
}

#[test]
fn hysteresis_follows_after_eight() {
    let mut h = Hysteresis::default();
    let bars = Some((80, 1000));
    for i in 1..CONSISTENT {
        assert!(!h.feed(bars), "present {i}");
        assert_eq!(h.active(), None);
    }
    assert!(h.feed(bars));
    assert_eq!(h.active(), bars);
    // Jitter of a row or two is the same band.
    assert!(!h.feed(Some((81, 999))));
    // One odd present does not move it, nor does it restart the count of others.
    assert!(!h.feed(None));
    for _ in 0..CONSISTENT - 2 {
        assert!(!h.feed(None));
    }
    assert!(!h.feed(bars));
    assert_eq!(h.active(), bars);
    // Eight in a row of none do.
    let mut changed = false;
    for _ in 0..CONSISTENT {
        changed = h.feed(None);
    }
    assert!(changed);
    assert_eq!(h.active(), None);
}

#[test]
fn hysteresis_inconsistent_never_changes() {
    let mut h = Hysteresis::default();
    for i in 0..100u32 {
        assert!(!h.feed(Some((10 + (i % 2) * 50, 900))));
    }
    assert_eq!(h.active(), None);
}

#[test]
fn hysteresis_reset() {
    let mut h = Hysteresis::default();
    for _ in 0..CONSISTENT {
        h.feed(Some((80, 1000)));
    }
    assert!(h.reset());
    assert_eq!(h.active(), None);
    assert!(!h.reset());
}

#[test]
fn row_tests() {
    let zero = [0u8, 0x80, 0, 0, 0, 0, 0, 0x80]; // two Half2 texels, one -0
    assert!(motion_row_zero(&zero, Texel::Half2, 4));
    assert!(!motion_row_zero(&[0, 0x3c, 0, 0], Texel::Half2, 4));
    assert!(row_uniform(&[1, 2, 3, 4, 1, 2, 3, 4], 4, 4));
    assert!(!row_uniform(&[1, 2, 3, 4, 1, 2, 3, 5], 4, 4));
    // Depth with a stencil plane: 8-byte texels, only the first four are depth.
    assert!(row_uniform(&[1, 2, 3, 4, 9, 9, 9, 9, 1, 2, 3, 4, 7, 7, 7, 7], 8, 4));
    assert!(!row_uniform(&[1, 2, 3, 4, 9, 9, 9, 9, 1, 2, 3, 5, 9, 9, 9, 9], 8, 4));
    // The same plane as 4-byte texels.
    assert!(row_uniform(&[1, 2, 3, 4, 1, 2, 3, 4], 4, Texel::Depth32Stencil.depth_bytes()));
}

#[test]
fn depth_formats() {
    const R32G8X24: i32 = DXGI_FORMAT_R32G8X24_TYPELESS.0;
    for f in [DXGI_FORMAT_R32G8X24_TYPELESS, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS] {
        assert_eq!(depth_texel(f).map(|t| t.0), Some(Texel::Depth32Stencil));
    }
    assert_eq!(R32G8X24, 19);
    assert!(depth_texel(DXGI_FORMAT_D32_FLOAT).is_some());
    assert!(depth_texel(DXGI_FORMAT_R8G8B8A8_UNORM).is_none());
    assert!(motion_texel(DXGI_FORMAT_R16G16_FLOAT).is_some());
}
