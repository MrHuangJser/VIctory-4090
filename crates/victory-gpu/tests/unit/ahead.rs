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
