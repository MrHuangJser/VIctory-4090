use super::*;
use crate::modules::kernel::{FreeLibrary, GetProcAddress, LoadLibraryExA};

/// Every (provider, interface) pair we answer for that the GDK (2610)
/// title stubs in xgameruntime.lib call, with the last slot they use.
/// A method table shorter than that sends the title through whatever
/// memory follows it.
#[test]
fn method_tables_cover_every_gdk_slot() {
    const GDK_LAST_SLOT: &[(u32, u32, usize)] = &[
        (0x073b_7dcb, 0x073b_7dcb, 0xf0),
        (0x01ac_d177, 0x01ac_d177, 0x120),
        (0x01ac_d177, 0xeb9b_f948, 0x130),
        (0x01ac_d177, 0xcef4_fac0, 0x18),
        (0x7d82_4997, 0x0cc6_a956, 0x50),
        (0xe349_bd1a, 0x1861_cf2e, 0x40),
        (0xb884_675d, 0xb884_675d, 0x18),
        (0x973a_344e, 0x2549_f142, 0x28),
        (0x8836_fe87, 0x8836_fe87, 0x18),
        (0x0651_aae2, 0x0651_aae2, 0x20),
        (0xbbfb_dcc7, 0xbbfb_dcc7, 0x18),
        (0xf4fa_f4d4, 0x41a4_e10c, 0x40),
        (0x37e5_6907, 0xbf23_46b2, 0xa0),
        (0xaf40_6016, 0x0b9d_556e, 0x148),
        (0x03f0_fe74, 0x35f0_7670, 0x20),
        (0x1b33_9674, 0x1b33_9674, 0x28),
        (0xa4f1_aee2, 0x22e6_72d7, 0x88),
        (0x704c_3f58, 0x1bff_f3af, 0x100),
        (0x0dd1_12ac, 0xb09d_803c, 0x298),
        (0x0dd1_12ac, 0x2d42_fea5, 0x240),
        (0xdfcd_4649, 0xeaf6_69df, 0x190),
        (0x3e24_1977, 0xd722_b373, 0xa8),
        (0x0651_aae2, 0x014d_1cc3, 0x38),
        (0x7f0f_e8b8, 0x2e4f_76fe, 0x28),
        (0x95fd_18d2, 0x026b_010c, 0x20),
        (0x8ca4_67f7, 0x8ca4_67f7, 0x28),
    ];
    let interfaces: Vec<_> = AREAS.iter().flat_map(|area| area.iter()).collect();
    for &(provider, iid, last) in GDK_LAST_SLOT {
        let Some((_, _, object)) = interfaces
            .iter()
            .find(|(p, i, _)| (p.data1, i.data1) == (provider, iid))
        else {
            panic!("{provider:08x}/{iid:08x} is no longer served");
        };
        assert!(
            object.slots * 8 > last,
            "{} ({provider:08x}/{iid:08x}): table ends at {:#x}, the GDK calls {last:#x}",
            object.area,
            object.slots * 8 - 8,
        );
    }
}

/// The 2610 stubs' error area: a report reaches the title's callback
/// with its context until the callback is cleared; options are taken.
#[test]
fn reported_errors_reach_the_titles_callback() {
    use std::sync::atomic::{AtomicI32, AtomicUsize};
    static SEEN: AtomicI32 = AtomicI32::new(0);
    static CONTEXT: AtomicUsize = AtomicUsize::new(0);
    extern "system" fn seen(hr: HRESULT, message: *const c_char, context: *mut c_void) -> bool {
        // SAFETY: the report passes a NUL-terminated message.
        assert_eq!(unsafe { CStr::from_ptr(message) }, c"broken");
        SEEN.store(hr, Ordering::SeqCst);
        CONTEXT.store(context as usize, Ordering::SeqCst);
        true
    }
    let mut object = std::ptr::null_mut();
    assert_eq!(QueryApiImpl(&ERROR_AREA, &ERROR_AREA, &mut object), S_OK);
    let errors = &ERROR_OBJECT;
    type Set = extern "system" fn(*const Object, Option<ErrorCallback>, *mut c_void);
    type Report = extern "system" fn(*const Object, HRESULT, *const c_char);
    type Options = extern "system" fn(*const Object, u32, u32);
    method::<Set>(errors, 0x20)(errors, Some(seen), 0x5a as *mut c_void);
    method::<Report>(errors, 0x18)(errors, 0x8000_4005_u32 as i32, c"broken".as_ptr());
    assert_eq!(SEEN.load(Ordering::SeqCst), 0x8000_4005_u32 as i32);
    assert_eq!(CONTEXT.load(Ordering::SeqCst), 0x5a);
    method::<Set>(errors, 0x20)(errors, None, std::ptr::null_mut());
    method::<Report>(errors, 0x18)(errors, 1, c"broken".as_ptr());
    assert_eq!(SEEN.load(Ordering::SeqCst), 0x8000_4005_u32 as i32);
    method::<Options>(errors, 0x28)(errors, 1, 4);
}

/// Activation and protocol activation take registrations that never
/// fire; no pending invite can be accepted offline.
#[test]
fn activation_areas_register_and_refuse_invites() {
    type Register = extern "system" fn(
        *const Object,
        *const c_void,
        *mut c_void,
        *const c_void,
        *mut u64,
    ) -> HRESULT;
    type Unregister = extern "system" fn(*const Object, u64, bool) -> bool;
    type Accept = extern "system" fn(*const Object, *const c_char) -> HRESULT;
    let null = std::ptr::null();
    for (object, accept) in [
        (&xgame::ACTIVATION_OBJECT, Some(0x28)),
        (&xgame::PROTOCOL_OBJECT, None),
        (&xgame::INVITES_OBJECT, Some(0x38)),
    ] {
        let mut token = 0;
        let register = method::<Register>(object, 0x18);
        assert_eq!(
            register(object, null, null.cast_mut(), null, &mut token),
            S_OK
        );
        assert_ne!(token, 0);
        assert!(method::<Unregister>(object, 0x20)(object, token, true));
        if let Some(at) = accept {
            let refused = method::<Accept>(object, at)(object, c"ms-xbl-invite://x".as_ptr());
            assert_eq!(refused, xasync::E_INVALIDARG);
        }
    }
}

/// A null out pointer fails with `E_POINTER`, even for an area we
/// answer; with room for the object the same query hands it out.
#[test]
fn a_query_without_room_for_the_object_fails_with_e_pointer() {
    let (provider, iid) = (&xuser::PROVIDER, &xuser::IID);
    assert_eq!(QueryApiImpl(provider, iid, std::ptr::null_mut()), E_POINTER);
    let unknown = Guid::new(1, 2, 3, [4; 8]);
    assert_eq!(
        QueryApiImpl(&unknown, &unknown, std::ptr::null_mut()),
        E_POINTER
    );
    let mut out = std::ptr::null_mut();
    assert_eq!(QueryApiImpl(provider, iid, &mut out), S_OK);
    assert_eq!(out.cast_const(), (&xuser::OBJECT as *const Object).cast());
}

#[test]
fn title_stub_loads_the_runtime_dynamically() {
    let load = |name: &CStr| LoadLibraryExA(name.as_ptr().cast(), std::ptr::null_mut(), 0x800);
    let runtime = load(c"xgameruntime.dll");
    assert!(!runtime.is_null());
    let proc = |name: &CStr| GetProcAddress(runtime, name.as_ptr().cast());
    for name in [
        c"InitializeApiImpl",
        c"InitializeApiImplEx",
        c"InitializeApiImplEx2",
        c"QueryApiImpl",
        c"UninitializeApiImpl",
        c"XErrorReport",
    ] {
        assert!(!proc(name).is_null(), "{name:?}");
    }
    assert!(proc(c"NotAnExport").is_null());
    let ordinal = std::ptr::without_provenance::<u8>(1);
    assert!(GetProcAddress(runtime, ordinal).is_null());

    type Init = extern "system" fn(u64, u64, u64) -> HRESULT;
    type Query = extern "system" fn(*const Guid, *const Guid, *mut *mut c_void) -> HRESULT;
    // SAFETY: the addresses are our functions with these signatures.
    let (init, query) = unsafe {
        (
            std::mem::transmute::<*mut c_void, Init>(proc(c"InitializeApiImplEx")),
            std::mem::transmute::<*mut c_void, Query>(proc(c"QueryApiImpl")),
        )
    };
    assert_eq!(init(1, 2, 2), S_OK);
    let guid = Guid {
        data1: 1,
        data2: 2,
        data3: 3,
        data4: [4; 8],
    };
    let untouched = 0x1234 as *mut c_void;
    let mut out = untouched;
    assert!(query(&guid, &guid, &mut out) < 0);
    assert_eq!(out, untouched);
    assert_eq!(FreeLibrary(runtime), 1);

    #[cfg(windows)]
    {
        let kernel32 = load(c"kernel32.dll");
        assert!(!kernel32.is_null(), "host DLLs still load from the host");
        assert!(!GetProcAddress(kernel32, c"GetTickCount".as_ptr().cast()).is_null());
    }
}
