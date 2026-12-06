use super::*;

#[test]
fn parts_by_name() {
    assert_eq!(part(b"..ps_mirror_volumetric_sky_c35156a8_Wrapped.."), Some(Part::Sky));
    assert_eq!(part(b"..ps_generate_material_mask_e3b05401_Wrapped.."), Some(Part::Mask));
    // the other mirror programs are none of ours
    assert_eq!(part(b"..ps_mirror_volumetric_scattering_transmittance_c35156a8.."), None);
    assert_eq!(part(b"..ps_mirror_taa_default.."), None);
    assert_eq!(part(b"..PS_MIRROR_PBR_MATERIAL_STANDARD.."), None);
}

/// Both programs of the pass compile (the root signature is in each).
#[test]
fn the_pass_builds() {
    crate::host::compile(SOURCE, s!("corner"), s!("vs_5_1")).unwrap();
    crate::host::compile(SOURCE, s!("light"), s!("ps_5_1")).unwrap();
}

#[test]
fn levels() {
    assert_eq!(parse(None), 1.0);
    assert_eq!(parse(Some("")), 1.0);
    assert_eq!(parse(Some("0")), 0.0);
    assert_eq!(parse(Some(" 2.5 ")), 2.5);
    assert_eq!(parse(Some("-1")), 1.0);
    assert_eq!(parse(Some("x")), 1.0);
    assert_eq!(parse(Some("100")), 16.0);
}
