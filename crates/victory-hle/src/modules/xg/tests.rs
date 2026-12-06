use super::*;

#[test]
fn the_computer_table_has_room_after_its_last_method() {
    // The last known method is at 0x68.
    let n = VTABLE.0.len();
    assert!(n >= 0x68 / 8 + 9, "{n} entries");
    for (i, &entry) in VTABLE.0[0x68 / 8 + 1..0x68 / 8 + 9].iter().enumerate() {
        let before = &VTABLE.0[0x68 / 8 + 1..0x68 / 8 + 1 + i];
        assert!(!entry.is_null() && !before.contains(&entry), "entry {i}");
        // SAFETY: a spare entry, which takes the object and returns a result.
        let spare: extern "system" fn(This) -> HRESULT = unsafe { std::mem::transmute(entry) };
        assert_eq!(spare(std::ptr::null_mut()), E_NOTIMPL);
    }
}

#[test]
fn buffers_lay_out_as_the_device_places_them() {
    assert_eq!(size_of::<BufferDesc>(), 24);
    let desc = BufferDesc { byte_width: 1000, usage: 0, bind: 0, cpu_access: 0, misc: 0, stride: 0 };
    // SAFETY: plain integers.
    let mut layout: LayoutOut = unsafe { std::mem::zeroed() };
    assert_eq!(XGComputeBufferLayout(&desc, &mut layout), S_OK);
    assert_eq!((layout.size, layout.alignment, layout.mips, layout.planes, layout.dimension), (64 << 10, 64 << 10, 1, 1, 1));
    assert_eq!((layout.plane[0].size, layout.plane[0].mips[0].pitch_bytes), (64 << 10, 1000));
    let empty = BufferDesc { byte_width: 0, ..desc };
    assert_eq!(XGComputeBufferLayout(&empty, &mut layout), E_INVALIDARG);
    assert_eq!(XGComputeBufferLayout(std::ptr::null(), &mut layout), E_INVALIDARG);
}

#[test]
fn depth_buffers_use_the_depth_mode() {
    let mut mode = 0;
    XGComputeOptimalDepthStencilSwizzleMode(40, 1920, 1080, 1, 1, 1, 0, 1, &mut mode);
    assert_eq!(mode, Swizzle::SW_64KB_Z_X.0);
    XGComputeOptimalDepthStencilSwizzleMode(40, 1920, 1080, 1, 1, 1, 1, 1, &mut mode);
    assert_eq!(mode, NO_MODE, "no tiled depth mode");
    assert_eq!(XGValidateDepthStencilSwizzleMode(45, 4, Swizzle::SW_64KB_Z_X.0), S_OK);
    assert_eq!(XGValidateDepthStencilSwizzleMode(28, 1, Swizzle::SW_64KB_Z_X.0), E_INVALIDARG, "a colour format");
    assert_eq!(XGValidateDepthStencilSwizzleMode(40, 1, Swizzle::SW_4KB_S.0), E_INVALIDARG, "not a depth mode");
    assert_eq!(XGValidateDepthStencilSwizzleMode(40, 3, Swizzle::SW_64KB_Z_X.0), E_INVALIDARG);
    let words = [0u32; 8];
    assert_eq!(XGValidateDescriptor(8, words.as_ptr(), 0), S_OK);
    assert_eq!(XGValidateDescriptor(5, words.as_ptr(), 0), E_INVALIDARG);
    assert_eq!(XGValidateDescriptor(4, std::ptr::null(), 0), E_INVALIDARG);
}

fn desc(width: u64, height: u32, mips: u16, format: u32, layout: u32) -> ResourceDesc {
    ResourceDesc {
        dimension: 3,
        alignment: 0,
        width,
        height,
        depth_or_array: 1,
        mips,
        format,
        samples: 1,
        quality: 0,
        layout,
        flags: 0,
    }
}

/// Method `index` of a computer, as the title calls it.
fn slot<T: Copy>(c: This, index: usize) -> T {
    // SAFETY: the computer is live; T is the slot's function type.
    unsafe { std::mem::transmute_copy(&(*c).vtable.0[index]) }
}

fn create(d: &ResourceDesc) -> This {
    let mut c = std::ptr::null_mut();
    assert_eq!(XGCreateTextureComputer(d, &mut c), S_OK);
    c
}

/// Element offsets: linear rows of 1 KiB (128 elements), 0 outside.
#[test]
fn element_offsets_follow_the_layout() {
    type Offset = extern "system" fn(This, u32, u32, u64, u32, u32, u32, *mut u32) -> u64;
    let c = create(&desc(128, 4, 1, 11, 0x100));
    let offset: Offset = slot(c, 6);
    let mut bit = 7;
    assert_eq!(offset(c, 0, 0, 3, 1, 0, 0, &mut bit), (128 + 3) * 8);
    assert_eq!(bit, 0);
    assert_eq!(offset(c, 0, 0, 128, 0, 0, 0, std::ptr::null_mut()), 0);
    slot::<extern "system" fn(This) -> u32>(c, 1)(c);
}

/// An XOR mode gets element offsets once the console is known: the
/// first rows of a 256x256 R32 `SW_64KB_R_X` texture on Series X.
#[test]
fn xor_modes_have_element_offsets() {
    type Offset = extern "system" fn(This, u32, u32, u64, u32, u32, u32, *mut u32) -> u64;
    let c = create(&desc(256, 256, 1, 41, 0x11b));
    let offset: Offset = slot(c, 6);
    let at = |x, y| offset(c, 0, 0, x, y, 0, 0, std::ptr::null_mut());
    // x bits 0 and 1 land on address bits 2 and 3, y bit 0 on bit 4.
    assert_eq!([at(0, 0), at(1, 0), at(2, 0), at(0, 1)], [0, 4, 8, 16]);
    // x bit 7 also flips a pipe bit inside the block.
    assert_eq!(at(128, 0), 65536 + 0x8100);
    slot::<extern "system" fn(This) -> u32>(c, 1)(c);
}

/// A texel's offset maps back to it; past the texture is refused. The
/// swizzle block is the mode's; a view descriptor is refused.
#[test]
fn coordinates_pattern_info_and_view_descriptors() {
    type Offset = extern "system" fn(This, u32, u32, u64, u32, u32, u32, *mut u32) -> u64;
    type Coordinate =
        extern "system" fn(This, u64, *mut u32, *mut u32, *mut u64, *mut u32, *mut u32, *mut u32) -> HRESULT;
    // RGBA8, 64x64, the full chain, 4 KiB standard swizzle.
    let c = create(&desc(64, 64, 0, 28, 0x105));
    let (offset, coordinate): (Offset, Coordinate) = (slot(c, 6), slot(c, 7));
    for (mip, x, y) in [(0, 0, 0), (0, 63, 0), (0, 17, 42), (1, 31, 31), (3, 5, 2), (6, 0, 0)] {
        let at = offset(c, 0, mip, x, y, 0, 0, std::ptr::null_mut());
        let (mut p, mut m, mut cx, mut cy, mut cz, mut s) = (9, 9, 9, 9, 9, 9);
        assert_eq!(coordinate(c, at + 3, &mut p, &mut m, &mut cx, &mut cy, &mut cz, &mut s), S_OK, "{mip} {x} {y}");
        assert_eq!((p, m, cx, cy, cz, s), (0, mip, x, y, 0, 0));
    }
    let size = slot::<extern "system" fn(This) -> u64>(c, 3)(c);
    let none = std::ptr::null_mut::<u32>();
    assert_eq!(coordinate(c, size, none, none, std::ptr::null_mut(), none, none, none), E_INVALIDARG);

    let mut info = SwizzlePatternInfo::default();
    let pattern: extern "system" fn(This, u32, *mut SwizzlePatternInfo) -> HRESULT = slot(c, 13);
    assert_eq!(pattern(c, 0, &mut info), S_OK);
    assert_eq!(info.equation, Swizzle::SW_4KB_S.0);
    assert_eq!((info.block[0] * info.block[1] * 4, info.block[2]), (4096, 1), "{info:?}");
    assert_eq!(pattern(c, 1, &mut info), E_INVALIDARG, "no second plane");

    let mut words = [7u32; 8];
    let view: extern "system" fn(This, u32, *mut [u32; 8]) -> HRESULT = slot(c, 11);
    assert_eq!(view(c, 0, &mut words), E_INVALIDARG);
    assert_eq!(words, [0; 8]);
    slot::<extern "system" fn(This) -> u32>(c, 1)(c);
}

/// Size, alignment and mip offsets agree with the layout; the table
/// reaches the console's last slot.
#[test]
fn size_alignment_and_mip_offsets_agree_with_the_layout() {
    assert!(VTABLE.0.len() * 8 >= 0x70, "through GetSwizzlePatternInfo at 0x68");
    let c = create(&desc(256, 256, 0, 98, 0x10a));
    // SAFETY: plain data, filled by the call.
    let mut l: Box<LayoutOut> = Box::new(unsafe { std::mem::zeroed() });
    let get: extern "system" fn(This, *mut LayoutOut) -> HRESULT = slot(c, 2);
    assert_eq!(get(c, &mut *l), S_OK);
    assert_eq!(slot::<extern "system" fn(This) -> u64>(c, 3)(c), l.size);
    assert_eq!(slot::<extern "system" fn(This) -> u64>(c, 4)(c), l.alignment);
    let mip: extern "system" fn(This, u32, u32) -> u64 = slot(c, 5);
    let element: extern "system" fn(This, u32, u32, u64, u32, u32, u32, *mut u32) -> u64 =
        slot(c, 6);
    for m in 0..l.mips {
        let at = element(c, 0, m, 0, 0, 0, 0, std::ptr::null_mut());
        assert_eq!(mip(c, 0, m), at, "mip {m}");
    }
    assert_eq!(mip(c, 0, 0), l.plane[0].mips[0].offset);
    assert_eq!(mip(c, 1, 0), 0, "no second plane");
    assert!(!slot::<extern "system" fn(This) -> bool>(c, 12)(c), "not a tiled resource");
    slot::<extern "system" fn(This) -> u32>(c, 1)(c);
}

#[test]
fn suggestions_follow_the_use() {
    let mut out = 0;
    let mut d = desc(256, 256, 1, 98, 0);
    assert_eq!(XGSuggestSwizzleMode(&d, 0, &mut out), S_OK);
    assert_eq!(out, 0x105);
    d.flags = texture::ALLOW_RENDER_TARGET;
    XGSuggestSwizzleMode(&d, 0, &mut out);
    assert_eq!(out, 0x11b);
    d.flags = texture::ALLOW_DEPTH_STENCIL;
    XGSuggestSwizzleMode(&d, 0, &mut out);
    assert_eq!(out, 0x118);
    // A 1D texture has no tiled layout, whatever its use.
    d.dimension = TEXTURE_1D;
    XGSuggestSwizzleMode(&d, 0, &mut out);
    assert_eq!(out, 0x100);
}

/// 64 KiB layouts (`XG_TEXTURE_LAYOUT` 2 and 3) are laid out in
/// the standard 64 KiB mode, exactly as `0x100 | SW_64KB_S`; 2 marks a
/// tiled resource, which the suggestion keeps 64 KiB.
#[test]
fn sixty_four_kib_layouts() {
    let size = |c: This| slot::<extern "system" fn(This) -> u64>(c, 3)(c);
    let tiled = |c: This| slot::<extern "system" fn(This) -> bool>(c, 12)(c);
    let release = |c: This| slot::<extern "system" fn(This) -> u32>(c, 1)(c);
    let standard = create(&desc(512, 512, 0, 28, 0x109));
    for (layout, is_tiled) in [(2, true), (3, false)] {
        let c = create(&desc(512, 512, 0, 28, layout));
        assert_eq!(size(c), size(standard), "layout {layout}");
        assert_eq!(tiled(c), is_tiled, "layout {layout}");
        // The tile layout of a 64 KiB mode answers.
        let mut tiles = 0;
        let tiling: extern "system" fn(
            This,
            *mut u32,
            *mut PackedMips,
            *mut [u32; 3],
            *mut u32,
            u32,
            *mut SubresourceTiling,
        ) -> HRESULT = slot(c, 10);
        use std::ptr::null_mut as n;
        assert_eq!(tiling(c, &mut tiles, n(), n(), n(), 0, n()), S_OK);
        assert_eq!(u64::from(tiles) * TILE, size(c));
        release(c);
    }
    release(standard);

    let mut out = 0;
    let mut d = desc(512, 512, 1, 28, 2);
    assert_eq!(XGSuggestSwizzleMode(&d, 0, &mut out), S_OK);
    assert_eq!(out, 0x109);
    d.flags = texture::ALLOW_RENDER_TARGET;
    assert_eq!(XGSuggestSwizzleMode(&d, 0, &mut out), S_OK);
    assert_eq!(out, 0x109, "tiled render targets too");
    // No 64 KiB mode without XOR for depth: refused, not guessed.
    d.flags = texture::ALLOW_DEPTH_STENCIL;
    assert_eq!(XGSuggestSwizzleMode(&d, 0, &mut out), E_NOTIMPL);
    let mut c = std::ptr::null_mut();
    assert_eq!(XGCreateTextureComputer(&d, &mut c), E_INVALIDARG);
    // A layout field holding a mode is ignored.
    let mut d = desc(512, 512, 1, 28, 0x118);
    assert_eq!(XGSuggestSwizzleMode(&d, 0, &mut out), S_OK);
    assert_eq!(out, 0x105);
    d.dimension = 1;
    assert_eq!(XGSuggestSwizzleMode(&d, 0, &mut out), E_INVALIDARG, "a buffer");
}

/// A D3D11-style 2D description lays out as the D3D12-style one of the
/// same texture; its layout function gives the computer's layout.
#[test]
fn d3d11_style_descriptions() {
    let d2 = Texture2dDesc {
        width: 300,
        height: 200,
        mips: 0,
        array: 3,
        format: 71,
        samples: 1,
        quality: 0,
        usage: 0,
        bind: 8,
        cpu_access: 0,
        misc: 0,
        swizzle: 5,
        pitch: 0,
    };
    let mut c = std::ptr::null_mut();
    assert_eq!(XGCreateTexture2DComputer(&d2, &mut c), S_OK);
    let mut same = desc(300, 200, 0, 71, 0x105);
    same.depth_or_array = 3;
    let other = create(&same);
    // SAFETY: plain data, filled by the calls.
    let (mut a, mut b): (Box<LayoutOut>, Box<LayoutOut>) =
        unsafe { (Box::new(std::mem::zeroed()), Box::new(std::mem::zeroed())) };
    let get: extern "system" fn(This, *mut LayoutOut) -> HRESULT = slot(c, 2);
    assert_eq!(get(c, &mut *a), S_OK);
    assert_eq!(get(other, &mut *b), S_OK);
    assert_eq!((a.size, a.alignment, a.mips), (b.size, b.alignment, b.mips));
    assert_eq!(a.plane[0].mips[2].offset, b.plane[0].mips[2].offset);
    assert!(!slot::<extern "system" fn(This) -> bool>(c, 12)(c));
    slot::<extern "system" fn(This) -> u32>(c, 1)(c);
    slot::<extern "system" fn(This) -> u32>(other, 1)(other);

    // SAFETY: as above.
    let mut l: Box<LayoutOut> = Box::new(unsafe { std::mem::zeroed() });
    assert_eq!(XGComputeTexture2DLayout(&d2, &mut *l), S_OK);
    assert_eq!(l.size, b.size);

    // Tiled: the flag says so.
    let tiled = Texture2dDesc { misc: MISC_TILED, swizzle: 9, ..d2 };
    assert_eq!(XGCreateTexture2DComputer(&tiled, &mut c), S_OK);
    assert!(slot::<extern "system" fn(This) -> bool>(c, 12)(c));
    slot::<extern "system" fn(This) -> u32>(c, 1)(c);

    // No mode, or a row pitch we cannot lay out: refused.
    let none = Texture2dDesc { swizzle: NO_MODE, ..d2 };
    assert_eq!(XGComputeTexture2DLayout(&none, &mut *l), E_INVALIDARG);
    let linear = Texture2dDesc { swizzle: 0, format: 28, mips: 1, array: 1, ..d2 };
    assert_eq!(XGCreateTexture2DComputer(&linear, &mut c), S_OK);
    let own = c_pitch(c);
    slot::<extern "system" fn(This) -> u32>(c, 1)(c);
    let padded = Texture2dDesc { pitch: own + 64, ..linear };
    assert_eq!(XGCreateTexture2DComputer(&padded, &mut c), E_NOTIMPL);
    assert!(c.is_null());
    assert_eq!(XGCreateTexture2DComputer(&Texture2dDesc { pitch: own, ..linear }, &mut c), S_OK);
    slot::<extern "system" fn(This) -> u32>(c, 1)(c);

    let d1 = Texture1dDesc {
        width: 64, mips: 1, array: 1, format: 28, usage: 0, bind: 8, cpu_access: 0, misc: 0,
        swizzle: 0, pitch: 0,
    };
    assert_eq!(XGComputeTexture1DLayout(&d1, &mut *l), S_OK);
    assert_eq!(l.size, 64 * 4);
    let d3 = Texture3dDesc {
        width: 64, height: 64, depth: 16, mips: 1, format: 28, usage: 0, bind: 8,
        cpu_access: 0, misc: 0, swizzle: 9, pitch: 0,
    };
    assert_eq!(XGComputeTexture3DLayout(&d3, &mut *l), S_OK);
    assert_eq!(l.dimension, TEXTURE_3D);
}

fn c_pitch(c: This) -> u32 {
    let l = &computer(c).texture.planes[0].layout;
    l.mips[0].pitch * l.desc.block
}

/// Tile shapes are those of D3D's standard 64 KiB tiles.
#[test]
fn tile_shapes() {
    let shape = |kind, format, bytes, samples| {
        let (mut t, mut e) = ([9; 3], [9; 3]);
        let hr = XGComputeTileShape(kind, format, bytes, samples, &mut t, &mut e);
        (hr, t, e)
    };
    assert_eq!(shape(3, 28, 0, 1), (S_OK, [128, 128, 1], [128, 128, 1]));
    assert_eq!(shape(3, 0, 1, 1), (S_OK, [0; 3], [256, 256, 1]));
    assert_eq!(shape(3, 0, 16, 1), (S_OK, [0; 3], [64, 64, 1]));
    assert_eq!(shape(3, 71, 0, 1), (S_OK, [512, 256, 1], [128, 64, 1]));
    assert_eq!(shape(4, 28, 0, 1), (S_OK, [32, 32, 16], [32, 32, 16]));
    assert_eq!(shape(2, 28, 0, 1), (S_OK, [16384, 1, 1], [16384, 1, 1]));
    assert_eq!(shape(3, 0, 3, 1).0, E_INVALIDARG);
    assert_eq!(shape(4, 28, 0, 2).0, E_INVALIDARG);
    assert_eq!(shape(1, 28, 0, 1).0, E_INVALIDARG);
}

/// Initialization answers S_OK then S_FALSE; the lock is off by default
/// and recursive when on; the deprecated pick agrees with the
/// suggestion.
#[test]
fn library_state_and_lock() {
    XGTerminateLibrary();
    assert_eq!(XGInitializeLibrary(), S_OK);
    assert_eq!(XGInitializeLibrary(), S_FALSE);
    assert_eq!(XGTerminateLibrary(), S_OK);
    assert_eq!(XGTerminateLibrary(), S_FALSE);
    XGSetHardwareVersion(5);
    assert_eq!(XGInitializeLibrary(), S_FALSE, "implicitly initialized");

    assert_eq!(XGEnterExclusiveLock(), 0);
    XGLeaveExclusiveLock();
    XGEnableExclusiveLocking(1);
    assert_eq!(XGEnterExclusiveLock(), 1);
    assert_eq!(XGEnterExclusiveLock(), 1, "recursive");
    let other = std::thread::spawn(|| {
        let started = std::time::Instant::now();
        assert_eq!(XGEnterExclusiveLock(), 1);
        XGLeaveExclusiveLock();
        started.elapsed()
    });
    std::thread::sleep(std::time::Duration::from_millis(50));
    XGLeaveExclusiveLock();
    XGLeaveExclusiveLock();
    assert!(other.join().unwrap() >= std::time::Duration::from_millis(40));
    XGEnableExclusiveLocking(0);

    assert_eq!(XGComputeOptimalSwizzleMode(3, 28, 64, 64, 1, 1, 8, 0), 5);
    assert_eq!(XGComputeOptimalSwizzleMode(3, 28, 64, 64, 1, 1, 0x20, 0), 27);
    assert_eq!(XGComputeOptimalSwizzleMode(3, 28, 64, 64, 1, 1, 8, MISC_TILED), 9);
    assert_eq!(XGComputeOptimalSwizzleMode(3, 40, 64, 64, 1, 1, 0x40, MISC_TILED), NO_MODE);
    assert_eq!(XGComputeOptimalSwizzleMode(1, 28, 64, 1, 1, 1, 0, 0), NO_MODE);
}

/// The title's calls: layout, then a copy in and out of each mip.
#[test]
fn layout_and_copies_through_the_object() {
    // 256x256 BC7, full chain, 64 KiB display mode.
    let c = create(&desc(256, 256, 0, 98, 0x10a));
    // SAFETY: plain data, filled by the call.
    let mut l: Box<LayoutOut> = Box::new(unsafe { std::mem::zeroed() });
    let get: extern "system" fn(This, *mut LayoutOut) -> HRESULT = slot(c, 2);
    assert_eq!(get(c, &mut *l), S_OK);
    assert_eq!(
        (l.size, l.alignment, l.mips, l.planes),
        (131072, 65536, 9, 1)
    );
    let p = &l.plane[0];
    assert_eq!((p.standard_mips, p.tail_mips, p.element_bytes), (1, 8, 16));
    assert_eq!((p.mips[0].offset, p.mips[0].pitch_bytes), (65536, 1024));
    assert_eq!((p.mips[1].offset, p.mips[1].in_tail), (32768, 1));
    // Every mip, in the tail or not, reports the surface's mode.
    assert!(p.mips[..9].iter().all(|m| m.swizzle == 10));

    type Into = extern "system" fn(This, *mut u8, u32, u32, *const u8, u32, u32) -> HRESULT;
    type From =
        extern "system" fn(This, *mut u8, u32, u32, u32, *const u8, u32, u32) -> HRESULT;
    let (into, from): (Into, From) = (slot(c, 8), slot(c, 9));
    let mut tiled = vec![0u8; l.size as usize];
    for mip in 0..9u32 {
        let m = &p.mips[mip as usize];
        let row = m.elements[0] * 16;
        let rows: Vec<u8> = (0..row * m.elements[1]).map(|i| (i ^ mip) as u8).collect();
        assert_eq!(
            into(c, tiled.as_mut_ptr(), 0, mip, rows.as_ptr(), row, 0),
            S_OK
        );
        let mut back = vec![0u8; rows.len()];
        assert_eq!(
            from(c, back.as_mut_ptr(), 0, mip, 0, tiled.as_ptr(), row, 0),
            S_OK
        );
        assert_eq!(back, rows, "mip {mip}");
    }
    // 0x50: one tile for the tail, one for mip 0.
    type Tiling = extern "system" fn(
        This,
        *mut u32,
        *mut PackedMips,
        *mut [u32; 3],
        *mut u32,
        u32,
        *mut SubresourceTiling,
    ) -> HRESULT;
    let tiling: Tiling = slot(c, 10);
    let (mut tiles, mut shape, mut n) = (0, [0; 3], 4);
    let mut packed = PackedMips {
        standard: 0,
        packed: 0,
        tiles: 0,
        start: 0,
    };
    let mut subs: Vec<SubresourceTiling> = (0..4)
        .map(|_| SubresourceTiling {
            width: 0,
            height: 0,
            depth: 0,
            start: 0,
        })
        .collect();
    assert_eq!(
        tiling(
            c,
            &mut tiles,
            &mut packed,
            &mut shape,
            &mut n,
            0,
            subs.as_mut_ptr()
        ),
        S_OK
    );
    assert_eq!(
        (tiles, packed.standard, packed.packed, packed.tiles),
        (2, 1, 8, 1)
    );
    assert_eq!((shape, n, subs[0].start), ([256, 256, 1], 1, 1));
    assert_eq!(release(c), 0);

    // 4 KiB modes have no 64 KiB tiling.
    let null = std::ptr::null_mut::<u8>();
    let c = create(&desc(256, 256, 0, 98, 0x105));
    assert_eq!(
        tiling(
            c,
            &mut tiles,
            null.cast(),
            null.cast(),
            null.cast(),
            0,
            null.cast()
        ),
        E_FAIL
    );
    assert_eq!(release(c), 0);
}

/// Modes GFX10 refuses: depth outside Z order, Z order for wide or
/// block-compressed elements, the 4 KiB render mode.
#[test]
fn refused_modes_fail() {
    let mut c = std::ptr::null_mut();
    let mut d = desc(64, 64, 1, 40, 0x105);
    d.flags = texture::ALLOW_DEPTH_STENCIL;
    for layout in [1 /* row major */, 0x105, 0x109, 0x119, 0x11b] {
        d.layout = layout;
        assert_eq!(
            XGCreateTextureComputer(&d, &mut c),
            E_INVALIDARG,
            "{layout:#x}"
        );
    }
    for layout in [0, 0x118] {
        d.layout = layout;
        let c = create(&d);
        slot::<extern "system" fn(This) -> u32>(c, 1)(c);
    }
    for format in [2, 71, 98] {
        let d = desc(64, 64, 1, format, 0x118);
        assert_eq!(
            XGCreateTextureComputer(&d, &mut c),
            E_INVALIDARG,
            "{format}"
        );
    }
    let d = desc(64, 64, 1, 28, 0x117);
    assert_eq!(XGCreateTextureComputer(&d, &mut c), E_INVALIDARG);
    // A 3D texture flagged for depth keeps its modes.
    let mut d = desc(64, 64, 1, 40, 0x105);
    (d.dimension, d.flags) = (TEXTURE_3D, texture::ALLOW_DEPTH_STENCIL);
    let c = create(&d);
    slot::<extern "system" fn(This) -> u32>(c, 1)(c);
}

#[test]
fn bad_descriptions_fail() {
    let mut c = std::ptr::null_mut();
    let bad = desc(256, 256, 1, 0, 0x10a);
    assert_eq!(XGCreateTextureComputer(&bad, &mut c), E_INVALIDARG);
    let bad = desc(256, 256, 1, 28, 0x103);
    assert_eq!(XGCreateTextureComputer(&bad, &mut c), E_INVALIDARG);
    assert_eq!(module().exports.len(), 20);
}
