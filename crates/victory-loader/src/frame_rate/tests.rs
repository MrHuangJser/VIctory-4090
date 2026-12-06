use super::*;

#[test]
fn intervals_and_rates() {
    assert_eq!(parse_interval_ms("16.667"), Some(16.667));
    assert_eq!(parse_interval_ms(" 0 "), Some(0.0));
    assert_eq!(parse_interval_ms("-1"), None);
    assert_eq!(parse_interval_ms("fast"), None);
    assert_eq!(parse_interval_ms("1001"), None);
    assert_eq!(title_rate(16.667, None), Some(60));
    assert_eq!(title_rate(8.333, None), Some(120));
    assert_eq!(title_rate(33.333, None), Some(30));
    assert_eq!(title_rate(0.0, None), Some(0));
    assert_eq!(title_rate(0.5, None), Some(1000));
    assert_eq!(title_rate(16.667, Some("off")), None);
    assert_eq!(title_rate(0.0, Some("90")), Some(90));
    assert_eq!(title_rate(0.0, Some("lots")), None);
    assert_eq!(parse_interval_us("1000"), Some(1000));
    assert_eq!(parse_interval_us("16667"), Some(16667));
    assert_eq!(parse_interval_us("999"), None);
    assert_eq!(parse_interval_us("1000001"), None);
    // 1000 us is the launcher's "no cap". The title's own limiter must
    // follow it: left at its setting of 30, a frame just past 33.3 ms
    // waits out the next tick and the present locks at 66.7 ms.
    assert_eq!(title_rate(1000.0 / 1000.0, None), Some(1000));
    assert_eq!(title_rate(16667.0 / 1000.0, None), Some(60));
    assert_eq!(title_rate(33333.0 / 1000.0, None), Some(30));
}

/// The title's own arithmetic: its 30 is the 33,333 us the log shows,
/// on a 60 Hz display and on a 120 Hz one.
#[test]
fn the_titles_intervals() {
    assert_eq!(title_frame_us(30), 33333);
    assert_eq!(title_frame_us(60), 16666);
    assert_eq!(title_frame_us(0), 1000);
    assert_eq!(title_frame_us(5000), 1000);
    assert_eq!(title_interval_us(30, false), 33333);
    assert_eq!(title_interval_us(30, true), 33333);
    assert_eq!(title_interval_us(40, true), 25000);
    assert_eq!(title_interval_us(60, false), 16667);
    assert_eq!(title_interval_us(60, true), 16667);
    assert_eq!(title_interval_us(120, true), 8333);
    assert_eq!(title_interval_us(120, false), 16667);
    assert_eq!(title_interval_us(0, false), 16667);
    assert_eq!(title_interval_us(0, true), 8333);
    assert_eq!(title_interval_us(20, false), 50000);
}


#[test]
fn the_replacements_load_the_rate_and_the_sites_are_hashes() {
    let code = replacement(Kind::SimRate, 60);
    assert_eq!(code.len() + usize::from(code[6]), 20, "the jump lands 20 bytes on (the title's vcvtsi2ss)");
    assert_eq!(replacement(Kind::Load, 60), [0xb8, 60, 0, 0, 0, 0x90]);
    assert_eq!(replacement(Kind::SimRate, 0)[1..5], 1000u32.to_le_bytes());
    for site in &SITES {
        assert!(site.hash.len() == 64 && site.hash.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(site.len >= replacement(site.kind, 60).len());
    }
}

#[cfg(windows)]
#[test]
fn frame_rate_sites_are_changed_together() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_READONLY, VirtualAlloc, VirtualFree, VirtualProtect};
    let site = |at: usize, kind: Kind, bytes: &[u8]| Site {
        at,
        kind,
        len: bytes.len(),
        hash: Box::leak(blake3::hash(bytes).to_hex().to_string().into_boxed_str()),
    };
    // SAFETY: fresh memory of our own, written and run inside it.
    unsafe {
        let place = VirtualAlloc(std::ptr::null(), 0x10000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as *mut u8;
        assert!(!place.is_null());
        // Windows of bytes of our own (int3s): one as expected, one that differs.
        let across_pages = 0xffe;
        let bytes: Vec<u8> = (0..56).map(|n| if n % 7 == 0 { 0x90 } else { 0xcc }).collect();
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), place.add(across_pages), bytes.len());
        let mut other = bytes.clone();
        other[2] = 0x14;
        std::ptr::copy_nonoverlapping(other.as_ptr(), place.add(0x200), other.len());
        // The simulation's rate as a function: 20 bytes, then vcvtsi2ss
        // xmm0, xmm0, rax and ret; the replacement jumps over the 20.
        let mut sim = vec![0xcc_u8; 20];
        sim.extend([0xc4, 0xe1, 0xfa, 0x2a, 0xc0]);
        let mut f = sim.clone();
        f.push(0xc3);
        std::ptr::copy_nonoverlapping(f.as_ptr(), place.add(0x300), f.len());
        let mine = [
            site(across_pages, Kind::Load, &bytes),
            Site { at: 0x200, ..site(0x200, Kind::Load, &bytes) },
            site(0x300, Kind::SimRate, &sim),
            site(0xfff0, Kind::Load, &bytes),
        ];
        let mut old = 0;
        assert_ne!(VirtualProtect(place.cast(), 0x1000, PAGE_EXECUTE_READ, &mut old), 0);
        assert_ne!(VirtualProtect(place.add(0x1000).cast(), 0x1000, PAGE_READONLY, &mut old), 0);
        let done = apply(place as usize, 0x10000, 60, &mine);
        assert_eq!(done[..3], [Patched::Withheld, Patched::Differs, Patched::Withheld]);
        assert!(matches!(done[3], Patched::Failed(_)));
        assert_eq!(std::slice::from_raw_parts(place.add(across_pages), bytes.len()), bytes);
        assert_eq!(std::slice::from_raw_parts(place.add(0x300), sim.len()), sim);
        let done = apply(place as usize, 0x10000, 60, &[mine[0], mine[2]]);
        assert_eq!(done, [Patched::Done; 2]);
        let after = std::slice::from_raw_parts(place.add(across_pages), bytes.len());
        assert_eq!(after[..6], replacement(Kind::Load, 60)[..]);
        assert_eq!(after[6..], bytes[6..]);
        assert_eq!(std::slice::from_raw_parts(place.add(0x200), other.len()), &other[..]);
        let rate: extern "system" fn() -> f32 = std::mem::transmute(place.add(0x300));
        assert_eq!(rate(), 60.0);
        for (offset, protection) in [(0, PAGE_EXECUTE_READ), (0x1000, PAGE_READONLY)] {
            assert_ne!(VirtualProtect(place.add(offset).cast(), 1, PAGE_EXECUTE_READWRITE, &mut old), 0);
            assert_eq!(old, protection);
        }
        VirtualFree(place.cast(), 0, MEM_RELEASE);
    }
}
