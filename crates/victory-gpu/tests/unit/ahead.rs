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
