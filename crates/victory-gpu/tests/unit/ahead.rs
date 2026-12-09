use super::*;

#[test]
fn ram_pressure_has_hysteresis() {
    assert!(ram_pressure(false, GIB, 4 * GIB));
    assert!(ram_pressure(false, 4 * GIB, GIB - 1));
    assert!(ram_pressure(true, 2 * GIB, 3 * GIB));
    assert!(!ram_pressure(true, 3 * GIB, 2 * GIB));
    assert!(!ram_pressure(false, 2 * GIB, GIB));
}

#[test]
fn card_pressure_has_hysteresis() {
    assert!(card_pressure(false, 1000, 800));
    assert!(card_pressure(true, 1000, 700));
    assert!(!card_pressure(true, 1000, 649));
    assert!(card_pressure(false, 0, 0));
}

#[test]
fn only_idle_pool_is_trimmed() {
    let pool = Mutex::new(vec![1, 2, 3]);
    trim_idle(&pool, 1);
    assert_eq!(*pool.lock().unwrap(), vec![1]);
    trim_idle(&pool, 0);
    assert!(pool.lock().unwrap().is_empty());
}

#[test]
fn steady_state_refill_uses_low_high_hysteresis() {
    // Initial preload fills eagerly all the way to target.
    assert!(refill_needed(false, false, 4095, 4096));
    assert!(!refill_needed(false, false, 4096, 4096));

    // Steady state (target=1024): low=256, high=512.
    assert!(!refill_needed(true, false, 1023, 1024));
    assert!(!refill_needed(true, false, 256, 1024));
    assert!(refill_needed(true, false, 255, 1024));
    // Once refilling starts, continues up to 512 then stops.
    assert!(refill_needed(true, true, 511, 1024));
    assert!(!refill_needed(true, true, 512, 1024));
}

#[test]
fn steady_transition_engages_after_world_load_elapsed_even_when_pool_drained() {
    // Still loading (< 45 s) with drained pools: stay in eager preload so initial
    // 3D world entry gets the full 4,096-buffer warm pool (logo frames must not trip this).
    assert!(!should_enter_steady(false, 94, 94, 4096, true, true, 1));
    assert!(!should_enter_steady(false, 800, 800, 4096, true, true, 30));
    // Reached initial preload target early: transition to steady.
    assert!(should_enter_steady(false, 4096, 4096, 4096, true, true, 5));
    // Past 45 s even with drained pools: force steady so `victory-ahead` does not
    // spam unpaced CreateCommittedResource forever during gameplay.
    assert!(should_enter_steady(false, 400, 400, 4096, true, true, 45));
    // Already steady: never re-triggers.
    assert!(!should_enter_steady(true, 400, 400, 1024, true, true, 120));
}
