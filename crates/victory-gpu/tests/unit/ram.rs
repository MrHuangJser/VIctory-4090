use super::*;

#[test]
fn ram_pressure_state_machine_orders_driver_trim_before_spares_with_hysteresis() {
    let mut s = RamState::default();
    // Healthy >= 3 GiB -> Normal.
    assert_eq!(s.step(Some(4 * GIB), false), (false, false));
    assert_eq!(s.level, RamPressureLevel::Normal);

    // Drop to 1.5 GiB -> SoftLow: first 2 ticks only request driver cache trim (head start).
    assert_eq!(s.step(Some(3 * GIB / 2), false), (true, false));
    assert_eq!(s.level, RamPressureLevel::SoftLow);
    assert_eq!(s.step(Some(3 * GIB / 2), false), (true, false));
    // 3rd tick past head start -> now also advises spare trimming.
    assert_eq!(s.step(Some(3 * GIB / 2), false), (true, true));

    // Hysteresis: 2.5 GiB stays SoftLow until >= 3 GiB.
    assert_eq!(s.step(Some(5 * GIB / 2), false), (true, true));
    assert_eq!(s.level, RamPressureLevel::SoftLow);
    assert_eq!(s.step(Some(3 * GIB), false), (false, false));
    assert_eq!(s.level, RamPressureLevel::Normal);

    // Hard critical (< 1 GiB or critical_commit) -> immediate spare trim with zero head start.
    assert_eq!(s.step(Some(512 << 20), false), (true, true));
    assert_eq!(s.level, RamPressureLevel::HardCritical);
    assert_eq!(s.step(Some(4 * GIB), true), (true, true));
    assert_eq!(s.level, RamPressureLevel::HardCritical);
}
