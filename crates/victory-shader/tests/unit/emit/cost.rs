use super::*;

/// Each switch is among the `VICTORY_*` names `build.rs` finds, so its
/// value joins the translation fingerprint and the shader cache's key.
#[test]
fn every_rewrite_has_a_switch_in_the_fingerprint() {
    for (r, name) in SWITCHES {
        assert!(
            env!("VICTORY_SHADER_SWITCHES").split(',').any(|n| n == name),
            "{r:?}: {name}"
        );
    }
    let all = SWITCHES.iter().fold(0, |s, (r, _)| s | *r as u32);
    assert_eq!(all, ALL);
}

#[test]
fn the_rewrites_are_on_unless_a_switch_says_0() {
    // (the tests run without the switches set)
    assert_eq!(from_environment(), ALL);
    with(Rewrite::Med3Clamp as u32, || {
        assert!(on(Rewrite::Med3Clamp));
        assert!(!on(Rewrite::MinMaxNonzero));
    });
    with(0, || assert!(!on(Rewrite::Med3Clamp)));
    with(ALL, || assert!(on(Rewrite::MinMaxNonzero)));
}
