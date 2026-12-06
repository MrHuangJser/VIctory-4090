use super::*;
use crate::{HleResolver, HostPolicy};
use victory_loader::ImportResolver;
use victory_loader::Resolution;
use victory_pe::ImportSymbol;

#[test]
fn the_interface_id_import_is_bound_to_data() {
    let symbol = ImportSymbol::Name {
        hint: 0,
        name: "IID_ID3D12Device".into(),
    };
    let r = HleResolver::new(HostPolicy::none());
    let Resolution::Found { address, .. } = r.resolve("d3d12_xs.dll", &symbol) else {
        panic!("not bound");
    };
    // SAFETY: the address is our static id.
    assert_eq!(unsafe { *(address as *const [u8; 16]) }, device::IID);
}

fn bound(name: &str) -> Option<usize> {
    let symbol = ImportSymbol::Name {
        hint: 0,
        name: name.into(),
    };
    match HleResolver::new(HostPolicy::none()).resolve("d3d12_xs.dll", &symbol) {
        Resolution::Found { address, .. } => Some(address),
        _ => None,
    }
}

/// Every id is bound to its value.
#[test]
fn interface_id_imports_hold_their_values() {
    let text = |name: &str| {
        let address = bound(name).unwrap_or_else(|| panic!("{name} not bound"));
        // SAFETY: the address is one of our static ids.
        victory_gpu::object::guid_text(unsafe { &*(address as *const Iid) })
    };
    assert_eq!(text("IID_ID3D12Fence"), "0a753dcf-c4d8-4b91-adf6-be5a60d95a76");
    assert_eq!(text("IID_ID3D12Resource"), "696442be-a72e-4059-bc79-5b5c98040fad");
    assert_eq!(text("IID_IGraphicsUnknown"), "aceeea63-e0a9-4a1c-bbec-71b2f485f758");
    assert_eq!(text("IID_IDXGIAdapter2"), "0aa1ae0a-fa0e-4b84-8644-e05ff8e5acb5");
    assert_eq!(text("WKPDID_D3DDebugObjectNameW"), "4cca5fd8-921f-42c8-8566-70caf2a9b741");
    let mut ids: Vec<Iid> = DATA_IDS.iter().map(|(_, id)| *id).collect();
    ids.push(device::IID);
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), DATA_IDS.len() + 1, "ids are distinct");
}

/// Every name the module serves is bound through the resolver to the
/// address the module gives it, each name once; a name it does not
/// serve is not bound and is left to the loader's reporting stub.
#[test]
fn every_served_name_is_bound_once() {
    let exports = module().exports;
    let mut names: Vec<&str> = exports.iter().map(|e| e.name).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), exports.len(), "names are distinct");
    for export in &exports {
        assert_ne!(export.address, 0, "{}", export.name);
        assert_eq!(bound(export.name), Some(export.address), "{}", export.name);
    }
    assert_eq!(bound("VIctoryNoSuchExport"), None);
}

#[test]
fn no_debug_layer_and_debug_flags_are_kept() {
    let mut out = std::ptr::dangling_mut::<c_void>();
    assert_eq!(get_debug_interface(&DATA_IDS[3].1, &mut out), E_NOINTERFACE);
    assert!(out.is_null());
    assert_eq!(set_process_debug_flags(0x0100_0000), S_OK);
    assert_eq!(get_process_debug_flags(), 0x0100_0000);
    assert_eq!(set_process_debug_flags(0), S_OK);
    assert_eq!(get_process_debug_flags(), 0);
    flush_entire_cpu_cache();
}
