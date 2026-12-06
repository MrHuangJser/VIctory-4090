use super::*;

/// Every XOR mode, on both consoles: elements tiled by `tile` sit where
/// `offset` says, and `detile` gives the rows back, for arrays, thick
/// and thin 3D textures, mip tails, and 1- to 16-byte elements.
#[test]
fn xor_modes_tile_where_offset_points() {
    let cases = [
        (Dimension::Tex2d, 300u32, 200u32, 3u32, 0u32, 4u32, Swizzle::SW_64KB_R_X),
        (Dimension::Tex2d, 70, 50, 2, 0, 16, Swizzle::SW_4KB_D_X),
        (Dimension::Tex2d, 129, 65, 1, 0, 2, Swizzle::SW_64KB_Z_X),
        (Dimension::Tex2d, 40, 300, 5, 3, 8, Swizzle::SW_64KB_S_X),
        (Dimension::Tex2d, 96, 96, 1, 0, 1, Swizzle::SW_64KB_D_X),
        (Dimension::Tex2d, 64, 64, 2, 0, 4, Swizzle::SW_64KB_S_T),
        (Dimension::Tex2d, 64, 64, 1, 0, 4, Swizzle::SW_64KB_D_T),
        (Dimension::Tex2d, 33, 17, 4, 0, 4, Swizzle::SW_4KB_S_X),
        (Dimension::Tex3d, 64, 32, 16, 0, 8, Swizzle::SW_64KB_S_X),
        (Dimension::Tex3d, 20, 20, 20, 0, 4, Swizzle::SW_4KB_S_X),
        (Dimension::Tex3d, 32, 32, 8, 0, 4, Swizzle::SW_64KB_D_X),
        (Dimension::Tex3d, 50, 30, 6, 0, 4, Swizzle::SW_64KB_R_X),
        (Dimension::Tex3d, 40, 24, 12, 0, 2, Swizzle::SW_64KB_S_T),
    ];
    for config in [PipeConfig::Pipes8Packers4, PipeConfig::Pipes32Packers8] {
        for (dimension, width, height, depth, mips, bytes, swizzle) in cases {
            let mips = match mips {
                0 => {
                    let deep = if dimension == Dimension::Tex3d { depth } else { 1 };
                    32 - width.max(height).max(deep).leading_zeros()
                }
                n => n,
            };
            let desc = Desc {
                dimension,
                width,
                height,
                depth,
                mips,
                element_bytes: bytes,
                block: 1,
                samples: 1,
                swizzle,
            };
            let mut layout = Layout::new(&desc).unwrap();
            assert!(!layout.addressable());
            layout.configure_xor(config);
            assert!(layout.addressable(), "{desc:?}");
            let n = bytes as usize;
            let mut tiled = vec![0u8; layout.size as usize];
            let slices = if dimension == Dimension::Tex3d { 1 } else { depth };
            let value = |mip: u32, x: u32, y: u32, z: u32| {
                let i = u64::from(mip) << 48
                    | u64::from(z) << 32
                    | u64::from(y) << 16
                    | u64::from(x);
                let mut v = [0u8; 16];
                v[..8].copy_from_slice(&i.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_le_bytes());
                v[8..].copy_from_slice(&(!i).wrapping_mul(0xc2b2_ae3d_27d4_eb4f).to_le_bytes());
                v
            };
            for mip in 0..mips {
                let m = layout.mips[mip as usize];
                let (row, rows) = (m.width as usize * n, m.height as usize);
                for slice in 0..slices {
                    let mut linear = vec![0u8; row * rows * m.depth as usize];
                    for z in 0..m.depth {
                        for y in 0..m.height {
                            for x in 0..m.width {
                                let at =
                                    (z as usize * rows + y as usize) * row + x as usize * n;
                                let v = value(mip, x, y, slice + z);
                                linear[at..at + n].copy_from_slice(&v[..n]);
                            }
                        }
                    }
                    layout.tile(&mut tiled, mip, slice, &linear, row, row * rows).unwrap();
                    let mut back = vec![0u8; linear.len()];
                    layout.detile(&tiled, mip, slice, &mut back, row, row * rows).unwrap();
                    assert_eq!(back, linear, "{desc:?} mip {mip} slice {slice}");
                }
            }
            for mip in 0..mips {
                let m = &layout.mips[mip as usize];
                let zs = if dimension == Dimension::Tex3d { m.depth } else { depth };
                for z in 0..zs {
                    for y in 0..m.height {
                        for x in 0..m.width {
                            let at = layout.offset(mip, x, y, z).unwrap() as usize;
                            assert_eq!(
                                tiled[at..at + n],
                                value(mip, x, y, z)[..n],
                                "{config:?} {desc:?} mip {mip} ({x}, {y}, {z})"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn render_xor_water_matches_both_consoles_with_padded_rows() {
    // Golden FNV-1a digests of every tiled byte from XCL 85e3826's
    // independent GFX10 tiler. Each texel stores its own linear index.
    let desc = Desc { dimension: Dimension::Tex2d, width: 256, height: 256,
        depth: 1, mips: 1, element_bytes: 4, block: 1, samples: 1,
        swizzle: Swizzle::SW_64KB_R_X };
    let pitch = 1040;
    let mut linear = vec![0xfe; 255 * pitch + 1024];
    for y in 0..256usize {
        for x in 0..256usize {
            let at = y * pitch + 4 * x;
            linear[at..at + 4].copy_from_slice(&((y * 256 + x) as u32).to_le_bytes());
        }
    }
    for (cfg, expected) in [(PipeConfig::Pipes8Packers4, 0xc0e94c4e1b16af25),
        (PipeConfig::Pipes32Packers8, 0x49527ce701b6e325)] {
        let mut layout = Layout::new(&desc).unwrap();
        assert!(!layout.addressable());
        layout.configure_xor(cfg);
        let mut tiled = vec![0xbc; layout.size as usize];
        layout.tile(&mut tiled, 0, 0, &linear, pitch, 256 * pitch).unwrap();
        let digest = tiled.iter().fold(0xcbf29ce484222325u64, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
        });
        assert_eq!(digest, expected);
        for y in 0..256u32 {
            for x in 0..256u32 {
                let at = layout.offset(0, x, y, 0).unwrap() as usize;
                assert_eq!(&tiled[at..at + 4], &(y * 256 + x).to_le_bytes());
            }
        }
        let mut round_trip = vec![0xfe; linear.len()];
        layout.detile(&tiled, 0, 0, &mut round_trip, pitch, 256 * pitch).unwrap();
        assert_eq!(round_trip, linear);
    }
}

#[test]
fn layout_fields_name_their_modes() {
    let s = |d, l, f| layout_swizzle(d, l, f);
    assert_eq!(s(Dimension::Tex2d, 0, 0), Some(Swizzle::SW_4KB_S));
    assert_eq!(s(Dimension::Tex2d, 0, ALLOW_RENDER_TARGET), Some(Swizzle::SW_64KB_R_X));
    assert_eq!(s(Dimension::Tex2d, 0, ALLOW_DEPTH_STENCIL), Some(Swizzle::SW_64KB_Z_X));
    assert_eq!(s(Dimension::Tex1d, 0, 0), Some(Swizzle::LINEAR));
    assert_eq!(s(Dimension::Tex2d, 1, 0), Some(Swizzle::LINEAR));
    for layout in [LAYOUT_64KB_UNDEFINED, LAYOUT_64KB_STANDARD] {
        assert_eq!(s(Dimension::Tex2d, layout, 0), Some(Swizzle::SW_64KB_S));
        assert_eq!(s(Dimension::Tex3d, layout, ALLOW_RENDER_TARGET), Some(Swizzle::SW_64KB_S));
        assert_eq!(s(Dimension::Tex2d, layout, ALLOW_DEPTH_STENCIL), None);
        assert_eq!(s(Dimension::Tex1d, layout, 0), None);
    }
    assert_eq!(s(Dimension::Tex2d, 0x11a, 0), Some(Swizzle::SW_64KB_D_X));
    assert_eq!(s(Dimension::Tex2d, 4, 0), None);
}

/// Every byte of every element maps back to that element, in layouts of
/// each kind; what no element covers (padding) maps to nothing. Tail
/// elements are all looked at where the tail block is small (4 KiB).
#[test]
fn coordinates_invert_offsets() {
    let three_d = |w, h, d, mips, bpe, swizzle| Desc { dimension: Dimension::Tex3d, depth: d, ..desc(w, h, mips, bpe, swizzle) };
    let layouts = [
        (desc(64, 48, 4, 4, Swizzle::LINEAR), true),
        (desc(128, 128, 8, 4, Swizzle::SW_4KB_S), true),
        (desc(100, 60, 7, 8, Swizzle::SW_4KB_D), true),
        (Desc { depth: 3, ..desc(64, 64, 7, 4, Swizzle::SW_4KB_S) }, true),
        (desc(256, 256, 9, 2, Swizzle::SW_64KB_S), false),
        (three_d(32, 32, 16, 6, 4, Swizzle::SW_64KB_S), false),
        (three_d(16, 16, 8, 1, 4, Swizzle::LINEAR), true),
    ];
    for (d, whole_tail) in layouts {
        let l = Layout::new(&d).unwrap();
        let bpe = d.element_bytes;
        let mut covered = std::collections::HashSet::new();
        for (mip, m) in l.mips.iter().enumerate() {
            let mip = mip as u32;
            let depth = if d.dimension == Dimension::Tex3d { m.depth } else { d.depth };
            if m.tail.is_some() && !whole_tail {
                // One element of each tail mip.
                let at = l.offset(mip, 0, 0, 0).unwrap();
                assert_eq!(l.coordinate(at), Some((mip, 0, 0, 0)), "{d:?} tail mip {mip}");
                continue;
            }
            for z in 0..depth {
                for y in 0..m.height {
                    for x in 0..m.width {
                        let at = l.offset(mip, x, y, z).unwrap();
                        for byte in [at, at + u64::from(bpe) - 1] {
                            assert_eq!(l.coordinate(byte), Some((mip, x, y, z)), "{d:?} byte {byte}");
                        }
                        covered.insert(at / u64::from(bpe));
                    }
                }
            }
        }
        if whole_tail {
            for element in 0..l.size / u64::from(bpe) {
                let found = l.coordinate(element * u64::from(bpe));
                assert_eq!(found.is_some(), covered.contains(&element), "{d:?} element {element}: {found:?}");
            }
        }
        assert_eq!(l.coordinate(l.size), None);
    }
    // Not addressable: an XOR mode.
    let xor = Layout::new(&desc(256, 256, 1, 4, Swizzle::SW_64KB_R_X)).unwrap();
    assert_eq!(xor.coordinate(0), None);
}

fn desc(w: u32, h: u32, mips: u32, bpe: u32, swizzle: Swizzle) -> Desc {
    Desc {
        dimension: Dimension::Tex2d,
        width: w,
        height: h,
        depth: 1,
        mips,
        element_bytes: bpe,
        block: 1,
        samples: 1,
        swizzle,
    }
}

#[test]
fn linear_mips_keep_smallest_first_offsets() {
    let l = Layout::new(&desc(257, 3, 5, 4, Swizzle::LINEAR)).unwrap();
    let footprints: Vec<_> = l.mips.iter().map(|m| (m.pitch, m.rows, m.offset)).collect();
    assert_eq!(
        footprints,
        [
            (320, 3, 2560),
            (192, 2, 1024),
            (128, 1, 512),
            (64, 1, 256),
            (64, 1, 0)
        ]
    );
    assert_eq!((l.first_tail_mip, l.size, l.alignment), (5, 6400, 256));
}

#[test]
fn tiled_standard_mips_fill_the_validated_limit() {
    // Microtiles have no mip tail, so all sixteen scratch slots are used.
    let d = desc(MAX_EXTENT, 1, MAX_MIPS, 4, Swizzle::SW_256B_S);
    let l = Layout::new(&d).unwrap();
    let offsets: Vec<_> = l.mips.iter().map(|m| m.offset).collect();
    assert_eq!(
        offsets,
        [
            525_056, 262_912, 131_840, 66_304, 33_536, 17_152, 8_960, 4_864, 2_816, 1_792,
            1_280, 1_024, 768, 512, 256, 0,
        ]
    );
    assert_eq!(
        (l.first_tail_mip, l.size, l.alignment),
        (MAX_MIPS, 1_049_344, 256)
    );
    for mips in [0, MAX_MIPS + 1] {
        assert_eq!(Layout::new(&Desc { mips, ..d }), Err(Error::Invalid));
    }
}

#[test]
fn tiled_tail_only_mips_keep_their_offsets() {
    let l = Layout::new(&desc(4, 4, 2, 4, Swizzle::SW_64KB_S)).unwrap();
    let offsets: Vec<_> = l
        .mips
        .iter()
        .map(|m| (m.offset, m.tail.unwrap().offset))
        .collect();
    assert_eq!(offsets, [(0, 32768), (0, 16384)]);
    assert_eq!((l.first_tail_mip, l.size, l.alignment), (0, 65536, 65536));
}

const RGBA8_TEXTURE: TextureDesc = TextureDesc {
    dimension: Dimension::Tex2d,
    width: 4,
    height: 4,
    depth_or_array: 1,
    mips: 1,
    format: 28, // R8G8B8A8_UNORM
    samples: 1,
    swizzle: Swizzle::SW_4KB_S,
};

const RGBA8_1D_TEXTURE: TextureDesc = TextureDesc {
    dimension: Dimension::Tex1d,
    height: 1,
    swizzle: Swizzle::LINEAR,
    ..RGBA8_TEXTURE
};

#[test]
fn bc_1d_formats_are_rejected() {
    for format in (70..=84).chain(94..=99) {
        let desc = TextureDesc {
            format,
            ..RGBA8_1D_TEXTURE
        };
        assert_eq!(Texture::new(&desc), Err(Error::Invalid), "DXGI {format}");
    }
}

#[test]
fn bc_1d_layouts_are_rejected() {
    for (format_name, block_bytes) in [("BC1", 8), ("BC7", 16)] {
        let layout_desc = Desc {
            dimension: Dimension::Tex1d,
            block: 4,
            ..desc(4, 1, 1, block_bytes, Swizzle::LINEAR)
        };
        assert_eq!(
            Layout::new(&layout_desc),
            Err(Error::Invalid),
            "{format_name}"
        );
    }
}

#[test]
fn bc_1d_validation_preserves_uncompressed_layouts() {
    for (format, width, slices, expected_size) in [(28, 4, 1, 256), (61, 257, 2, 1024)] {
        let texture = Texture::new(&TextureDesc {
            format,
            width,
            depth_or_array: slices,
            ..RGBA8_1D_TEXTURE
        })
        .unwrap();
        assert_eq!((texture.size, texture.alignment), (expected_size, 256));
    }
}

#[test]
fn bc_1d_validation_preserves_2d_and_3d_bc_layouts() {
    for format in [71, 98] {
        let two_d = Texture::new(&TextureDesc {
            format,
            ..RGBA8_TEXTURE
        })
        .unwrap();
        let three_d = Texture::new(&TextureDesc {
            format,
            dimension: Dimension::Tex3d,
            depth_or_array: 2,
            swizzle: Swizzle::LINEAR,
            ..RGBA8_TEXTURE
        })
        .unwrap();
        assert_eq!((two_d.size, two_d.alignment), (4096, 4096), "DXGI {format}");
        assert_eq!(
            (three_d.size, three_d.alignment),
            (512, 256),
            "DXGI {format}"
        );
    }
}

#[test]
fn bc_1d_validation_preserves_height_restrictions() {
    for (format, height) in [(28, 0), (28, 2), (71, 2)] {
        let desc = TextureDesc {
            format,
            height,
            ..RGBA8_1D_TEXTURE
        };
        assert_eq!(
            Texture::new(&desc),
            Err(Error::Invalid),
            "DXGI {format}, height {height}"
        );
    }
}

#[test]
fn bc_formats_accept_single_sample_layouts() {
    for format in (70..=84).chain(94..=99) {
        let desc = TextureDesc {
            format,
            ..RGBA8_TEXTURE
        };
        assert!(Texture::new(&desc).is_ok(), "DXGI format {format}");
    }
}

#[test]
fn bc_formats_reject_multisampled_layouts() {
    // DXGI BC1 through BC5, then BC6H and BC7.
    for format in (70..=84).chain(94..=99) {
        for samples in [2, 4, 8] {
            let desc = TextureDesc {
                format,
                samples,
                swizzle: Swizzle::SW_64KB_R_X,
                ..RGBA8_TEXTURE
            };
            assert_eq!(
                Texture::new(&desc),
                Err(Error::Invalid),
                "DXGI format {format} with {samples} samples"
            );
        }
    }
}

#[test]
fn uncompressed_formats_keep_multisample_layout_rules() {
    let color = TextureDesc {
        samples: 4,
        swizzle: Swizzle::SW_64KB_R_X,
        ..RGBA8_TEXTURE
    };
    assert!(Texture::new(&color).is_ok());

    let packed = TextureDesc {
        format: 24, // R10G10B10A2_UNORM
        ..color
    };
    assert!(Texture::new(&packed).is_ok());

    let depth = TextureDesc {
        format: 40, // D32_FLOAT
        swizzle: Swizzle::SW_64KB_Z_X,
        ..color
    };
    assert!(Texture::new(&depth).is_ok());

    let linear = TextureDesc {
        swizzle: Swizzle::LINEAR,
        ..color
    };
    assert_eq!(Texture::new(&linear), Err(Error::Invalid));
}

#[test]
fn linear_layouts_require_one_sample() {
    let linear = desc(256, 256, 1, 4, Swizzle::LINEAR);
    let single = Layout::new(&linear).unwrap();
    assert!(single.addressable());
    assert_eq!(single.size, 256 * 256 * 4);

    for samples in [2, 4, 8] {
        let multisampled = Desc { samples, ..linear };
        assert_eq!(Layout::new(&multisampled), Err(Error::Invalid));

        let tiled = Layout::new(&Desc {
            swizzle: Swizzle::SW_64KB_R_X,
            ..multisampled
        })
        .unwrap();
        assert_eq!(tiled.size, single.size * u64::from(samples));
    }
}

#[test]
fn console_formats_have_layouts() {
    for (dxgi, bytes) in [(189, 4), (190, 1), (191, 4)] {
        assert_eq!(
            format(dxgi),
            Some(Format {
                bytes,
                block: 1,
                stencil: false
            })
        );
    }
}

/// Sizes past the hardware's 16384 texels per side are refused instead
/// of overflowing the size arithmetic (found by random-input testing).
#[test]
fn extents_past_the_hardware_limit_are_invalid() {
    for swizzle in [Swizzle::LINEAR, Swizzle::SW_64KB_D_X] {
        let largest = Layout::new(&desc(MAX_EXTENT, MAX_EXTENT, 15, 16, swizzle)).unwrap();
        assert!(largest.size >= u64::from(MAX_EXTENT) * u64::from(MAX_EXTENT) * 16);
        for (w, h) in [
            (MAX_EXTENT + 1, 1),
            (1, MAX_EXTENT + 1),
            (u32::MAX, u32::MAX),
        ] {
            let result = Layout::new(&desc(w, h, 1, 16, swizzle));
            assert_eq!(result, Err(Error::Invalid), "{w}x{h}");
        }
        let mut deep = desc(1, 1, 1, 16, swizzle);
        deep.depth = u32::MAX;
        assert_eq!(Layout::new(&deep), Err(Error::Invalid));
    }
}

#[test]
fn blocks_hold_their_size_in_elements() {
    for log2 in [8u32, 12, 16] {
        let swizzle = match log2 {
            8 => Swizzle::SW_256B_S,
            12 => Swizzle::SW_4KB_S,
            _ => Swizzle::SW_64KB_D,
        };
        for e in 0..5 {
            let l = Layout::new(&desc(1, 1, 1, 1 << e, swizzle)).unwrap();
            let [w, h, d] = l.block;
            assert_eq!(u64::from(w * h * d) << e, 1 << log2, "{log2} {e}");
            // The pattern covers exactly the block's coordinates.
            assert_eq!(l.pattern[0].len() as u32, w);
            assert_eq!(l.pattern[1].len() as u32, h);
        }
    }
    // 64 KiB, 16-byte elements: 64x64 (a 256x256 BC7 texture).
    let l = Layout::new(&desc(64, 64, 1, 16, Swizzle::SW_64KB_D)).unwrap();
    assert_eq!(l.block, [64, 64, 1]);
    assert_eq!((l.size, l.alignment), (65536, 65536));
}

/// Every element of every mip and slice lands on its own address, inside
/// the texture, and tiling then detiling gives the rows back.
#[test]
fn addresses_are_a_bijection_and_copies_round_trip() {
    let cases = [
        desc(64, 64, 7, 16, Swizzle::SW_64KB_D),
        desc(100, 60, 7, 4, Swizzle::SW_64KB_D),
        desc(250, 175, 8, 8, Swizzle::SW_4KB_S),
        desc(33, 17, 6, 1, Swizzle::SW_4KB_D),
        desc(40, 9, 3, 2, Swizzle::SW_64KB_S),
        desc(30, 20, 5, 4, Swizzle::LINEAR),
        desc(83, 31, 6, 1, Swizzle::SW_256B_S),
        Desc {
            block: 4,
            ..desc(109, 71, 6, 16, Swizzle::SW_256B_D)
        },
        Desc {
            depth: 3,
            ..desc(70, 70, 4, 16, Swizzle::SW_4KB_S)
        },
        Desc {
            dimension: Dimension::Tex3d,
            depth: 16,
            ..desc(64, 32, 7, 4, Swizzle::SW_4KB_S)
        },
    ];
    for d in cases {
        let l = Layout::new(&d).unwrap();
        let mut seen = vec![false; l.size as usize];
        let mut tiled = vec![0u8; l.size as usize];
        let n = d.element_bytes as usize;
        let slices = if d.dimension == Dimension::Tex3d { 1 } else { d.depth };
        for slice in 0..slices {
            for mip in 0..d.mips {
                let m = l.mips[mip as usize];
                let active = m.width as usize * n;
                let row = active + 13;
                let plane = row * m.height as usize + 11;
                let linear: Vec<u8> = (0..plane * m.depth as usize)
                    .map(|i| (i * 7 + mip as usize * 13 + slice as usize) as u8)
                    .collect();
                l.tile(&mut tiled, mip, slice, &linear, row, plane).unwrap();
                let mut back = vec![0xcc; linear.len()];
                l.detile(&tiled, mip, slice, &mut back, row, plane).unwrap();
                for z in 0..m.depth {
                    let base = z as usize * plane;
                    for y in 0..m.height {
                        let start = base + y as usize * row;
                        assert_eq!(back[start..start + active], linear[start..start + active]);
                        assert!(back[start + active..start + row].iter().all(|&b| b == 0xcc));
                        for x in 0..m.width {
                            let at = l.offset(mip, x, y, slice + z).unwrap() as usize;
                            let source = start + x as usize * n;
                            assert_eq!(tiled[at..at + n], linear[source..source + n]);
                            assert!(at + n <= seen.len(), "{d:?} mip {mip} outside");
                            assert!(at.is_multiple_of(n));
                            assert!(!seen[at], "{d:?} mip {mip} ({x},{y},{z}) twice");
                            seen[at] = true;
                        }
                    }
                    assert!(back[base + plane - 11..base + plane].iter().all(|&b| b == 0xcc));
                }
            }
        }
    }
}

#[test]
fn tiled_chunks_match_element_offsets_with_odd_row_pitches() {
    for swizzle in [
        Swizzle::SW_256B_S,
        Swizzle::SW_256B_D,
        Swizzle::SW_4KB_S,
        Swizzle::SW_4KB_D,
        Swizzle::SW_64KB_S,
        Swizzle::SW_64KB_D,
    ] {
        for n in [1, 2, 4, 8, 16] {
            let l = Layout::new(&Desc {
                depth: 2,
                ..desc(73, 39, 7, n, swizzle)
            })
            .unwrap();
            let n = n as usize;
            let tiled: Vec<_> = (0..l.size)
                .map(|i| (i.wrapping_mul(0x9e37_79b9) >> 24) as u8)
                .collect();
            let mut retiled = vec![0xbb; tiled.len()];
            let mut expected_tiled = retiled.clone();
            for slice in 0..l.slices {
                for (mip, m) in l.mips.iter().enumerate() {
                    let mip = mip as u32;
                    let bytes = m.width as usize * n;
                    let pitch = bytes + 3;
                    // Keep padding between rows, with exactly the active
                    // bytes in the last row.
                    let len = (m.height as usize - 1) * pitch + bytes;
                    let mut linear = vec![0xcc; len];
                    let mut expected = linear.clone();
                    for y in 0..m.height {
                        for x in 0..m.width {
                            let src = l.offset(mip, x, y, slice).unwrap() as usize;
                            let dst = y as usize * pitch + x as usize * n;
                            expected[dst..][..n].copy_from_slice(&tiled[src..][..n]);
                            expected_tiled[src..][..n].copy_from_slice(&tiled[src..][..n]);
                        }
                    }
                    l.detile(&tiled, mip, slice, &mut linear, pitch, len)
                        .unwrap();
                    assert_eq!(linear, expected, "{swizzle:?} {n} mip {mip} slice {slice}");
                    l.tile(&mut retiled, mip, slice, &expected, pitch, len)
                        .unwrap();
                }
            }
            assert_eq!(retiled, expected_tiled, "{swizzle:?} {n}");
        }
    }
}

/// Hand-checked: in a 64 KiB `D` block of 4-byte elements, x bits go to
/// address bits 2, 3, 6, 9, 11, 13, 15 and y bits to 4, 5, 7, 8, 10, 12,
/// 14; a 4 KiB `S` block of 16-byte elements is 16x16 with y first.
#[test]
fn hand_checked_addresses() {
    let l = Layout::new(&desc(128, 128, 1, 4, Swizzle::SW_64KB_D)).unwrap();
    assert_eq!(l.offset(0, 1, 0, 0), Ok(1 << 2));
    assert_eq!(l.offset(0, 4, 0, 0), Ok(1 << 6));
    assert_eq!(l.offset(0, 0, 4, 0), Ok(1 << 7));
    assert_eq!(l.offset(0, 0, 8, 0), Ok(1 << 8));
    assert_eq!(l.offset(0, 64, 64, 0), Ok((1 << 15) | (1 << 14)));
    let l = Layout::new(&desc(32, 32, 1, 16, Swizzle::SW_4KB_S)).unwrap();
    assert_eq!(l.block, [16, 16, 1]);
    assert_eq!(l.offset(0, 0, 1, 0), Ok(1 << 4));
    assert_eq!(l.offset(0, 1, 0, 0), Ok(1 << 6));
    // Blocks row by row: (16, 0) is the second block, (0, 16) the third.
    assert_eq!(l.offset(0, 16, 0, 0), Ok(4096));
    assert_eq!(l.offset(0, 0, 16, 0), Ok(8192));
}

#[test]
fn layouts_share_identical_swizzle_tables() {
    for (swizzle, kind, dimension, block_log2) in [
        (Swizzle::SW_256B_S, 0, Dimension::Tex2d, 8),
        (Swizzle::SW_256B_D, 1, Dimension::Tex2d, 8),
        (Swizzle::SW_4KB_S, 0, Dimension::Tex2d, 12),
        (Swizzle::SW_4KB_D, 1, Dimension::Tex2d, 12),
        (Swizzle::SW_64KB_S, 0, Dimension::Tex2d, 16),
        (Swizzle::SW_64KB_D, 1, Dimension::Tex2d, 16),
        (Swizzle::SW_4KB_S, 2, Dimension::Tex3d, 12),
        (Swizzle::SW_64KB_S, 2, Dimension::Tex3d, 16),
    ] {
        for element_log2 in 0..5 {
            let d = Desc {
                dimension,
                depth: 8,
                ..desc(128, 96, 7, 1 << element_log2, swizzle)
            };
            let first = Layout::new(&d).unwrap();
            let second = Layout::new(&Desc {
                width: 32,
                height: 24,
                mips: 3,
                depth: 1,
                ..d
            })
            .unwrap();
            let expected = pattern(kind, element_log2, block_log2).map(|bits| spread(&bits));
            assert_eq!(first.pattern, &expected);
            assert!(std::ptr::eq(first.pattern, second.pattern));
            assert!(std::ptr::eq(first.pattern, first.clone().pattern));
        }
    }
}

/// A 256x256 BC7 chain in 64 KiB `D`: one tail block holding mips 1-8,
/// then mip 0; mip 1 sits at x = 32 elements, 32 KiB into the tail.
#[test]
fn mip_tail_comes_first() {
    let l = Layout::new(&desc(64, 64, 9, 16, Swizzle::SW_64KB_D)).unwrap();
    assert_eq!(l.first_tail_mip, 1);
    assert_eq!(l.size, 2 * 65536);
    assert_eq!(l.mips[0].offset, 65536);
    assert_eq!(
        l.mips[1].tail,
        Some(Tail {
            offset: 32768,
            x: 32,
            y: 0
        })
    );
    assert_eq!(l.offset(1, 0, 0, 0), Ok(32768));
    // 4 KiB blocks hold fewer tail mips: 16x16 BC7 mips stay outside.
    let l = Layout::new(&desc(64, 64, 9, 16, Swizzle::SW_4KB_S)).unwrap();
    assert_eq!(l.first_tail_mip, 3);
    assert_eq!(l.mips[2].offset, 4096);
    assert_eq!(l.mips[1].offset, 8192);
    assert_eq!(l.mips[0].offset, 8192 + 16384);
}

/// A volume deeper than its block keeps its whole chain in the tail when
/// every mip's width and height fit it (addrlib's `mipChainInTail`): each
/// depth slab has its own tail block, holding that slab's slices of
/// every mip. 16x16x64 in 64 KiB `S` blocks of 32x32x16 is four slabs
/// of one block; mip 1's 32 slices span the first two. Addresses from
/// addrlib, as in [`layouts_match_addrlib`].
#[test]
fn deep_volumes_keep_their_chain_in_each_slabs_tail() {
    let l = Layout::new(&Desc {
        dimension: Dimension::Tex3d,
        depth: 64,
        ..desc(16, 16, 4, 4, Swizzle::SW_64KB_S)
    })
    .unwrap();
    assert_eq!(l.block, [32, 32, 16]);
    assert_eq!((l.first_tail_mip, l.size), (0, 4 * 65536));
    for (mip, x, y, z, address) in [
        (0, 0, 0, 0, 32768),
        (0, 0, 0, 15, 42128),
        (0, 0, 0, 16, 65536 + 32768),
        (0, 15, 15, 63, 3 * 65536 + 49148),
        (1, 0, 0, 0, 16384),
        (1, 0, 0, 16, 65536 + 16384),
        (1, 0, 0, 31, 65536 + 25744),
        (2, 0, 0, 0, 4096),
        (3, 1, 1, 7, 3740),
    ] {
        let at = l.offset(mip, x, y, z);
        assert_eq!(at, Ok(address), "mip {mip} ({x},{y},{z})");
    }
}

/// Layouts as AMD's addrlib computes them (Mesa `src/amd/addrlib` at ed09d38,
/// `Addr2ComputeSurfaceInfo` and `Addr2ComputeSurfaceAddrFromCoord`,
/// Navi 21 settings, no pipe-bank XOR): its surface size, its first mip
/// in the tail (`mipChainInTail` is 0; linear has no tail) and an
/// FNV-1a hash of the address of every element (mips in order, then
/// slices, rows and columns; 8 little-endian bytes each). Element sizes
/// 1-16 bytes, block compression, arrays, mip tails and deep volumes, in
/// every mode [`Layout::offset`] addresses.
#[test]
fn layouts_match_addrlib() {
    use Dimension::{Tex1d, Tex2d, Tex3d};
    #[rustfmt::skip]
    let cases = [
        // mode, dimension, element bytes, texels per element side,
        // [width, height, depth or array], mips,
        //     (size, first tail mip, hash)
        (Swizzle::SW_256B_S, Tex2d, 1, 1, [83, 31, 1], 6,
            (5120, 6, 0x435e_9cad_96ff_dd81)),
        (Swizzle::SW_256B_D, Tex2d, 16, 4, [109, 71, 1], 6,
            (13824, 6, 0xbc2b_b84f_c528_7cb3)),
        (Swizzle::SW_4KB_S, Tex2d, 8, 1, [250, 175, 1], 8,
            (495616, 4, 0x1e87_7240_4dcd_c56e)),
        (Swizzle::SW_4KB_S, Tex2d, 16, 1, [70, 70, 3], 4,
            (479232, 4, 0xf948_6d1d_511c_d75c)),
        (Swizzle::SW_4KB_D, Tex2d, 1, 1, [33, 17, 1], 6,
            (8192, 1, 0xaae1_0e3f_15a1_892e)),
        (Swizzle::SW_64KB_S, Tex2d, 2, 1, [40, 9, 1], 3,
            (65536, 0, 0xf7a3_7fe6_41c2_d565)),
        (Swizzle::SW_64KB_S, Tex2d, 4, 1, [100, 60, 6], 7,
            (786432, 1, 0xe6b7_50a0_b65e_09a3)),
        (Swizzle::SW_64KB_S, Tex2d, 8, 1, [65, 33, 1], 7,
            (131072, 1, 0xdf0a_7ddb_9b93_41ee)),
        (Swizzle::SW_64KB_D, Tex2d, 16, 4, [256, 256, 1], 9,
            (131072, 1, 0xe569_7630_03d8_3e28)),
        (Swizzle::SW_64KB_D, Tex2d, 4, 1, [100, 60, 1], 7,
            (131072, 1, 0xb1db_1641_adaf_77a6)),
        (Swizzle::SW_64KB_D, Tex2d, 1, 1, [255, 129, 2], 8,
            (262144, 1, 0xd706_42f5_9a01_5115)),
        (Swizzle::LINEAR, Tex2d, 4, 1, [30, 20, 1], 5,
            (10240, 5, 0x819a_9c12_81e6_40f2)),
        (Swizzle::LINEAR, Tex2d, 2, 1, [17, 9, 3], 5,
            (15360, 5, 0xbf1a_74f1_7803_df62)),
        (Swizzle::LINEAR, Tex1d, 4, 1, [1000, 1, 1], 10,
            (9216, 10, 0xd37e_f9ac_a5de_cab4)),
        (Swizzle::SW_4KB_S, Tex3d, 4, 1, [64, 32, 16], 7,
            (188416, 3, 0xf06b_d42a_7183_90e6)),
        (Swizzle::SW_4KB_S, Tex3d, 4, 1, [4, 4, 16], 5,
            (8192, 0, 0xbf87_001b_ad72_d375)),
        (Swizzle::SW_4KB_S, Tex3d, 1, 1, [1, 1, 17], 2,
            (8192, 0, 0xcdf4_4ee3_33e5_e03d)),
        (Swizzle::SW_64KB_S, Tex3d, 4, 1, [16, 16, 64], 4,
            (262144, 0, 0x5d1a_a7af_c371_e8e5)),
        (Swizzle::SW_64KB_S, Tex3d, 1, 1, [8, 8, 128], 4,
            (262144, 0, 0x8fec_f010_6542_6225)),
        (Swizzle::SW_64KB_S, Tex3d, 16, 1, [33, 17, 40], 6,
            (1966080, 3, 0xec9c_fd44_b89c_2fd5)),
        (Swizzle::LINEAR, Tex3d, 4, 1, [9, 7, 5], 3,
            (16640, 3, 0x6d5b_351d_4a3d_7b5a)),
    ];
    for (swizzle, dimension, element_bytes, block, extent, mips, expected) in cases {
        let [width, height, depth] = extent;
        let d = Desc {
            dimension,
            width,
            height,
            depth,
            mips,
            element_bytes,
            block,
            samples: 1,
            swizzle,
        };
        let l = Layout::new(&d).unwrap();
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for (mip, m) in (0..).zip(&l.mips) {
            let slices = if dimension == Tex3d { m.depth } else { depth };
            for z in 0..slices {
                for y in 0..m.height {
                    for x in 0..m.width {
                        for byte in l.offset(mip, x, y, z).unwrap().to_le_bytes() {
                            h = (h ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
                        }
                    }
                }
            }
        }
        assert_eq!((l.size, l.first_tail_mip, h), expected, "{d:?}");
    }
}

/// The smaller mips lie first: they are read from the memory that holds
/// them alone, as from the whole texture's.
#[test]
fn smaller_mips_need_only_the_start_of_the_texture() {
    for swizzle in [Swizzle::SW_4KB_S, Swizzle(9)] {
        let l = Layout::new(&Desc { block: 4, ..desc(1024, 1024, 9, 8, swizzle) }).unwrap();
        assert_eq!(l.bytes_from(0), l.size);
        let needs: Vec<u64> = (0..9).map(|mip| l.bytes_from(mip)).collect();
        assert!(needs.windows(2).all(|w| w[0] >= w[1]), "{needs:?}");
        assert!(needs[3] * 4 < l.size, "{needs:?}");
        let tiled: Vec<u8> = (0..l.size).map(|i| ((i * 7) >> 3) as u8).collect();
        for mip in 1..9 {
            let m = l.mips[mip as usize];
            let pitch = m.width as usize * 8;
            let read = |tiled: &[u8]| {
                let mut linear = vec![0; pitch * m.height as usize];
                l.detile(tiled, mip, 0, &mut linear, pitch, pitch * m.height as usize).map(|()| linear)
            };
            let len = l.bytes_from(mip) as usize;
            assert_eq!(read(&tiled[..len]), read(&tiled));
            assert_eq!(read(&tiled[..len - 1]), Err(Error::TooSmall));
        }
    }
    // Slices each hold their chain: the whole texture.
    let l = Layout::new(&Desc { depth: 2, block: 4, ..desc(1024, 1024, 9, 8, Swizzle::SW_4KB_S) }).unwrap();
    assert_eq!(l.bytes_from(4), l.size);
}

#[test]
fn depth_stencil_is_two_planes() {
    let t = Texture::new(&TextureDesc {
        dimension: Dimension::Tex2d,
        width: 1920,
        height: 1080,
        depth_or_array: 1,
        mips: 1,
        format: 20,
        samples: 1,
        swizzle: Swizzle::SW_64KB_Z_X,
    })
    .unwrap();
    assert_eq!(t.planes.len(), 2);
    // 4-byte depth in 128x128 blocks, 1-byte stencil in 256x256 blocks.
    assert_eq!(t.planes[0].layout.size, 1920 * 1152 * 4);
    assert_eq!(t.planes[1].offset, t.planes[0].layout.size);
    assert_eq!(t.planes[1].layout.size, 2048 * 1280);
    assert!(!t.planes[0].layout.addressable());
}

#[test]
fn texture_copies_reject_overflowing_pitches() {
    let layout = Layout::new(&desc(4, 2, 1, 4, Swizzle::LINEAR)).unwrap();
    let mut tiled = vec![0; layout.size as usize];
    let mut linear = [0; 32];
    assert_eq!(
        layout.detile(&tiled, 0, 0, &mut linear, usize::MAX, 0),
        Err(Error::TooSmall)
    );
    assert_eq!(
        layout.tile(&mut tiled, 0, 0, &linear, usize::MAX, 0),
        Err(Error::TooSmall)
    );
}

fn volume_pitch_layout(swizzle: Swizzle) -> Layout {
    Layout::new(&Desc {
        dimension: Dimension::Tex3d,
        depth: 2,
        ..desc(4, 2, 1, 4, swizzle)
    })
    .unwrap()
}

#[test]
fn depth_pitch_rejects_overlapping_detile() {
    for swizzle in [Swizzle::LINEAR, Swizzle::SW_4KB_S] {
        let l = volume_pitch_layout(swizzle);
        let tiled = vec![0x42; l.size as usize];
        let mut linear = [0xcc; 72];

        for pitch in [0, 16, 35] {
            assert_eq!(
                l.detile(&tiled, 0, 0, &mut linear, 20, pitch),
                Err(Error::TooSmall),
                "{swizzle:?}, pitch {pitch}"
            );

            assert_eq!(linear, [0xcc; 72]);
        }
    }
}

#[test]
fn depth_pitch_rejects_overlapping_tile() {
    for swizzle in [Swizzle::LINEAR, Swizzle::SW_4KB_S] {
        let l = volume_pitch_layout(swizzle);
        let mut tiled = vec![0xcc; l.size as usize];
        let linear = [0x42; 72];

        for pitch in [0, 16, 35] {
            assert_eq!(
                l.tile(&mut tiled, 0, 0, &linear, 20, pitch),
                Err(Error::TooSmall),
                "{swizzle:?}, pitch {pitch}"
            );

            assert!(tiled.iter().all(|&b| b == 0xcc));
        }
    }
}

#[test]
fn depth_pitch_accepts_exact_and_padded_slices() {
    for swizzle in [Swizzle::LINEAR, Swizzle::SW_4KB_S] {
        let l = volume_pitch_layout(swizzle);

        for pitch in [36usize, 40, 64] {
            let len = pitch + 36;
            let mut tiled = vec![0; l.size as usize];

            let linear: Vec<u8> = (0..len).map(|i| i as u8).collect();

            let mut back = vec![0xcc; len];

            l.tile(&mut tiled, 0, 0, &linear, 20, pitch).unwrap();

            l.detile(&tiled, 0, 0, &mut back, 20, pitch).unwrap();

            for z in 0..2 {
                for y in 0..2 {
                    let start = z * pitch + y * 20;

                    assert_eq!(back[start..start + 16], linear[start..start + 16]);
                }
            }
        }
    }
}

#[test]
fn volume_copy_rejects_overflowing_depth_pitch() {
    let layout = Layout::new(&Desc {
        dimension: Dimension::Tex3d,
        depth: 3,
        ..desc(4, 2, 1, 4, Swizzle::LINEAR)
    })
    .unwrap();
    let tiled = vec![0; layout.size as usize];
    let mut linear = [0; 96];
    assert_eq!(
        layout.detile(&tiled, 0, 0, &mut linear, 16, usize::MAX),
        Err(Error::TooSmall)
    );
}

#[test]
fn bad_descriptions_and_buffers_are_refused() {
    assert_eq!(
        Layout::new(&desc(0, 4, 1, 4, Swizzle::SW_4KB_S)),
        Err(Error::Invalid)
    );
    assert_eq!(
        Layout::new(&desc(4, 4, 1, 12, Swizzle::SW_4KB_S)),
        Err(Error::Invalid)
    );
    assert_eq!(
        Layout::new(&desc(4, 4, 1, 4, Swizzle(3))),
        Err(Error::Invalid)
    );
    let l = Layout::new(&desc(64, 64, 1, 4, Swizzle::SW_4KB_S)).unwrap();
    let mut out = vec![0; 64 * 64 * 4];
    assert_eq!(
        l.detile(&[0; 100], 0, 0, &mut out, 256, 0),
        Err(Error::TooSmall)
    );
    assert_eq!(l.offset(0, 64, 0, 0), Err(Error::Invalid));
}

/// The shader's arithmetic ([`DetileParams::address`]) lands every
/// element where [`Layout::offset`] does, in every addressable mode,
/// mip tails, arrays and thick 3D included.
#[test]
fn detile_params_address_every_element_as_offset_does() {
    let mut cases = vec![
        Desc { block: 4, ..desc(4096, 4096, 13, 16, Swizzle::SW_64KB_S) },
        Desc { block: 4, ..desc(1000, 600, 10, 8, Swizzle::SW_64KB_D) },
        Desc { block: 4, ..desc(256, 256, 9, 16, Swizzle::SW_4KB_S) },
        desc(300, 200, 9, 4, Swizzle::SW_4KB_D),
        desc(129, 65, 8, 1, Swizzle::SW_64KB_S),
        desc(77, 33, 7, 2, Swizzle::SW_256B_S),
        desc(64, 64, 7, 8, Swizzle::SW_256B_D),
        desc(30, 20, 5, 4, Swizzle::LINEAR),
        Desc { depth: 6, ..desc(128, 128, 8, 4, Swizzle::SW_4KB_S) },
        Desc { dimension: Dimension::Tex3d, depth: 16, ..desc(64, 32, 7, 4, Swizzle::SW_4KB_S) },
        Desc { dimension: Dimension::Tex3d, depth: 40, ..desc(33, 20, 6, 2, Swizzle::SW_64KB_S) },
        Desc { dimension: Dimension::Tex3d, depth: 5, ..desc(20, 12, 3, 4, Swizzle::LINEAR) },
    ];
    for e in 0..5 {
        cases.push(desc(97, 61, 7, 1 << e, Swizzle::SW_64KB_S));
    }
    for d in cases {
        let l = Layout::new(&d).unwrap();
        let tables = l.pattern_tables();
        let slices = if d.dimension == Dimension::Tex3d { 1 } else { d.depth };
        for slice in 0..slices {
            for mip in 0..l.mips.len() as u32 {
                let p = l.detile_params(mip, slice).unwrap();
                let step = (p.width / 64).max(1);
                for z in 0..p.depth {
                    for y in (0..p.height).step_by(step as usize) {
                        for x in 0..p.width {
                            assert_eq!(
                                p.address(tables, x, y, z),
                                l.offset(mip, x, y, slice + z).unwrap(),
                                "{d:?} mip {mip} slice {slice} ({x},{y},{z})"
                            );
                        }
                    }
                }
            }
        }
    }
    let xor = Layout::new(&desc(64, 64, 1, 4, Swizzle::SW_64KB_S_X)).unwrap();
    assert_eq!(xor.detile_params(0, 0), None);
}
