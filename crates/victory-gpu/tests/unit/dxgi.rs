use super::*;
use crate::object::{E_NOINTERFACE, slot};

#[test]
fn the_factory_table_has_room_after_its_last_method() {
    crate::object::assert_room::<{ crate::object::FACTORY }, 40>(&super::FACTORY_FUNCTIONS, 32);
}

type Query = extern "system" fn(This, *const Iid, *mut This) -> HRESULT;
type Get = extern "system" fn(This, *mut This) -> HRESULT;
type Indexed = extern "system" fn(This, u32, *mut This) -> HRESULT;
type Describe = extern "system" fn(This, *mut AdapterDescription) -> HRESULT;

/// Minecraft's startup: device → DXGI device (newest first) → adapter →
/// description, factory, first output.
#[test]
fn startup_walks_from_device_to_output() {
    let d3d = crate::device::device();
    let newest_pc = guid(
        0x6007896c,
        0x3244,
        0x4afd,
        [0xbf, 0x18, 0xa6, 0xd3, 0xbe, 0xda, 0x50, 0x23],
    );
    let mut dxgi = std::ptr::null();
    let qi = slot::<Query>(d3d, 0);
    assert_eq!(qi(d3d, &newest_pc, &mut dxgi), E_NOINTERFACE);
    assert!(dxgi.is_null());
    assert_eq!(qi(d3d, &DEVICE_IIDS[2], &mut dxgi), S_OK);
    assert_eq!(dxgi, device());

    let mut adapter = std::ptr::null();
    assert_eq!(slot::<Get>(dxgi, 0x38)(dxgi, &mut adapter), S_OK);
    let mut description = std::mem::MaybeUninit::<AdapterDescription>::uninit();
    assert_eq!(
        slot::<Describe>(adapter, 0x40)(adapter, description.as_mut_ptr()),
        S_OK
    );
    // SAFETY: written above.
    assert_eq!(unsafe { description.assume_init() }.vendor, AMD);

    let mut factory = std::ptr::null();
    let parent = slot::<Query>(adapter, 0x30);
    assert_eq!(parent(adapter, &FACTORY_IIDS[2], &mut factory), S_OK);
    let mut again = std::ptr::null();
    assert_eq!(slot::<Indexed>(factory, 0x38)(factory, 0, &mut again), S_OK);
    assert_eq!(again, adapter);

    let mut output = std::ptr::null();
    let outputs = slot::<Indexed>(adapter, 0x38);
    assert_eq!(outputs(adapter, 0, &mut output), S_OK);
    assert!(!output.is_null());
    assert_eq!(outputs(adapter, 1, &mut output), NOT_FOUND);
}

#[test]
fn out_of_range_enumeration_clears_output() {
    for (object, offset, method) in [
        (&FACTORY_OBJECT, 0x38, "EnumAdapters"),
        (&FACTORY_OBJECT, 0x60, "EnumAdapters1"),
        (&ADAPTER_OBJECT, 0x38, "EnumOutputs"),
    ] {
        let enumerate = slot::<Indexed>(object, offset);
        let mut out = object as This;
        assert_eq!(enumerate(object, 1, &mut out), NOT_FOUND, "{method}");
        assert!(out.is_null(), "{method} left a stale output pointer");
    }
}
