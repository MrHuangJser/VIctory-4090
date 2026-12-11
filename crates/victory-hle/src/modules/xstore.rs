//! XStore as an offline console answers it: the game's own licence is
//! local and active (a full, owned game); the user owns no add-ons and no
//! add-on licences; what needs the store service (catalog and product
//! queries, licence checks for what is not installed, consumables, purchase
//! and update pages, collection ids, update checks and downloads) fails
//! with the documented store network error.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{c_char, c_void};

use super::xasync::{self, AsyncBlock, E_ILLEGAL_METHOD_CALL, E_INVALIDARG};
use super::xgameruntime::{
    Guid, HRESULT, Interface, Methods, Object, S_OK, add_ref, missing, put, put_string, text,
    token, with_spare,
};
use super::xpackage;
use crate::runtime;

pub const PROVIDER: Guid = Guid::new(
    0x0dd1_12ac,
    0x7c24,
    0x448c,
    [0xb9, 0x2b, 0x39, 0x60, 0xfb, 0x5b, 0xd3, 0x0c],
);
/// As the title (2026) asks for it; every slot it calls takes
/// the public API's arguments in the 2020 order.
pub const IID_2026: Guid = Guid::new(
    0xb09d_803c,
    0x2414,
    0x4a05,
    [0x82, 0xc6, 0x66, 0xdf, 0xdc, 0x9e, 0x9a, 0x44],
);
/// The same table extended by durables licensing (0x238, 0x240).
pub const DURABLES_IID: Guid = Guid::new(
    0x2d42_fea5,
    0xe71d,
    0x4b76,
    [0x97, 0xcd, 0xc5, 0x0a, 0xfb, 0xb3, 0xae, 0x5d],
);

/// What xgameruntime.lib (2610) asks for before slots 0x268-0x288
/// (`XStoreQueryAssociatedProductsForStoreId*`, `XStoreQueryPackageUpdates*`).
pub const STORE_ID_IID: Guid = Guid::new(
    0x5c48_dedf,
    0x0b67,
    0x4492,
    [0xa4, 0xb5, 0x68, 0x29, 0xb8, 0xe7, 0x96, 0xe1],
);
/// And before slot 0x230 (`XStoreIsAvailabilityPurchasable`).
pub const AVAILABILITY_IID: Guid = Guid::new(
    0x60b0_9f4e,
    0x1b85,
    0x45b1,
    [0x82, 0x6c, 0x16, 0x91, 0x18, 0xe2, 0x30, 0xe1],
);

pub static OBJECT: Object = Object::new("store", &VTABLE);
/// One table answers all of them: each slot is the same method under each.
pub const INTERFACES: &[Interface] = &[
    (PROVIDER, IID_2026, &OBJECT),
    (PROVIDER, DURABLES_IID, &OBJECT),
    (PROVIDER, STORE_ID_IID, &OBJECT),
    (PROVIDER, AVAILABILITY_IID, &OBJECT),
];

/// The documented "failed to communicate with the store network".
pub const NETWORK_ERROR: HRESULT = 0x8924_5301_u32 as i32;

type This = *const Object;
type Handle = *const c_void;

/// Contexts and product queries hold nothing (queries are always empty),
/// so their handles are fixed addresses. A licence handle says whether it
/// is valid by which address it is.
static CONTEXT: u8 = 0;
static QUERY: u8 = 0;
static VALID: u8 = 0;
static INVALID: u8 = 0;
fn handle(of: &'static u8) -> Handle {
    (of as *const u8).cast()
}

/// Identifies our calls on a block: one per result shape.
static FAILED: u8 = 0;
static QUERY_CALL: u8 = 0;
static LICENSE_CALL: u8 = 0;
static GAME_LICENSE: u8 = 0;
static ADDON_LICENSES: u8 = 0;

fn offline(block: *mut AsyncBlock, what: &str) -> HRESULT {
    tracing::info!(what, "store call: offline");
    xasync::finished(block, (&raw const FAILED).cast(), NETWORK_ERROR)
}
/// The result functions of calls that failed: their status.
extern "system" fn status(_: This, block: *mut AsyncBlock) -> HRESULT {
    xasync::XAsyncGetStatus(block, false)
}

extern "system" fn create_context(_: This, _user: *const c_void, out: *mut Handle) -> HRESULT {
    put(out, handle(&CONTEXT))
}
extern "system" fn close(_: This, _: Handle) {}

extern "system" fn associated_products_async(
    _: This,
    _: Handle,
    _kinds: u32,
    _per_page: u32,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "associated products")
}

/// The user owns no add-ons: an empty query.
extern "system" fn entitled_products_async(
    _: This,
    _: Handle,
    _kinds: u32,
    _per_page: u32,
    block: *mut AsyncBlock,
) -> HRESULT {
    xasync::finished_with(
        block,
        (&raw const QUERY_CALL).cast(),
        Ok(xasync::bytes(handle(&QUERY))),
    )
}
extern "system" fn query_result(_: This, block: *mut AsyncBlock, out: *mut Handle) -> HRESULT {
    xasync::result(block, (&raw const QUERY_CALL).cast(), out)
}
/// Empty, so the callback never runs.
extern "system" fn enumerate_products(
    _: This,
    _: Handle,
    _: *mut c_void,
    _: *const c_void,
) -> HRESULT {
    S_OK
}
extern "system" fn has_more_pages(_: This, _: Handle) -> bool {
    false
}
/// There is no next page to ask for.
extern "system" fn next_page_async(_: This, _: Handle, block: *mut AsyncBlock) -> HRESULT {
    xasync::finished(block, (&raw const QUERY_CALL).cast(), E_ILLEGAL_METHOD_CALL)
}

fn license_for(owned: bool, block: *mut AsyncBlock) -> HRESULT {
    let license = handle(if owned { &VALID } else { &INVALID });
    xasync::finished_with(
        block,
        (&raw const LICENSE_CALL).cast(),
        Ok(xasync::bytes(license)),
    )
}
/// Only the game's own package is installed, so only its licence is valid.
extern "system" fn license_for_package_async(
    _: This,
    _: Handle,
    package: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    let ours = text(package).is_some_and(|p| p == xpackage::identifier());
    license_for(ours, block)
}
fn parse_owned_ids(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty())
        .collect()
}

fn owned_ids() -> &'static [String] {
    static OWNED: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    OWNED.get_or_init(|| {
        let ids = std::env::var("VICTORY_OWNED")
            .ok()
            .map(|v| parse_owned_ids(&v))
            .unwrap_or_default();
        if !ids.is_empty() {
            tracing::info!(owned = ?ids, "store: add-ons the user owns (VICTORY_OWNED)");
        }
        ids
    })
}

fn is_durable_owned(ids: &[String], store_id: &str) -> bool {
    !store_id.is_empty() && ids.iter().any(|o| o.eq_ignore_ascii_case(store_id))
}

/// Durable add-on licence check: honours store IDs listed in `VICTORY_OWNED`
/// (comma-separated, case-insensitive) and logs each distinct queried ID once.
extern "system" fn license_for_durables_async(
    _: This,
    _: Handle,
    store_id: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    let id = text(store_id).unwrap_or_default();
    let owned = is_durable_owned(owned_ids(), &id);
    static ASKED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let first = ASKED
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.to_ascii_uppercase());
    if first {
        tracing::info!(store_id = %id, owned, "store: durable licence asked");
    }
    license_for(owned, block)
}
extern "system" fn license_result(_: This, block: *mut AsyncBlock, out: *mut Handle) -> HRESULT {
    xasync::result(block, (&raw const LICENSE_CALL).cast(), out)
}
extern "system" fn is_license_valid(_: This, license: Handle) -> bool {
    license == handle(&VALID)
}

/// The game licence, as the public API lays it out.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GameLicense {
    pub sku_store_id: [u8; 18],
    pub is_active: bool,
    pub is_trial_owned_by_this_user: bool,
    pub is_disc_license: bool,
    pub is_trial: bool,
    pub trial_seconds_remaining: u32,
    pub trial_unique_id: [u8; 64],
    pub expiration: i64,
}

/// A full, active licence for the game's SKU (`<store id>/0010`, the
/// store's first SKU), not a trial, without expiry.
fn game_license() -> GameLicense {
    let mut sku = [0u8; 18];
    let id = format!("{}/0010", runtime::title().store_id);
    let len = id.len().min(sku.len() - 1);
    sku[..len].copy_from_slice(&id.as_bytes()[..len]);
    GameLicense {
        sku_store_id: sku,
        is_active: true,
        is_trial_owned_by_this_user: false,
        is_disc_license: false,
        is_trial: false,
        trial_seconds_remaining: 0,
        trial_unique_id: [0; 64],
        expiration: 0,
    }
}

extern "system" fn game_license_async(_: This, _: Handle, block: *mut AsyncBlock) -> HRESULT {
    let license = xasync::bytes(game_license());
    xasync::finished_with(block, (&raw const GAME_LICENSE).cast(), Ok(license))
}
extern "system" fn game_license_result(
    _: This,
    block: *mut AsyncBlock,
    out: *mut GameLicense,
) -> HRESULT {
    xasync::result(block, (&raw const GAME_LICENSE).cast(), out)
}

/// `XStoreQueryProductsAsync`: the catalog needs the service.
#[allow(clippy::too_many_arguments)] // the public API's
extern "system" fn products_async(
    _: This,
    _: Handle,
    _kinds: u32,
    _store_ids: *const *const c_char,
    _store_id_count: usize,
    _action_filters: *const *const c_char,
    _action_filter_count: usize,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "products")
}
extern "system" fn product_for_game_async(_: This, _: Handle, block: *mut AsyncBlock) -> HRESULT {
    offline(block, "product for the game")
}
extern "system" fn product_for_package_async(
    _: This,
    _: Handle,
    _kinds: u32,
    _package: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "product for a package")
}
/// Store ids and packages alike: whether a licence could be acquired.
extern "system" fn can_acquire_async(_: This, _: Handle, _id: *const c_char, block: *mut AsyncBlock) -> HRESULT {
    offline(block, "licence acquisition check")
}
extern "system" fn struct_status(_: This, block: *mut AsyncBlock, _out: *mut c_void) -> HRESULT {
    xasync::XAsyncGetStatus(block, false)
}

/// The user owns no add-ons, so none has a licence: an empty list.
extern "system" fn addon_licenses_async(_: This, _: Handle, block: *mut AsyncBlock) -> HRESULT {
    xasync::finished(block, (&raw const ADDON_LICENSES).cast(), S_OK)
}
extern "system" fn addon_license_count(_: This, block: *mut AsyncBlock, out: *mut u32) -> HRESULT {
    match xasync::XAsyncGetStatus(block, false) {
        S_OK => put(out, 0),
        hr => hr,
    }
}
extern "system" fn addon_licenses(_: This, block: *mut AsyncBlock, count: u32, _out: *mut c_void) -> HRESULT {
    match xasync::XAsyncGetStatus(block, false) {
        S_OK if count == 0 => S_OK,
        S_OK => E_INVALIDARG,
        hr => hr,
    }
}

extern "system" fn consumable_balance_async(
    _: This,
    _: Handle,
    _store_id: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "consumable balance")
}
extern "system" fn report_fulfillment_async(
    _: This,
    _: Handle,
    _store_id: *const c_char,
    _quantity: u32,
    _tracking_id: *const c_void,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "consumable fulfillment")
}
/// Collections and purchase ids alike.
extern "system" fn user_id_async(
    _: This,
    _: Handle,
    _ticket: *const c_char,
    _publisher_user_id: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "user store id")
}
extern "system" fn size_status(_: This, block: *mut AsyncBlock, _out: *mut usize) -> HRESULT {
    xasync::XAsyncGetStatus(block, false)
}
extern "system" fn string_status(
    _: This,
    block: *mut AsyncBlock,
    _: usize,
    _: *mut c_char,
) -> HRESULT {
    xasync::XAsyncGetStatus(block, false)
}
extern "system" fn count_status(_: This, block: *mut AsyncBlock, _out: *mut u32) -> HRESULT {
    xasync::XAsyncGetStatus(block, false)
}
extern "system" fn array_status(
    _: This,
    block: *mut AsyncBlock,
    _: u32,
    _: *mut c_void,
) -> HRESULT {
    xasync::XAsyncGetStatus(block, false)
}

extern "system" fn purchase_ui_async(
    _: This,
    _: Handle,
    _store_id: *const c_char,
    _name: *const c_char,
    _json: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "purchase page")
}
extern "system" fn product_page_ui_async(
    _: This,
    _: Handle,
    _store_id: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "product page")
}
extern "system" fn redeem_ui_async(
    _: This,
    _: Handle,
    _token: *const c_char,
    _allowed: *const *const c_char,
    _allowed_count: usize,
    _disallow_csv: bool,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "redeem page")
}
extern "system" fn updates_async(_: This, _: Handle, block: *mut AsyncBlock) -> HRESULT {
    offline(block, "update check")
}
/// Installing updates or packages by id alike.
extern "system" fn install_async(
    _: This,
    _: Handle,
    _ids: *const *const c_char,
    _count: usize,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "package download")
}

// Licence tokens and the remaining store pages: the service, so the
// network error.

extern "system" fn license_token_async(
    _: This,
    _: Handle,
    _product_ids: *const *const c_char,
    _count: usize,
    _developer_string: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "licence token")
}
extern "system" fn rate_and_review_ui_async(_: This, _: Handle, block: *mut AsyncBlock) -> HRESULT {
    offline(block, "rate and review page")
}
extern "system" fn associated_products_ui_async(
    _: This,
    _: Handle,
    _store_id: *const c_char,
    _kinds: u32,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "associated products page")
}
extern "system" fn gifting_ui_async(
    _: This,
    _: Handle,
    _store_id: *const c_char,
    _name: *const c_char,
    _json: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "gifting page")
}
extern "system" fn associated_for_store_id_async(
    _: This,
    _: Handle,
    _store_id: *const c_char,
    _kinds: u32,
    _per_page: u32,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "associated products for a store id")
}
extern "system" fn package_updates_async(
    _: This,
    _: Handle,
    _ids: *const *const c_char,
    _count: usize,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "package update check")
}
/// `XStoreIsAvailabilityPurchasable(availability)`, the 0x30-byte value
/// passed by address: what can be bought is the store's to say, and it
/// cannot be reached.
extern "system" fn is_purchasable(_: This, _availability: *const c_void) -> bool {
    false
}

/// The result functions of failed calls with one out parameter (a query
/// handle, a can-acquire or rate-and-review result): their status, and the
/// out parameter left alone.
extern "system" fn out_status(_: This, block: *mut AsyncBlock, _out: *mut c_void) -> HRESULT {
    xasync::XAsyncGetStatus(block, false)
}

/// The game's own store id maps to its installation; nothing else is
/// installed, and any other id gets the documented E_INVALIDARG (not
/// XPackage's "could not resolve" error).
extern "system" fn package_identifier(
    _: This,
    store_id: *const c_char,
    size: usize,
    buffer: *mut u8,
) -> HRESULT {
    let title = runtime::title();
    match text(store_id) {
        Some(id) if !title.store_id.is_empty() && id == title.store_id => {
            put_string(&xpackage::identifier(), size, buffer, std::ptr::null_mut())
        }
        _ => E_INVALIDARG,
    }
}

/// Licences never change offline, so these callbacks never run.
extern "system" fn register(
    _: This,
    _: Handle,
    _queue: *const c_void,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    put(out, token())
}
extern "system" fn unregister(_: This, _: Handle, _token: u64, _wait: bool) -> bool {
    true
}

static VTABLE: Methods<92> = with_spare([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    create_context as *const (),             // 0x18
    close as *const (),                      // 0x20
    associated_products_async as *const (),  // 0x28
    query_result as *const (),               // 0x30
    products_async as *const (),             // 0x38 products by id
    query_result as *const (),               // 0x40
    entitled_products_async as *const (),    // 0x48
    query_result as *const (),               // 0x50
    product_for_game_async as *const (),     // 0x58 product for the game
    query_result as *const (),               // 0x60
    product_for_package_async as *const (),  // 0x68 product for a package
    query_result as *const (),               // 0x70
    enumerate_products as *const (),         // 0x78
    has_more_pages as *const (),             // 0x80
    next_page_async as *const (),            // 0x88
    query_result as *const (),               // 0x90
    close as *const (),                      // 0x98 a product query
    license_for_package_async as *const (),  // 0xa0
    license_result as *const (),             // 0xa8
    is_license_valid as *const (),           // 0xb0
    close as *const (),                      // 0xb8 a licence
    can_acquire_async as *const (),          // 0xc0 can acquire for store id
    struct_status as *const (),              // 0xc8
    can_acquire_async as *const (),          // 0xd0 can acquire for package
    struct_status as *const (),              // 0xd8
    game_license_async as *const (),         // 0xe0
    game_license_result as *const (),        // 0xe8
    addon_licenses_async as *const (),       // 0xf0 add-on licences
    addon_license_count as *const (),        // 0xf8
    addon_licenses as *const (),             // 0x100
    consumable_balance_async as *const (),   // 0x108
    count_status as *const (),               // 0x110
    report_fulfillment_async as *const (),   // 0x118
    count_status as *const (),               // 0x120
    user_id_async as *const (),              // 0x128 collections id
    size_status as *const (),                // 0x130
    string_status as *const (),              // 0x138
    user_id_async as *const (),              // 0x140 purchase id
    size_status as *const (),                // 0x148
    string_status as *const (),              // 0x150
    license_token_async as *const (),        // 0x158 licence token
    size_status as *const (),                // 0x160
    string_status as *const (),              // 0x168
    missing::<46> as *const (),              // 0x170
    missing::<47> as *const (),              // 0x178
    missing::<48> as *const (),              // 0x180
    purchase_ui_async as *const (),          // 0x188
    status as *const (),                     // 0x190
    rate_and_review_ui_async as *const (),   // 0x198 rate and review
    out_status as *const (),                 // 0x1a0
    redeem_ui_async as *const (),            // 0x1a8
    status as *const (),                     // 0x1b0
    updates_async as *const (),              // 0x1b8
    count_status as *const (),               // 0x1c0
    array_status as *const (),               // 0x1c8
    install_async as *const (),              // 0x1d0 download updates
    status as *const (),                     // 0x1d8
    install_async as *const (),              // 0x1e0 updates
    status as *const (),                     // 0x1e8
    install_async as *const (),              // 0x1f0 packages by store id
    count_status as *const (),               // 0x1f8
    array_status as *const (),               // 0x200
    package_identifier as *const (),         // 0x208
    register as *const (),                   // 0x210 game licence changed
    unregister as *const (),                 // 0x218
    register as *const (),                   // 0x220 package licence lost
    unregister as *const (),                 // 0x228
    is_purchasable as *const (),             // 0x230 XStoreIsAvailabilityPurchasable
    license_for_durables_async as *const (), // 0x238
    license_result as *const (),             // 0x240
    associated_products_ui_async as *const (), // 0x248 associated products page
    status as *const (),                     // 0x250
    product_page_ui_async as *const (),      // 0x258
    status as *const (),                     // 0x260
    associated_for_store_id_async as *const (), // 0x268
    out_status as *const (),                 // 0x270
    package_updates_async as *const (),      // 0x278
    count_status as *const (),               // 0x280
    array_status as *const (),               // 0x288
    gifting_ui_async as *const (),           // 0x290 gifting page
    status as *const (),                     // 0x298
]);

#[cfg(test)]
#[path = "../../tests/unit/modules/xstore.rs"]
mod tests;

/// Sizes and offsets as the GDK 2610 headers lay them out (a C++ probe
/// compiled against them).
#[cfg(test)]
#[path = "../../tests/unit/modules/xstore/abi.rs"]
mod abi;
