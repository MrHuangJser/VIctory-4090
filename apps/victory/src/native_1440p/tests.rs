use super::*;

/// With the retail executable named by `VICTORY_DISPLAY_PROFILE_TEST_IMAGE`
/// (not part of the repository): the four fields hold what a 1440p
/// output needs, for both scene sizes; without it, nothing is checked.
#[test]
fn the_output_follows_the_monitor_shape() {
    assert_eq!(for_monitor((1920, 1080)), (2560, 1440));
    assert_eq!(for_monitor((3840, 2160)), (2560, 1440));
    assert_eq!(for_monitor((3440, 1440)), (3440, 1440));
    assert_eq!(for_monitor((5120, 1440)), (5120, 1440));
    assert_eq!(for_monitor((5120, 2160)), (3408, 1440));
    assert_eq!(for_monitor((3840, 1820)), (3032, 1440));
    assert_eq!(for_monitor((0, 0)), (2560, 1440));
    // Below 1440 lines or taller than 16:9: 2560x1440, which starts.
    assert_eq!(for_monitor((2560, 1080)), (2560, 1440));
    assert_eq!(for_monitor((3840, 1080)), (2560, 1440));
    assert_eq!(for_monitor((4096, 1152)), (2560, 1440));
    assert_eq!(for_monitor((2752, 1152)), (2560, 1440));
    assert_eq!(for_monitor((1920, 1200)), (2560, 1440));
    assert_eq!(for_monitor((2560, 1600)), (2560, 1440));
    assert_eq!(for_monitor((3840, 2400)), (2560, 1440));
}

#[test]
fn patches_the_retail_image_for_1440p() {
    let Some(path) = std::env::var_os("VICTORY_DISPLAY_PROFILE_TEST_IMAGE") else {
        return;
    };
    let bytes = std::fs::read(path).unwrap();
    for (render_1080p, scene) in [(false, (2560, 1440)), (true, (1920, 1080))] {
        let mut image = victory_loader::prepare(&bytes).unwrap();
        assert_eq!(prepare(&mut image, render_1080p).unwrap(), scene);
        assert!(same(&field::<16>(&mut image, SDR_MODE).unwrap()[..], STOCK_SDR_MODE));
        let scale = f32::from_le_bytes(*field::<4>(&mut image, TEMPORAL_SCALE).unwrap());
        assert_eq!((width() as f32 * scale) as u32, scene.0);
        // The UI pool holds two legacy surfaces and two 1440p targets.
        assert_eq!(*field::<5>(&mut image, UI_POOL).unwrap(), [0xb9, 0x00, 0x00, 0xe0, 0x05]);
        // The settings copy jumps to the cave, whose jump comes back
        // right after the patched site.
        assert_eq!(*field::<SETTINGS_COPY_LEN>(&mut image, SETTINGS_COPY).unwrap(), settings_copy_bytes().unwrap());
        let code = settings_cave_bytes().unwrap();
        let cave = *field::<SETTINGS_CAVE_LEN>(&mut image, SETTINGS_CAVE).unwrap();
        assert_eq!(cave[..code.len()], code[..]);
        let back = i32::from_le_bytes(code[code.len() - 4..].try_into().unwrap());
        assert_eq!((SETTINGS_CAVE + code.len() as u32).wrapping_add_signed(back), SETTINGS_COPY + SETTINGS_COPY_LEN as u32);
        // Patched once, the image is no longer the stock one: refused.
        assert!(prepare(&mut image, render_1080p).is_err());
    }
}

/// With the retail executable (as above): renderer 6 every time, and a
/// second patch refused (the bytes are no longer the stock ones).
#[test]
fn patches_the_renderer_to_its_temporal_pass() {
    let Some(path) = std::env::var_os("VICTORY_DISPLAY_PROFILE_TEST_IMAGE") else {
        return;
    };
    let bytes = std::fs::read(path).unwrap();
    let mut image = victory_loader::prepare(&bytes).unwrap();
    prepare_temporal(&mut image).unwrap();
    assert_eq!(*field::<8>(&mut image, RENDERER_SELECTION).unwrap(), [0xb8, 6, 0, 0, 0, 0x90, 0x90, 0x90]);
    assert!(prepare_temporal(&mut image).is_err());
}

/// With the retail executable (as above): the upscaler path at each
/// scale, alone (4K output) and after the 1440p patch; the scaled
/// branch then loads the mode's scale and the noted mode is its
/// FidelityFX mode.
#[test]
fn patches_the_upscaler_path() {
    let Some(path) = std::env::var_os("VICTORY_DISPLAY_PROFILE_TEST_IMAGE") else {
        return;
    };
    let bytes = std::fs::read(path).unwrap();
    for native in [false, true] {
        for mode in [Mode::Dlaa, Mode::Quality, Mode::Balanced, Mode::Performance, Mode::UltraPerformance] {
            let mut image = victory_loader::prepare(&bytes).unwrap();
            if native {
                prepare(&mut image, false).unwrap();
            }
            prepare_upscaler(&mut image, mode).unwrap();
            assert_eq!(*field::<8>(&mut image, RENDERER_SELECTION).unwrap(), [0xb8, 7, 0, 0, 0, 0x90, 0x90, 0x90]);
            let sizing = *field::<14>(&mut image, UPSCALER_SIZING).unwrap();
            assert_eq!(sizing[1], mode.ffx_mode());
            assert_eq!(sizing[12..], [0xeb, 0x0a]);
            // The jump lands on the scaled load.
            assert_eq!(UPSCALER_SIZING + 14 + 0x0a, SCALED_LOAD);
            let disp = i32::from_le_bytes(*field::<4>(&mut image, SCALED_LOAD + 4).unwrap());
            let loaded = (SCALED_LOAD + 8).wrapping_add_signed(disp);
            assert_eq!(f32::from_le_bytes(*field::<4>(&mut image, loaded).unwrap()), mode.scale());
            assert_eq!(f32::from_le_bytes(*field::<4>(&mut image, TEMPORAL_SCALE).unwrap()), mode.scale());
            // The shared constant stays as it was.
            assert_eq!(*field::<4>(&mut image, UPSCALER_SCALE).unwrap(), (2.0f32 / 3.0).to_le_bytes());
            // Patched once, refused.
            assert!(prepare_upscaler(&mut image, mode).is_err());
        }
    }
}

/// With the retail executable (as above): the full-size scene changes
/// the temporal scene scale alone, and is refused once it is set.
#[test]
fn patches_the_native_scene() {
    let Some(path) = std::env::var_os("VICTORY_DISPLAY_PROFILE_TEST_IMAGE") else {
        return;
    };
    let bytes = std::fs::read(path).unwrap();
    let mut image = victory_loader::prepare(&bytes).unwrap();
    let stock = image.bytes.clone();
    prepare_native_scene(&mut image).unwrap();
    assert_eq!(f32::from_le_bytes(*field::<4>(&mut image, TEMPORAL_SCALE).unwrap()), 1.0);
    let changed = stock.iter().zip(&image.bytes).filter(|(a, b)| a != b).count();
    assert!((1..=4).contains(&changed));
    assert!(prepare_native_scene(&mut image).is_err());
}
