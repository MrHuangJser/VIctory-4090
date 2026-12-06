use super::*;

#[test]
fn console_compiled_samplers_decode() {
    // Words the console compiler wrote for static samplers of known
    // descriptions.
    let point = StaticSampler::from_words([0x3088, 0x0054_0100, 0x1400_0080, 0x8000_0000]);
    assert_eq!(
        point,
        StaticSampler {
            filter: 0,
            address: [1, 2, 3],
            mip_lod_bias: 0.5,
            max_anisotropy: 1,
            comparison: 4,
            border: 2,
            min_lod: 1.0,
            max_lod: 5.25,
        }
    );
    let aniso = StaticSampler::from_words([0x369E, 0x00FF_F000, 0x18F0_3E00, 0x8000_0000]);
    assert_eq!(
        (aniso.filter, aniso.address, aniso.max_anisotropy),
        (0x55, [4, 5, 3], 8)
    );
    assert_eq!((aniso.mip_lod_bias, aniso.max_lod), (-2.0, 4095.0 / 256.0));
    let compare = StaticSampler::from_words([0x3006, 0x00FF_F000, 0x1450_0000, 0x4000_0000]);
    assert_eq!(
        (compare.filter, compare.address, compare.border),
        (0x14, [4, 1, 1], 1)
    );
    let minimum =
        StaticSampler::from_words([0x2000_3003, 0x00FF_F000, 0x1850_0000, 0x8000_0000]);
    assert_eq!((minimum.filter, minimum.address[0]), (0x115, 5));
    let mag_mip = StaticSampler::from_words([0x3002, 0, 0x1810_0000, 0x8000_0000]);
    assert_eq!((mag_mip.filter, mag_mip.max_lod), (0x05, 0.0));
    let max_aniso =
        StaticSampler::from_words([0x4000_3800, 0x00FF_F000, 0x18F0_0F00, 0x8000_0000]);
    assert_eq!(
        (
            max_aniso.filter,
            max_aniso.max_anisotropy,
            max_aniso.mip_lod_bias
        ),
        (0x1D5, 16, 15.0)
    );
}

#[test]
fn anisotropic_samplers_preserve_mip_point_filtering() {
    for (reduction, base) in [(0u32, 0x54u32), (1, 0x154), (2, 0x1D4)] {
        let w0 = reduction << 29;
        for mip in [0u32, 1] {
            let w2 = (mip << 26) | 0x00F0_0000; // mag = 3, min = 3
            let s = StaticSampler::from_words([w0, 0x00FF_F000, w2, 0]);
            assert_eq!(s.filter, base, "reduction={reduction} mip={mip}");
        }
        let w2 = (2 << 26) | 0x00F0_0000; // mip = 2 (linear)
        let s = StaticSampler::from_words([w0, 0x00FF_F000, w2, 0]);
        assert_eq!(s.filter, base | 1, "reduction={reduction} mip=2");
    }
    // Mixed anisotropic mag (2) with linear min (1) and point mip (1).
    let mixed = StaticSampler::from_words([0, 0, (1 << 26) | (1 << 22) | (2 << 20), 0]);
    assert_eq!(mixed.filter, 0x54);
}

#[test]
fn host_filter_falls_back_without_changing_reduction_or_lod() {
    for (filter, fallback) in [(0x54, 0x55), (0xD4, 0xD5), (0x154, 0x155), (0x1D4, 0x1D5)] {
        for mip in [0u32, 1] {
            let s = StaticSampler {
                filter,
                ..StaticSampler::from_words([0, 0x0054_0100, (mip << 26) | 0x00F0_0000, 0])
            };
            assert_eq!(s.filter_for_host(false), fallback);
            assert_eq!(s.filter_for_host(true), filter);
            assert_eq!(
                (s.min_lod, s.max_lod),
                if mip == 0 { (0.0, 0.0) } else { (1.0, 5.25) }
            );
        }
    }
}

#[test]
fn host_filter_keeps_other_filters_unchanged() {
    for reduction in [0, 0x80, 0x100, 0x180] {
        for base in [0, 1, 4, 5, 0x10, 0x11, 0x14, 0x15, 0x55] {
            let s = StaticSampler {
                filter: base | reduction,
                ..StaticSampler::from_words([0; 4])
            };
            assert_eq!(s.filter_for_host(false), s.filter);
            assert_eq!(s.filter_for_host(true), s.filter);
        }
    }
}
