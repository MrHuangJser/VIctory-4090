use super::*;

fn retail() -> Option<Vec<u8>> {
    Some(std::fs::read(std::env::var_os("VICTORY_DISPLAY_PROFILE_TEST_IMAGE")?).unwrap())
}

/// With the retail executable named by `VICTORY_DISPLAY_PROFILE_TEST_IMAGE`
/// (not part of the repository): heap 2 and the total grow by the same
/// amount, and a patched image is refused; without it, nothing is checked.
#[test]
fn grows_the_render_target_heap() {
    let Some(bytes) = retail() else { return };
    let mut image = victory_loader::prepare(&bytes).unwrap();
    prepare_rt_heap(&mut image, 8_000 << 20).unwrap();
    assert_eq!(u64::from_le_bytes(*field::<8>(&mut image, RT_HEAP).unwrap()), 8_000 << 20);
    assert_eq!(u64::from_le_bytes(*field::<8>(&mut image, SERIES_X_TABLE).unwrap()), STOCK_TOTAL + (8_000 << 20) - STOCK_RT_HEAP);
    // The other eight heaps are as they were.
    let fresh = victory_loader::prepare(&bytes).unwrap();
    let (mut fresh, mut patched) = (fresh, image);
    for heap in (0..9).filter(|&h| h != 2) {
        let at = SERIES_X_TABLE + 8 + heap * 8;
        assert_eq!(field::<8>(&mut fresh, at).unwrap(), field::<8>(&mut patched, at).unwrap());
    }
    assert!(prepare_rt_heap(&mut patched, 9_000 << 20).is_err());
}

/// With the retail executable (as above): the scene pool's count is the
/// one asked, the four `lea`s name the new section, which is the image's
/// last, zero-filled by the loader and big enough; the Series S count is
/// untouched.
#[test]
fn grows_the_scene_pool() {
    let Some(bytes) = retail() else { return };
    let mut image = victory_loader::prepare(&bytes).unwrap();
    let before = image.info.size_of_image;
    let stock = *field::<10>(&mut image, SCENE_POOL_UNITS).unwrap();
    let units = 1_600 * 16;
    assert_eq!(prepare_scene_pool(&mut image, units).unwrap(), before);
    let now = *field::<10>(&mut image, SCENE_POOL_UNITS).unwrap();
    assert_eq!(now[..6], stock[..6]);
    assert_eq!(now[6..], units.to_le_bytes());
    assert!(image.info.size_of_image >= before + units * 8);
    for (rva, _) in UNIT_ARRAY_LEAS {
        let lea = *field::<7>(&mut image, rva).unwrap();
        let disp = i32::from_le_bytes(lea[3..].try_into().unwrap());
        assert_eq!(rva.wrapping_add(7).wrapping_add_signed(disp), before);
    }
    // Patched once, the image is no longer the stock one: refused.
    assert!(prepare_scene_pool(&mut image, units).is_err());
}

/// With the retail executable (as above): a section is added after the
/// image's last one, at the image's size rounded up to the section
/// alignment, and the next one after it.
#[test]
fn adds_sections_after_the_last() {
    let Some(bytes) = retail() else { return };
    let mut image = victory_loader::prepare(&bytes).unwrap();
    let before = image.info.size_of_image;
    let rva = add_section(&mut image, b".victest", 0x2345).unwrap();
    assert_eq!(rva, before);
    assert_eq!(image.info.size_of_image, before + 0x3000);
    // The next one goes after it.
    assert_eq!(add_section(&mut image, b".victwo\0", 1).unwrap(), before + 0x3000);
}

#[test]
fn rt_heap_clamps_values_past_32bit_allocator_limit() {
    // Stock Series X floor is 2199 MiB; values below or equal are ignored.
    assert_eq!(parse_rt_heap_mb("2199", false), None);
    // Valid value below 4 GiB passes through unchanged.
    assert_eq!(parse_rt_heap_mb("3840", false), Some((3840 << 20, None)));
    // Values >= 4096 MiB (e.g. legacy 6000 / 8000 MiB) clamp cleanly to 3840 MiB
    // so `xmem_extheap_ctor` never truncates modulo 4 GiB.
    assert_eq!(
        parse_rt_heap_mb("6000", false),
        Some((SAFE_MAX_RT_HEAP_BYTES, Some(6000)))
    );
    assert_eq!(
        parse_rt_heap_mb("8000", false),
        Some((SAFE_MAX_RT_HEAP_BYTES, Some(8000)))
    );
    // Series S has a lower stock floor (1277 MiB).
    assert_eq!(parse_rt_heap_mb("1277", true), None);
    assert_eq!(parse_rt_heap_mb("2048", true), Some((2048 << 20, None)));
}
