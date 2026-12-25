use super::*;

#[test]
fn pacing_defaults_on_unless_explicitly_disabled() {
    for text in ["on", " ON ", "1", "true", "TrUe", "", "invalid"] {
        assert!(parse(Some(text)), "{text}");
    }
    assert!(parse(None));
    for text in ["off", "Off", "0", "false", "no"] {
        assert!(!parse(Some(text)), "{text}");
    }
}

fn cross_loading_gap(active: bool) {
    let mut pacer = Pacer::default();
    let mut now = Instant::now();
    let us = Duration::from_micros;
    pacer.released(now);
    for _ in 0..GAPS + if active { 6 } else { 0 } {
        now += us(60_000);
        pacer.arrived(now, 16_667);
        pacer.released(now);
    }
    assert_eq!(pacer.gaps.len(), GAPS);
    assert_eq!(pacer.interval_us, if active { MOST_US } else { 0 });
    assert_eq!(pacer.holding(), active);
    now += us(HITCH_US + 1);
    assert_eq!(pacer.arrived(now, 16_667), None);
    assert_eq!((pacer.interval_us, pacer.since_look, pacer.run), (0, 0, 0));
    assert!(!pacer.holding());
    assert!(pacer.natural.is_empty() && pacer.between.is_empty() && pacer.recent.is_empty());
    assert_eq!((pacer.lates, pacer.known_us, pacer.usual_us), (0, 0, 0));
    now += us(500);
    pacer.released(now);
    assert_eq!(pacer.anchor, Some(now));
    assert!(pacer.gaps.is_empty());

    for _ in 0..GAPS {
        now += us(20_000);
        assert_eq!(pacer.arrived(now, 16_667), None);
        assert_eq!(pacer.interval_us, 0);
        pacer.released(now);
    }
    now += us(20_000);
    assert_eq!(pacer.arrived(now, 16_667), None);
    assert_eq!(pacer.interval_us, 20_600);
    pacer.released(now);
    assert_eq!(pacer.arrived(now + us(20_000), 16_667), Some(us(600)));
}

#[test]
fn loading_gap_releases_active_hold_and_relearns() {
    cross_loading_gap(true);
}

#[test]
fn loading_gap_cannot_engage_from_stale_learning_samples() {
    cross_loading_gap(false);
}

#[test]
fn small_overshoots_keep_phase_but_truncation_and_long_delays_reanchor() {
    let start = Instant::now();
    let us = Duration::from_micros;
    for (actual, anchor) in [(17_000, 17_000), (24_100, 24_000), (26_000, 26_000)] {
        let mut pacer = Pacer {
            interval_us: 24_000,
            anchor: Some(start),
            ..Pacer::default()
        };
        let now = start + us(2_000) + Duration::from_nanos(500);
        assert_eq!(
            now + pacer.arrived(now, 16_667).unwrap(),
            start + us(24_000)
        );
        pacer.released(start + us(actual));
        assert_eq!(pacer.anchor, Some(start + us(anchor)));
        assert_eq!(pacer.went, Some(start + us(actual)));
        assert_eq!(
            pacer.arrived(start + us(anchor + 18_000), 16_667),
            Some(us(6_000))
        );
    }
}

#[test]
fn holding_starts_only_where_the_titles_own_wait_does_not_pace() {
    let swing: Vec<u32> = (0..30).map(|i| [45_000, 17_000, 31_000][i % 3]).collect();
    assert_eq!(engage(&swing, 16_667), Some(31_930));
    assert_eq!(engage(&[16_700; 30], 16_667), None);
    assert_eq!(engage(&[33_400; 30], 33_333), None);
    let mut load = vec![16_700; 24];
    load.extend([200_000; 6]);
    assert_eq!(engage(&load, 16_667), None);
    let mut uneven = vec![30_000; 24];
    uneven.extend([200_000; 6]);
    assert_eq!(engage(&uneven, 16_667), Some(37_080));
    assert_eq!(engage(&[90_000; 30], 16_667), Some(50_000));
    assert_eq!(engage(&[], 16_667), None);
}

#[test]
fn the_interval_rises_a_step_or_to_what_the_chain_keeps_and_falls_every_frame() {
    assert_eq!(rise(32_000, None), 32_640);
    assert_eq!(rise(32_000, Some(40_000)), 40_400);
    assert_eq!(rise(32_000, Some(29_000)), 32_640);
    assert_eq!(rise(49_500, Some(60_000)), 50_000);
    assert_eq!(fall(32_000, FAST), 31_680);
    assert_eq!(fall(32_000, NEAR_PARTS), 31_961);
    assert_eq!(fall(32_000, SLOW), 31_984);
    assert_eq!(
        [0, 14, 15, 45].map(|quiet| even_quickened(SLOW, quiet)),
        [500, 500, 1_000, 2_000]
    );
}
