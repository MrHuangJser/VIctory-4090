use super::*;
use std::sync::{Arc, Mutex, RwLock};

#[test]
fn lock_recover_returns_inner_after_poison() {
    let m = Arc::new(Mutex::new(41u32));
    let m2 = m.clone();
    let _ = std::thread::spawn(move || {
        let mut g = m2.lock().unwrap();
        *g = 42;
        panic!("intentional poison");
    })
    .join();
    assert!(m.is_poisoned());
    assert_eq!(*lock_recover(&m), 42);
}

#[test]
fn rwlock_recover_returns_inner_after_poison() {
    let rw = Arc::new(RwLock::new(7u32));
    let rw2 = rw.clone();
    let _ = std::thread::spawn(move || {
        let mut g = rw2.write().unwrap();
        *g = 99;
        panic!("intentional poison");
    })
    .join();
    assert!(rw.is_poisoned());
    assert_eq!(*read_recover(&rw), 99);
    *write_recover(&rw) = 100;
    assert_eq!(*read_recover(&rw), 100);
}
