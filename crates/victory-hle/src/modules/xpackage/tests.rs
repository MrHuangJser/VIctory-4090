use super::*;
use crate::modules::xgameruntime::method;

#[test]
fn the_package_table_has_room_after_its_last_method() {
    crate::modules::xgameruntime::assert_room(&super::VTABLE, 42);
}

#[test]
fn the_game_kind_lists_this_installation_once() {
    use std::sync::atomic::{AtomicU32, Ordering};
    static CALLS: AtomicU32 = AtomicU32::new(0);
    static KIND: AtomicU32 = AtomicU32::new(9);
    extern "system" fn seen(context: *mut c_void, details: *const Details) -> bool {
        assert_eq!(context as usize, 0x77);
        // SAFETY: what the enumeration passes.
        let d = unsafe { &*details };
        let id = unsafe { std::ffi::CStr::from_ptr(d.identifier) }.to_str().unwrap().to_owned();
        assert_eq!(id, identifier());
        KIND.store(d.kind, Ordering::Relaxed);
        CALLS.fetch_add(1, Ordering::Relaxed);
        true
    }
    type Enumerate = extern "system" fn(This, u32, u32, *mut c_void, *const c_void) -> HRESULT;
    let enumerate = method::<Enumerate>(&OBJECT, 0x138);
    let this: This = &OBJECT;
    assert_eq!(enumerate(this, 0, 0, 0x77 as *mut c_void, seen as *const c_void), S_OK);
    assert_eq!((CALLS.load(Ordering::Relaxed), KIND.load(Ordering::Relaxed)), (1, 0));
    assert_eq!(enumerate(this, 1, 1, 0x77 as *mut c_void, seen as *const c_void), S_OK);
    assert_eq!(CALLS.load(Ordering::Relaxed), 1, "no content is installed");
}

#[test]
fn locale_kind_chunks_and_write_stats_are_answered() {
    let this: This = &OBJECT;
    type Locale = extern "system" fn(This, usize, *mut u8) -> HRESULT;
    let locale = method::<Locale>(&OBJECT, 0x58);
    let mut name = [0u8; 85];
    assert_eq!(locale(this, name.len(), name.as_mut_ptr()), S_OK);
    let len = name.iter().position(|&b| b == 0).unwrap();
    let name = std::str::from_utf8(&name[..len]).unwrap();
    assert!(!name.is_empty() && name.is_ascii(), "{name:?}");
    assert_eq!(name, user_locale());
    let mut small = [0u8; 1];
    assert_eq!(locale(this, 1, small.as_mut_ptr()), xasync::E_NOT_SUFFICIENT_BUFFER);

    let ours = format!("{}\0", identifier());
    type Kind = extern "system" fn(This, *const c_char, *mut u32) -> HRESULT;
    let mut kind = 7;
    assert_eq!(method::<Kind>(&OBJECT, 0x148)(this, ours.as_ptr().cast(), &mut kind), S_OK);
    assert_eq!(kind, 0, "Game");
    assert_eq!(method::<Kind>(&OBJECT, 0x148)(this, c"dlc".as_ptr(), &mut kind), NO_PACKAGE);

    type Install = extern "system" fn(
        This,
        *const c_char,
        u32,
        *const c_void,
        u32,
        bool,
        *const c_void,
        *mut *const c_void,
    ) -> HRESULT;
    let mut handle = std::ptr::null();
    let none = std::ptr::null();
    let install = method::<Install>(&OBJECT, 0x78);
    assert_eq!(install(this, ours.as_ptr().cast(), 0, none, 0, false, none, &mut handle), S_OK);
    assert_eq!(handle, monitor());
    assert_eq!(install(this, c"dlc".as_ptr(), 0, none, 0, false, none, &mut handle), NO_PACKAGE);

    type Enumerate = extern "system" fn(This, *const c_char, u32, *mut c_void, *const c_void) -> HRESULT;
    let enumerate = method::<Enumerate>(&OBJECT, 0x68);
    assert_eq!(enumerate(this, ours.as_ptr().cast(), 0, std::ptr::null_mut(), none), S_OK);
    assert_eq!(enumerate(this, c"dlc".as_ptr(), 0, std::ptr::null_mut(), none), NO_PACKAGE);

    let mut stats = WriteStats { interval: 0, budget: 0, elapsed: 9, bytes_written: 9 };
    assert_eq!(method::<extern "system" fn(This, *mut WriteStats) -> HRESULT>(&OBJECT, 0xf0)(this, &mut stats), S_OK);
    assert!(stats.interval > 0 && stats.budget > 0 && stats.bytes_written == 0);
}

#[test]
fn completed_installation_unregisters_progress_immediately() {
    type Register =
        extern "system" fn(This, *const c_void, *mut c_void, *const c_void, *mut u64) -> HRESULT;
    type Unregister = extern "system" fn(This, *const c_void, u64, bool) -> bool;
    extern "system" fn callback(_: *mut c_void, _: *const c_void) {}

    let this: This = &OBJECT;
    let register = method::<Register>(&OBJECT, 0x48);
    assert_eq!(VTABLE.0[0x50 / 8], unregister_progress as *const ());
    let unregister = method::<Unregister>(&OBJECT, 0x50);
    for wait in [false, true] {
        let mut token = 0;
        assert_eq!(
            register(
                this,
                monitor(),
                std::ptr::null_mut(),
                callback as *const c_void,
                &mut token
            ),
            S_OK
        );
        assert_ne!(token, 0);
        assert!(unregister(this, monitor(), token, wait));
    }
}

#[test]
fn the_installation_is_complete_and_alone() {
    let this: This = &OBJECT;
    type Id = extern "system" fn(This, usize, *mut u8) -> HRESULT;
    let mut id = [0u8; 33];
    assert_eq!(method::<Id>(&OBJECT, 0x18)(this, 33, id.as_mut_ptr()), S_OK);
    let len = id.iter().position(|&b| b == 0).unwrap();
    assert_eq!(std::str::from_utf8(&id[..len]).unwrap(), identifier());
    assert!(method::<extern "system" fn(This) -> bool>(&OBJECT, 0x20)(
        this
    ));

    type Find =
        extern "system" fn(This, *const c_char, u32, *const c_void, *mut u32) -> HRESULT;
    let mut availability = 9;
    let ours = format!("{}\0", identifier());
    let find = method::<Find>(&OBJECT, 0x60);
    let none = std::ptr::null();
    assert_eq!(
        find(this, ours.as_ptr().cast(), 0, none, &mut availability),
        S_OK
    );
    assert_eq!(availability, 0, "ready");
    assert_eq!(
        find(this, c"dlc".as_ptr(), 0, none, &mut availability),
        NO_PACKAGE
    );

    type Progress_ = extern "system" fn(This, *const c_void, *mut Progress);
    let mut p = Progress {
        total_bytes: 1,
        installed_bytes: 0,
        launch_bytes: 0,
        launchable: false,
        completed: false,
    };
    method::<Progress_>(&OBJECT, 0x38)(this, monitor(), &mut p);
    assert!(p.completed && p.launchable && p.installed_bytes == p.total_bytes);

    type Mount = extern "system" fn(This, *const c_char, *mut AsyncBlock) -> HRESULT;
    let mut block = AsyncBlock {
        queue: std::ptr::null(),
        context: std::ptr::null_mut(),
        callback: None,
        internal: [0; 4],
    };
    assert_eq!(
        method::<Mount>(&OBJECT, 0x128)(this, c"dlc".as_ptr(), &mut block),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut block, true), NO_PACKAGE);
}
