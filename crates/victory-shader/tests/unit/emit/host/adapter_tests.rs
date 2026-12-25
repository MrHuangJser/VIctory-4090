use super::pick_adapter;

type Card = ((), String, u64, bool);

fn cards() -> Vec<Card> {
    vec![
        ((), "Intel(R) Graphics".to_owned(), 128 << 20, true),
        ((), "NVIDIA GeForce RTX 4070 Ti".to_owned(), 12 << 30, false),
        ((), "AMD Radeon(TM) Graphics".to_owned(), 512 << 20, false),
    ]
}

fn name(all: Vec<Card>, named: Option<&str>) -> String {
    pick_adapter(all, named).unwrap().1
}

#[test]
fn a_warp_shader_host_uses_a_software_adapter() {
    use super::*;
    let _turn = super::super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(host) = Host::new(true) else { return };
    // SAFETY: resolve the device's LUID through the same DXGI runtime.
    let desc = unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
        let adapter: IDXGIAdapter1 = factory.EnumAdapterByLuid(host.device.GetAdapterLuid()).unwrap();
        adapter.GetDesc1().unwrap()
    };
    assert_ne!(
        desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32, 0,
        "WARP selected hardware {:04x}:{:04x}", desc.VendorId, desc.DeviceId
    );
    let created_after_first = Host::device_create_count();
    let host2 = Host::new(true).expect("cached WARP host");
    assert_eq!(
        Host::device_create_count(),
        created_after_first,
        "Host::new(true) must hit the in-process device cache instead of calling D3D12CreateDevice again"
    );
    assert_eq!(
        host.device.as_raw(),
        host2.device.as_raw(),
        "Host::new(true) must reuse the cached ID3D12Device within the process"
    );
}

#[test]
fn the_card_with_the_most_own_memory_unless_one_is_named() {
    // A laptop: the monitor on the integrated GPU, the card without outputs.
    assert_eq!(name(cards(), None), "NVIDIA GeForce RTX 4070 Ti");
    assert_eq!(name(cards(), Some("  ")), "NVIDIA GeForce RTX 4070 Ti");
    assert_eq!(name(cards(), Some("intel")), "Intel(R) Graphics");
    // A name no card has: the rule as without one.
    assert_eq!(name(cards(), Some("arc b580")), "NVIDIA GeForce RTX 4070 Ti");
    assert!(pick_adapter(Vec::<Card>::new(), None).is_none());
}

#[test]
fn of_two_cards_the_one_the_monitor_is_on() {
    let two = || {
        vec![
            ((), "NVIDIA GeForce RTX 5070".to_owned(), 12 << 30, true),
            ((), "NVIDIA GeForce RTX 5060 Ti".to_owned(), 16 << 30, false),
        ]
    };
    assert_eq!(name(two(), None), "NVIDIA GeForce RTX 5070");
    assert_eq!(name(two(), Some("5060")), "NVIDIA GeForce RTX 5060 Ti");
    // Monitors on both: Windows' first.
    let mut both = two();
    both[1].3 = true;
    assert_eq!(name(both, None), "NVIDIA GeForce RTX 5070");
    // No monitor on either (a remote session): the most memory.
    let mut none = two();
    none[0].3 = false;
    assert_eq!(name(none, None), "NVIDIA GeForce RTX 5060 Ti");
}
