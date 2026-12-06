use super::*;

/// `XDisplayHdrModeInfo` as the GDK 2610 header lays it out; the result
/// is SDR and the info is written.
#[test]
fn hdr_info_is_written_for_sdr() {
    assert_layout!(HdrModeInfo, 12, {
        min_tone_map_luminance: 0,
        max_tone_map_luminance: 4,
        max_full_frame_tone_map_luminance: 8,
    });
    let mut info = HdrModeInfo {
        min_tone_map_luminance: f32::NAN,
        max_tone_map_luminance: f32::NAN,
        max_full_frame_tone_map_luminance: f32::NAN,
    };
    assert_eq!(try_enable_hdr(&HDR_OBJECT, 0, &mut info), 2, "disabled");
    assert_eq!(info.min_tone_map_luminance, 0.0);
    assert_eq!(info.max_tone_map_luminance, 100.0);
    assert_eq!(info.max_full_frame_tone_map_luminance, 100.0);
    assert_eq!(try_enable_hdr(&HDR_OBJECT, 1, std::ptr::null_mut()), 2, "no info asked for");
}
