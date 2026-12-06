use super::*;
use crate::object::slot;

#[cfg(windows)]
#[test]
fn signals_set_waiting_events() {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    let mut f = std::ptr::null();
    assert_eq!(create(std::ptr::null(), 1, 0, &FENCE_IIDS[0], &mut f), S_OK);
    assert_eq!(slot::<extern "system" fn(This) -> u64>(f, 0x40)(f), 1);
    // SAFETY: plain auto-reset event.
    let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
    assert!(!event.is_null());
    let wait = slot::<extern "system" fn(This, u64, *mut c_void) -> HRESULT>(f, 0x48);
    let signal = slot::<extern "system" fn(This, u64) -> HRESULT>(f, 0x50);
    assert_eq!(wait(f, 5, event), S_OK);
    // SAFETY: a valid event.
    assert_ne!(unsafe { WaitForSingleObject(event, 0) }, WAIT_OBJECT_0);
    assert_eq!(signal(f, 5), S_OK);
    // SAFETY: as above.
    assert_eq!(unsafe { WaitForSingleObject(event, 0) }, WAIT_OBJECT_0);
    assert_eq!(wait(f, 5, event), S_OK, "already reached");
    // SAFETY: as above.
    assert_eq!(unsafe { WaitForSingleObject(event, 0) }, WAIT_OBJECT_0);
    // The title reads the value at the fence's address.
    let at = slot::<extern "system" fn(This) -> u64>(f, 0x60)(f);
    // SAFETY: the fence's value.
    assert_eq!(unsafe { *(at as *const u64) }, 5);
    // Without an event the wait blocks until another thread's signal.
    assert_eq!(wait(f, 5, std::ptr::null_mut()), S_OK, "already reached");
    let shared = f as usize;
    let signaller = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        signal(shared as This, 9)
    });
    let started = std::time::Instant::now();
    assert_eq!(wait(f, 9, std::ptr::null_mut()), S_OK);
    assert!(started.elapsed() >= std::time::Duration::from_millis(40));
    assert_eq!(signaller.join().unwrap(), S_OK);
    assert_eq!(slot::<extern "system" fn(This) -> u64>(f, 0x40)(f), 9);
    // SAFETY: ours.
    unsafe { CloseHandle(event) };
    assert_eq!(slot::<extern "system" fn(This) -> u32>(f, 0x10)(f), 0);
}

/// A null event blocks until the value is reached, however long that
/// takes, by a signal from another thread or by a write at the fence's
/// address; it neither fails nor gives up.
#[test]
fn a_null_event_blocks_until_the_value_is_reached() {
    type Wait = extern "system" fn(This, u64, *mut c_void) -> HRESULT;
    type Signal = extern "system" fn(This, u64) -> HRESULT;
    let mut f = std::ptr::null();
    assert_eq!(create(std::ptr::null(), 0, 0, &FENCE_IIDS[0], &mut f), S_OK);
    let wait = slot::<Wait>(f, 0x48);
    let address = f as usize;
    let late = std::time::Duration::from_millis(400);

    let signaller = std::thread::spawn(move || {
        std::thread::sleep(late);
        let f = address as This;
        slot::<Signal>(f, 0x50)(f, 3)
    });
    let start = std::time::Instant::now();
    assert_eq!(wait(f, 3, std::ptr::null_mut()), S_OK);
    assert!(start.elapsed() >= late, "returned before the signal");
    assert_eq!(completed(f), 3);
    assert_eq!(signaller.join().unwrap(), S_OK);

    // A list's bottom-of-pipe write at the fence's GPU address.
    let at = slot::<extern "system" fn(This) -> u64>(f, 0x60)(f) as usize;
    let writer = std::thread::spawn(move || {
        std::thread::sleep(late);
        crate::queue::Written::Value(7).write(at as *mut u8, 8);
    });
    let start = std::time::Instant::now();
    assert_eq!(wait(f, 7, std::ptr::null_mut()), S_OK);
    assert!(start.elapsed() >= late, "returned before the write");
    assert_eq!(completed(f), 7);
    writer.join().unwrap();
    assert_eq!(slot::<extern "system" fn(This) -> u32>(f, 0x10)(f), 0);
}

#[test]
fn fence1_interface_is_created_and_queried() {
    const FENCE1_IID: Iid = guid(
        0x433685fe,
        0xe22b,
        0x4ca0,
        [0xa8, 0xdb, 0xb5, 0xb4, 0xf4, 0xdd, 0x0e, 0x4a],
    );
    type Query = extern "system" fn(This, *const Iid, *mut This) -> HRESULT;
    type Flags = extern "system" fn(This) -> u32;
    type Release = extern "system" fn(This) -> u32;

    // Direct creation as ID3D12Fence1, and GetCreationFlags at slot 0x58.
    let mut f1 = std::ptr::null();
    assert_eq!(create(std::ptr::null(), 3, 0x5, &FENCE1_IID, &mut f1), S_OK);
    assert!(!f1.is_null());
    assert_eq!(slot::<Flags>(f1, 0x58)(f1), 0x5);
    assert_eq!(slot::<Release>(f1, 0x10)(f1), 0);

    // QueryInterface from ID3D12Fence to ID3D12Fence1 returns the same object.
    let mut f = std::ptr::null();
    assert_eq!(
        create(std::ptr::null(), 0, 0x2, &FENCE_IIDS[0], &mut f),
        S_OK
    );
    let mut queried = std::ptr::null();
    assert_eq!(slot::<Query>(f, 0x00)(f, &FENCE1_IID, &mut queried), S_OK);
    assert_eq!(queried, f);
    assert_eq!(slot::<Flags>(queried, 0x58)(queried), 0x2);
    assert_eq!(slot::<Release>(queried, 0x10)(queried), 1);
    assert_eq!(slot::<Release>(f, 0x10)(f), 0);
}

/// A list's bottom-of-pipe write at the fence's GPU address sets the
/// events waiting for the value it writes, as a signal does.
#[cfg(windows)]
#[test]
fn a_write_at_the_fence_address_sets_waiting_events() {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    let mut f = std::ptr::null();
    assert_eq!(create(std::ptr::null(), 0, 0, &FENCE_IIDS[0], &mut f), S_OK);
    let wait = slot::<extern "system" fn(This, u64, *mut c_void) -> HRESULT>(f, 0x48);
    let at = slot::<extern "system" fn(This) -> u64>(f, 0x60)(f) as *mut u8;
    // SAFETY: plain auto-reset events.
    let events = [(); 2].map(|()| unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) });
    assert!(events.iter().all(|e| !e.is_null()));
    assert_eq!(wait(f, 5, events[0]), S_OK);
    assert_eq!(wait(f, 9, events[1]), S_OK);
    // SAFETY (below): valid events.
    let set = |e| unsafe { WaitForSingleObject(e, 0) } == WAIT_OBJECT_0;

    crate::queue::Written::Value(5).write(at, 8);
    assert_eq!(completed(f), 5);
    assert!(set(events[0]), "the event for 5 is set");
    assert!(!set(events[1]), "the event for 9 is not");
    // Four bytes, the low half of the value.
    crate::queue::Written::Value(9).write(at, 4);
    assert_eq!(completed(f), 9);
    assert!(set(events[1]), "the event for 9 is set");

    for e in events {
        // SAFETY: ours.
        unsafe { CloseHandle(e) };
    }
    assert_eq!(slot::<extern "system" fn(This) -> u32>(f, 0x10)(f), 0);
}
