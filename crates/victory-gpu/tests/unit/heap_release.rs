use super::*;

#[test]
fn heap_release_budget_enforces_256mb_cap_and_bypasses_under_pressure() {
    const MIB: u64 = 1 << 20;
    let pending = AtomicU64::new(0);

    // Non-Green VRAM or critical commit must bypass deferral immediately.
    assert!(reserve_release(&pending, 64 * MIB, false, false).is_none());
    assert!(reserve_release(&pending, 64 * MIB, true, true).is_none());
    assert!(reserve_release(&pending, 0, true, false).is_none());
    assert_eq!(pending.load(Ordering::Relaxed), 0);

    // Reserve up to 256 MiB while Green + healthy commit.
    let r1 = reserve_release(&pending, 128 * MIB, true, false).expect("first 128 MiB fits");
    let r2 = reserve_release(&pending, 128 * MIB, true, false).expect("second 128 MiB reaches 256 MiB cap");
    assert_eq!(pending.load(Ordering::Relaxed), 256 * MIB);
    assert!(reserve_release(&pending, 1, true, false).is_none(), "past 256 MiB must bypass");

    drop(r1);
    assert_eq!(pending.load(Ordering::Relaxed), 128 * MIB);
    let r3 = reserve_release(&pending, 64 * MIB, true, false).expect("freed budget allows new deferral");
    assert_eq!(pending.load(Ordering::Relaxed), 192 * MIB);
    drop(r2);
    drop(r3);
    assert_eq!(pending.load(Ordering::Relaxed), 0);
}
