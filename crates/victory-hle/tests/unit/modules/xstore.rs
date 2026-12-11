use super::*;
use crate::modules::xgameruntime::method;

#[test]
fn the_store_table_has_room_after_its_last_method() {
    crate::modules::xgameruntime::assert_room(&super::VTABLE, 84);
}

fn block() -> AsyncBlock {
    AsyncBlock {
        queue: std::ptr::null(),
        context: std::ptr::null_mut(),
        callback: None,
        internal: [0; 4],
    }
}

/// The product queries, licence checks and update downloads that need
/// the service fail with the store's network error through the block;
/// add-on licences are an empty list.
#[test]
fn product_licence_and_download_calls_answer_through_the_block() {
    let this: This = &OBJECT;
    let context = handle(&CONTEXT);
    let mut blocks: Vec<AsyncBlock> = (0..6).map(|_| block()).collect();
    type Products = extern "system" fn(
        This, Handle, u32, *const *const c_char, usize, *const *const c_char, usize, *mut AsyncBlock,
    ) -> HRESULT;
    type ForGame = extern "system" fn(This, Handle, *mut AsyncBlock) -> HRESULT;
    type ForPackage = extern "system" fn(This, Handle, u32, *const c_char, *mut AsyncBlock) -> HRESULT;
    type ById = extern "system" fn(This, Handle, *const c_char, *mut AsyncBlock) -> HRESULT;
    type Download = extern "system" fn(This, Handle, *const *const c_char, usize, *mut AsyncBlock) -> HRESULT;
    let ids = [c"9DUMMY".as_ptr()];
    let [a, b, c, d, e, f] = &mut blocks[..] else { unreachable!() };
    let none = std::ptr::null();
    assert_eq!(method::<Products>(&OBJECT, 0x38)(this, context, 0x10, ids.as_ptr(), 1, none, 0, a), S_OK);
    assert_eq!(method::<ForGame>(&OBJECT, 0x58)(this, context, b), S_OK);
    assert_eq!(method::<ForPackage>(&OBJECT, 0x68)(this, context, 0x10, c"pkg".as_ptr(), c), S_OK);
    assert_eq!(method::<ById>(&OBJECT, 0xc0)(this, context, c"9DUMMY".as_ptr(), d), S_OK);
    assert_eq!(method::<ById>(&OBJECT, 0xd0)(this, context, c"pkg".as_ptr(), e), S_OK);
    assert_eq!(method::<Download>(&OBJECT, 0x1d0)(this, context, ids.as_ptr(), 1, f), S_OK);
    type QueryResult = extern "system" fn(This, *mut AsyncBlock, *mut Handle) -> HRESULT;
    type StructResult = extern "system" fn(This, *mut AsyncBlock, *mut [u8; 16]) -> HRESULT;
    type StatusResult = extern "system" fn(This, *mut AsyncBlock) -> HRESULT;
    for (b, slot) in [(&mut *a, 0x40), (&mut *b, 0x60), (&mut *c, 0x70)] {
        assert_eq!(xasync::XAsyncGetStatus(b, true), NETWORK_ERROR);
        let mut query = std::ptr::null();
        assert_eq!(method::<QueryResult>(&OBJECT, slot)(this, b, &mut query), NETWORK_ERROR);
    }
    for (b, slot) in [(&mut *d, 0xc8), (&mut *e, 0xd8)] {
        assert_eq!(xasync::XAsyncGetStatus(b, true), NETWORK_ERROR);
        assert_eq!(method::<StructResult>(&OBJECT, slot)(this, b, &mut [0; 16]), NETWORK_ERROR);
    }
    assert_eq!(xasync::XAsyncGetStatus(f, true), NETWORK_ERROR);
    assert_eq!(method::<StatusResult>(&OBJECT, 0x1d8)(this, f), NETWORK_ERROR);

    type Count = extern "system" fn(This, *mut AsyncBlock, *mut u32) -> HRESULT;
    type Licenses = extern "system" fn(This, *mut AsyncBlock, u32, *mut c_void) -> HRESULT;
    let mut b = block();
    assert_eq!(method::<ForGame>(&OBJECT, 0xf0)(this, context, &mut b), S_OK);
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
    let mut count = 7;
    assert_eq!(method::<Count>(&OBJECT, 0xf8)(this, &mut b, &mut count), S_OK);
    assert_eq!(count, 0);
    assert_eq!(method::<Licenses>(&OBJECT, 0x100)(this, &mut b, 0, std::ptr::null_mut()), S_OK);
}

#[test]
fn offline_async_calls_report_network_error_from_their_result_slots() {
    assert!(VTABLE.0.len() > 0x260 / 8);

    let this: This = &OBJECT;
    type StoreIdAsync =
        extern "system" fn(This, Handle, *const c_char, *mut AsyncBlock) -> HRESULT;
    type ReportFulfillmentAsync = extern "system" fn(
        This,
        Handle,
        *const c_char,
        u32,
        *const c_void,
        *mut AsyncBlock,
    ) -> HRESULT;
    type PurchaseUiAsync = extern "system" fn(
        This,
        Handle,
        *const c_char,
        *const c_char,
        *const c_char,
        *mut AsyncBlock,
    ) -> HRESULT;
    type RedeemUiAsync = extern "system" fn(
        This,
        Handle,
        *const c_char,
        *const *const c_char,
        usize,
        bool,
        *mut AsyncBlock,
    ) -> HRESULT;
    type StatusResult = extern "system" fn(This, *mut AsyncBlock) -> HRESULT;
    type CountResult = extern "system" fn(This, *mut AsyncBlock, *mut u32) -> HRESULT;

    let mut b = block();
    assert_eq!(
        method::<StoreIdAsync>(&OBJECT, 0x258)(
            this,
            handle(&CONTEXT),
            c"9DUMMY".as_ptr(),
            &mut b,
        ),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), NETWORK_ERROR);
    assert_eq!(
        method::<StatusResult>(&OBJECT, 0x260)(this, &mut b),
        NETWORK_ERROR
    );

    let mut b = block();
    let mut remaining = 7u32;
    assert_eq!(
        method::<ReportFulfillmentAsync>(&OBJECT, 0x118)(
            this,
            handle(&CONTEXT),
            c"9DUMMY".as_ptr(),
            1,
            std::ptr::null(),
            &mut b,
        ),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), NETWORK_ERROR);
    assert_eq!(
        method::<CountResult>(&OBJECT, 0x120)(this, &mut b, &mut remaining),
        NETWORK_ERROR
    );
    assert_eq!(remaining, 7);

    let mut b = block();
    assert_eq!(
        method::<PurchaseUiAsync>(&OBJECT, 0x188)(
            this,
            handle(&CONTEXT),
            c"9DUMMY".as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            &mut b,
        ),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), NETWORK_ERROR);
    assert_eq!(
        method::<StatusResult>(&OBJECT, 0x190)(this, &mut b),
        NETWORK_ERROR
    );

    let mut b = block();
    assert_eq!(
        method::<RedeemUiAsync>(&OBJECT, 0x1a8)(
            this,
            handle(&CONTEXT),
            c"DUMMY-TOKEN".as_ptr(),
            std::ptr::null(),
            0,
            false,
            &mut b,
        ),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), NETWORK_ERROR);
    assert_eq!(
        method::<StatusResult>(&OBJECT, 0x1b0)(this, &mut b),
        NETWORK_ERROR
    );

    let mut b = block();
    let mut balance = 3u32;
    assert_eq!(
        method::<StoreIdAsync>(&OBJECT, 0x108)(
            this,
            handle(&CONTEXT),
            c"9DUMMY".as_ptr(),
            &mut b,
        ),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), NETWORK_ERROR);
    assert_eq!(
        method::<CountResult>(&OBJECT, 0x110)(this, &mut b, &mut balance),
        NETWORK_ERROR
    );
    assert_eq!(balance, 3);
}

#[test]
fn the_game_is_licensed_and_the_store_is_offline() {
    let this: This = &OBJECT;
    assert_eq!(size_of::<GameLicense>(), 104);
    type Begin = extern "system" fn(This, Handle, *mut AsyncBlock) -> HRESULT;
    type Result = extern "system" fn(This, *mut AsyncBlock, *mut GameLicense) -> HRESULT;
    let mut b = block();
    assert_eq!(
        method::<Begin>(&OBJECT, 0xe0)(this, handle(&CONTEXT), &mut b),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
    let mut license = std::mem::MaybeUninit::<GameLicense>::zeroed();
    assert_eq!(
        method::<Result>(&OBJECT, 0xe8)(this, &mut b, license.as_mut_ptr()),
        S_OK
    );
    // SAFETY: written by the call.
    let license = unsafe { license.assume_init() };
    assert!(license.is_active && !license.is_trial);

    let mut b = block();
    assert_eq!(
        method::<Begin>(&OBJECT, 0x1b8)(this, handle(&CONTEXT), &mut b),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), NETWORK_ERROR);
    type Count = extern "system" fn(This, *mut AsyncBlock, *mut u32) -> HRESULT;
    assert_eq!(
        method::<Count>(&OBJECT, 0x1c0)(this, &mut b, &mut 0),
        NETWORK_ERROR
    );

    type Durable = extern "system" fn(This, Handle, *const c_char, *mut AsyncBlock) -> HRESULT;
    type License = extern "system" fn(This, *mut AsyncBlock, *mut Handle) -> HRESULT;
    let mut b = block();
    let durable = method::<Durable>(&OBJECT, 0x238);
    assert_eq!(
        durable(this, handle(&CONTEXT), c"9XYZ".as_ptr(), &mut b),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
    let mut l = std::ptr::null();
    assert_eq!(
        method::<License>(&OBJECT, 0x240)(this, &mut b, &mut l),
        S_OK
    );
    assert!(!method::<extern "system" fn(This, Handle) -> bool>(
        &OBJECT, 0xb0
    )(this, l));
}

/// Every slot the 2610 library calls is served: none is the E_NOTIMPL
/// placeholder any more, except the three the public API has no function
/// for (0x170-0x180).
#[test]
fn the_public_store_calls_are_all_served() {
    let placeholder = |slot: usize| VTABLE.0[slot / 8] == missing_at(slot / 8);
    for slot in (0x18..=0x298).step_by(8) {
        let left = matches!(slot, 0x170..=0x180);
        assert_eq!(placeholder(slot), left, "slot {slot:#x}");
    }
}

/// `missing::<N>` for a run-time `n`.
fn missing_at(n: usize) -> *const () {
    macro_rules! table {
        ($($n:literal)*) => { [$(missing::<$n> as *const ()),*] };
    }
    let all = table!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32 33 34 35 36 37 38 39 40 41 42 43 44 45 46 47 48 49 50 51 52 53 54 55 56 57 58 59 60 61 62 63 64 65 66 67 68 69 70 71 72 73 74 75 76 77 78 79 80 81 82 83);
    all[n]
}

/// The catalog and licence-service calls start and fail through the
/// block with the network error, and their results say so; add-ons
/// list none.
#[test]
fn catalog_and_licence_service_calls_are_offline() {
    let this: This = &OBJECT;
    type Begin = extern "system" fn(This, Handle, *mut AsyncBlock) -> HRESULT;
    type Id = extern "system" fn(This, Handle, *const c_char, *mut AsyncBlock) -> HRESULT;
    type Out = extern "system" fn(This, *mut AsyncBlock, *mut Handle) -> HRESULT;
    let offline = |begin: &dyn Fn(*mut AsyncBlock) -> HRESULT, result: usize| {
        let mut b = block();
        assert_eq!(begin(&mut b), S_OK);
        assert_eq!(xasync::XAsyncGetStatus(&mut b, true), NETWORK_ERROR);
        let mut out = handle(&CONTEXT);
        assert_eq!(method::<Out>(&OBJECT, result)(this, &mut b, &mut out), NETWORK_ERROR);
        assert_eq!(out, handle(&CONTEXT), "left alone");
    };
    offline(&|b| method::<Begin>(&OBJECT, 0x58)(this, handle(&CONTEXT), b), 0x60);
    offline(&|b| method::<Begin>(&OBJECT, 0x198)(this, handle(&CONTEXT), b), 0x1a0);
    for (begin, result) in [(0xc0, 0xc8), (0xd0, 0xd8)] {
        offline(&|b| method::<Id>(&OBJECT, begin)(this, handle(&CONTEXT), c"9X".as_ptr(), b), result);
    }
    type ForPackage = extern "system" fn(This, Handle, u32, *const c_char, *mut AsyncBlock) -> HRESULT;
    offline(&|b| method::<ForPackage>(&OBJECT, 0x68)(this, handle(&CONTEXT), 0, c"p".as_ptr(), b), 0x70);
    type Products = extern "system" fn(
        This,
        Handle,
        u32,
        *const *const c_char,
        usize,
        *const *const c_char,
        usize,
        *mut AsyncBlock,
    ) -> HRESULT;
    let ids = [c"9X".as_ptr()];
    offline(
        &|b| method::<Products>(&OBJECT, 0x38)(this, handle(&CONTEXT), 0, ids.as_ptr(), 1, std::ptr::null(), 0, b),
        0x40,
    );

    let mut b = block();
    assert_eq!(method::<Begin>(&OBJECT, 0xf0)(this, handle(&CONTEXT), &mut b), S_OK);
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
    let mut count = 9u32;
    type Count = extern "system" fn(This, *mut AsyncBlock, *mut u32) -> HRESULT;
    assert_eq!(method::<Count>(&OBJECT, 0xf8)(this, &mut b, &mut count), S_OK);
    assert_eq!(count, 0);
    type Licenses = extern "system" fn(This, *mut AsyncBlock, u32, *mut c_void) -> HRESULT;
    assert_eq!(method::<Licenses>(&OBJECT, 0x100)(this, &mut b, 0, std::ptr::null_mut()), S_OK);
    assert_eq!(method::<Licenses>(&OBJECT, 0x100)(this, &mut b, 1, std::ptr::null_mut()), E_INVALIDARG);
}

/// The 2610 library's two newer interfaces reach the store, offline.
#[test]
fn the_newer_interfaces_answer_offline() {
    use crate::modules::xgameruntime::QueryApiImpl;
    for iid in [STORE_ID_IID, AVAILABILITY_IID] {
        let mut object = std::ptr::null_mut();
        assert_eq!(QueryApiImpl(&PROVIDER, &iid, &mut object), S_OK, "{iid}");
        assert_eq!(object.cast_const().cast::<Object>(), &raw const OBJECT);
    }
    let this: This = &OBJECT;
    let availability = [0u8; 0x30];
    assert!(!method::<extern "system" fn(This, *const c_void) -> bool>(&OBJECT, 0x230)(
        this,
        availability.as_ptr().cast()
    ));
    type Updates = extern "system" fn(This, Handle, *const *const c_char, usize, *mut AsyncBlock) -> HRESULT;
    type Count = extern "system" fn(This, *mut AsyncBlock, *mut u32) -> HRESULT;
    let ids = [c"9X".as_ptr()];
    let mut b = block();
    assert_eq!(method::<Updates>(&OBJECT, 0x278)(this, handle(&CONTEXT), ids.as_ptr(), 1, &mut b), S_OK);
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), NETWORK_ERROR);
    assert_eq!(method::<Count>(&OBJECT, 0x280)(this, &mut b, &mut 0), NETWORK_ERROR);
    type ForStoreId = extern "system" fn(This, Handle, *const c_char, u32, u32, *mut AsyncBlock) -> HRESULT;
    let mut b = block();
    assert_eq!(method::<ForStoreId>(&OBJECT, 0x268)(this, handle(&CONTEXT), c"9X".as_ptr(), 0, 25, &mut b), S_OK);
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), NETWORK_ERROR);
}

#[test]
fn a_store_id_without_a_package_is_an_invalid_argument() {
    type Query = extern "system" fn(This, *const c_char, usize, *mut u8) -> HRESULT;
    let query = method::<Query>(&OBJECT, 0x208);
    let mut id = [0u8; 33];
    assert_eq!(
        query(&OBJECT, c"9NOTINSTALLED".as_ptr(), 33, id.as_mut_ptr()),
        E_INVALIDARG
    );
}

#[test]
fn victory_owned_parses_trimmed_case_insensitive_store_ids() {
    let ids = parse_owned_ids(" 9pn4llbr8rch , , 9PLVSSH8849X ");
    assert_eq!(ids, vec!["9PN4LLBR8RCH".to_owned(), "9PLVSSH8849X".to_owned()]);
    assert!(is_durable_owned(&ids, "9PN4LLBR8RCH"));
    assert!(is_durable_owned(&ids, "9pn4llbr8rch"));
    assert!(is_durable_owned(&ids, "9plvssh8849x"));
    assert!(!is_durable_owned(&ids, "9OTHER000000"));
    assert!(!is_durable_owned(&ids, ""));
    assert!(parse_owned_ids(" , ").is_empty());
}
