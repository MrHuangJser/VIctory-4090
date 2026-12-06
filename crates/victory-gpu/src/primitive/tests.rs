use super::*;

/// A rectangle of float2 positions and RGBA8 colors, given as top
/// left, bottom left, bottom right: the fourth corner completes the
/// parallelogram at the top right.
#[test]
fn rectangles_get_their_fourth_corner() {
    let vertex = |x: f32, y: f32, r: u8| {
        let mut v = Vec::new();
        v.extend(x.to_le_bytes());
        v.extend(y.to_le_bytes());
        v.extend([r, 0, 0, 255]);
        v
    };
    let src: Vec<u8> = [
        vertex(-1.0, 1.0, 0),
        vertex(-1.0, -1.0, 100),
        vertex(1.0, -1.0, 150),
    ]
    .concat();
    let mut dst = vec![0u8; 6 * 12];
    expand_rects(&src, &mut dst, 12, &[(0, 16), (8, 28)]);
    assert_eq!(dst[..36], src[..]);
    assert_eq!(dst[36..48], src[..12]);
    assert_eq!(dst[48..60], src[24..36]);
    assert_eq!(dst[60..], vertex(1.0, 1.0, 50)[..]);
    assert_eq!(f32_to_half(1.5), 0x3e00);
    assert_eq!(half_to_f32(0x3e00), 1.5);
    assert_eq!(half_to_f32(0xc000), -2.0);
}

#[test]
fn fourth_corner_extrapolates_packed_unorm_channels() {
    let pack = |r: u32, g: u32, b: u32, a: u32| r | (g << 10) | (b << 20) | (a << 30);
    let src: Vec<u8> = [
        pack(100, 800, 300, 2),
        pack(800, 100, 150, 0),
        pack(200, 700, 400, 3),
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    let mut dst = [0; 24];
    expand_rects(&src, &mut dst, 4, &[(0, 24)]);
    // Lower and upper saturation, an interior 10-bit sum, and 2-bit alpha.
    assert_eq!(dst[20..], pack(0, 1023, 550, 3).to_le_bytes());

    // A field spanning two vertices must not borrow bytes from its neighbour.
    expand_rects(&src, &mut dst, 4, &[(1, 24)]);
    assert_eq!(dst[20..], src[..4]);
}

/// A rounding that carries out of the mantissa raises the exponent
/// (the carry used to be or-ed into an odd exponent, halving the value).
#[test]
fn halves_round_up_into_the_next_power_of_two() {
    assert_eq!(f32_to_half(2.0 - 2f32.powi(-12)), 0x4000);
    assert_eq!(f32_to_half(0.5 - 2f32.powi(-13)), 0x3800);
    assert_eq!(f32_to_half(65520.0), 0x7c00, "past the largest half");
    // An R16_FLOAT element at 1.0, 2^-12 and 1.0: the fourth corner is
    // 2 - 2^-12, which rounds to 2.0.
    let src: Vec<u8> = [0x3c00_u16, 0x0c00, 0x3c00]
        .iter()
        .flat_map(|h| h.to_le_bytes())
        .collect();
    let mut dst = vec![0u8; 6 * 2];
    expand_rects(&src, &mut dst, 2, &[(0, 54)]);
    assert_eq!(dst[10..], 0x4000_u16.to_le_bytes());
}

/// An element that reaches past the stride (float4 at 4 in 8-byte
/// vertices, RGBA8 at the stride itself): the components inside get
/// the fourth corner, the rest keep the first vertex's bytes. The old
/// code indexed past the vertex and panicked.
#[test]
fn elements_past_the_stride_are_left_alone() {
    let vertex = |x: f32, y: f32| [x.to_le_bytes(), y.to_le_bytes()].concat();
    let src = [vertex(0.0, 2.0), vertex(1.0, 3.0), vertex(5.0, 7.0)].concat();
    let mut dst = vec![0u8; 6 * 8];
    expand_rects(&src, &mut dst, 8, &[(0, 16), (4, 2), (8, 28)]);
    assert_eq!(dst[..40], [&src[..], &src[..8], &src[16..]].concat()[..]);
    assert_eq!(dst[40..], vertex(4.0, 6.0)[..]);
}

#[test]
fn normalized_attributes_are_interpolated_in_their_own_range() {
    let vertex = |rg: [u8; 2], u16_value: u16, u8_value: u8, snorm8: i8, snorm16: i16| {
        [
            &rg[..],
            &u16_value.to_le_bytes(),
            &[u8_value, snorm8 as u8],
            &snorm16.to_le_bytes(),
        ]
        .concat()
    };
    let src = [
        vertex([3, 250], 1000, 10, i8::MIN, -23000),
        vertex([8, 200], 500, 3, -120, -18000),
        vertex([20, 253], 10000, 100, -120, -32000),
    ]
    .concat();
    let mut dst = [0; 6 * 8];
    expand_rects(
        &src,
        &mut dst,
        8,
        &[(0, 49), (2, 56), (4, 61), (5, 63), (6, 58)],
    );
    assert_eq!(dst[40..], vertex([15, 255], 10500, 107, -127, -32767));
}

/// `half_to_f32` reads subnormals, so an f16 rectangle output must be
/// able to write them back instead of flushing every one to zero.
#[test]
fn half_subnormals_convert_in_both_directions() {
    assert_eq!(f32_to_half(2f32.powi(-24)), 0x0001);
    assert_eq!(f32_to_half(-2f32.powi(-24)), 0x8001);
    assert_eq!(f32_to_half(2f32.powi(-23)), 0x0002);
    assert_eq!(f32_to_half(1023.0 * 2f32.powi(-24)), 0x03ff);
    // Ties go to an even mantissa: 0/1 and 1/2.
    assert_eq!(f32_to_half(2f32.powi(-25)), 0x0000);
    assert_eq!(f32_to_half(3.0 * 2f32.powi(-25)), 0x0002);
    // Below half the smallest subnormal, and normal values, are unchanged.
    assert_eq!(f32_to_half(2f32.powi(-26)), 0x0000);
    assert_eq!(f32_to_half(1.5), 0x3e00);
    assert_eq!(half_to_f32(0x0001), 2f32.powi(-24));
}

#[test]
fn half_conversion_preserves_all_finite_encodings_and_special_classes() {
    for h in 0..=u16::MAX {
        let back = f32_to_half(half_to_f32(h));
        if h & 0x7c00 == 0x7c00 && h & 0x03ff != 0 {
            assert_eq!(back & 0x8000, h & 0x8000, "{h:#06x}");
            assert_eq!(back & 0x7c00, 0x7c00);
            assert_ne!(back & 0x03ff, 0, "NaN became infinity");
        } else {
            assert_eq!(back, h, "{h:#06x}");
        }
    }
    for bits in [0x7f80_0001, 0xff80_0001, 0x7fc0_0000, 0xffc0_0000] {
        assert!(half_to_f32(f32_to_half(f32::from_bits(bits))).is_nan());
    }
}

#[test]
fn half_normal_midpoints_round_to_nearest_even() {
    // Every adjacent positive finite half pair, including the
    // subnormal/normal boundary. Midpoints are exact f32 values.
    for lower in 0u16..0x7bff {
        let upper = lower + 1;
        let midpoint = (half_to_f32(lower) + half_to_f32(upper)) * 0.5;
        let expected = if lower & 1 == 0 { lower } else { upper };
        assert_eq!(f32_to_half(midpoint), expected, "{lower:#06x}");
        assert_eq!(f32_to_half(-midpoint), expected | 0x8000);
    }
    assert_eq!(f32_to_half(65520.0), 0x7c00);
    assert_eq!(f32_to_half(-65520.0), 0xfc00);
}

#[test]
fn zero_or_overflowing_stride_is_ignored_without_panicking() {
    let mut dst = [0xAAu8; 16];
    expand_rects(&[1, 2, 3], &mut dst, 0, &[(0, 16)]);
    assert_eq!(dst, [0xAAu8; 16]);
    expand_rects(&[1, 2, 3], &mut dst, usize::MAX / 2, &[(0, 16)]);
    assert_eq!(dst, [0xAAu8; 16]);
}

#[test]
fn unorm16_unorm8_clamping_and_unknown_formats_expand_correctly() {
    // Vertex layout (12 bytes):
    //   0..4: R16G16_UNORM (format 35)
    //   4..8: R8G8B8A8_UNORM (format 28) — tests clamping below 0 and above 1
    //   8..12: unknown format (999) — must keep v0's bytes verbatim
    let v = |u0: u16, u1: u16, c: [u8; 4], raw: [u8; 4]| {
        let mut b = Vec::with_capacity(12);
        b.extend(u0.to_le_bytes());
        b.extend(u1.to_le_bytes());
        b.extend(c);
        b.extend(raw);
        b
    };
    let src = [
        v(
            10_000,
            50_000,
            [10, 200, 100, 255],
            [0xDE, 0xAD, 0xBE, 0xEF],
        ),
        v(20_000, 10_000, [100, 50, 100, 255], [1, 2, 3, 4]),
        v(30_000, 20_000, [20, 200, 100, 255], [5, 6, 7, 8]),
    ]
    .concat();
    let mut dst = vec![0u8; 6 * 12];
    expand_rects(&src, &mut dst, 12, &[(0, 35), (4, 28), (8, 999)]);
    let fourth = &dst[60..72];
    // u0: 10000 + 30000 - 20000 = 20000; u1: 50000 + 20000 - 10000 = 60000
    assert_eq!(u16::from_le_bytes([fourth[0], fourth[1]]), 20_000);
    assert_eq!(u16::from_le_bytes([fourth[2], fourth[3]]), 60_000);
    // c0: 10 + 20 - 100 -> clamped to 0; c1: 200 + 200 - 50 -> clamped to 255
    assert_eq!(&fourth[4..8], &[0, 255, 100, 255]);
    // Unknown format keeps v0 bytes
    assert_eq!(&fourth[8..12], &[0xDE, 0xAD, 0xBE, 0xEF]);
}

#[test]
fn multiple_rectangles_and_f32_f16_vector_formats_expand_in_sequence() {
    // Two rectangles of R32G32B32_FLOAT (format 6, 12 bytes) + R16G16_FLOAT (format 34, 4 bytes) = 16 bytes
    let v = |p: [f32; 3], uv: [f32; 2]| {
        let mut b = Vec::with_capacity(16);
        for x in p {
            b.extend(x.to_le_bytes());
        }
        for x in uv {
            b.extend(f32_to_half(x).to_le_bytes());
        }
        b
    };
    let src = [
        // Rect 0
        v([0.0, 1.0, 0.5], [0.0, 0.0]),
        v([0.0, 0.0, 0.5], [0.0, 1.0]),
        v([2.0, 0.0, 0.5], [1.0, 1.0]),
        // Rect 1
        v([10.0, 20.0, 1.0], [0.25, 0.5]),
        v([10.0, 10.0, 1.0], [0.25, 1.0]),
        v([14.0, 10.0, 1.0], [0.75, 1.0]),
    ]
    .concat();
    let mut dst = vec![0u8; 12 * 16];
    expand_rects(&src, &mut dst, 16, &[(0, 6), (12, 34)]);
    assert_eq!(&dst[5 * 16..6 * 16], &v([2.0, 1.0, 0.5], [1.0, 0.0])[..]);
    assert_eq!(
        &dst[11 * 16..12 * 16],
        &v([14.0, 20.0, 1.0], [0.75, 0.5])[..]
    );
}
