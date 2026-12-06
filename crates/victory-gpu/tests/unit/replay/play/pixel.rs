use super::*;

#[test]
fn points_lie_in_viewports_of_the_pictures_shape() {
    let whole = |w: u32, h: u32| ([0.0, 0.0, w as f32, h as f32], (w, h));
    let picture = (3840, 2160);
    let (view, size) = whole(1920, 1080);
    assert_eq!(texel((3839, 2159), picture, view, size), Some((1919, 1079)));
    assert_eq!(texel((0, 0), picture, view, size), Some((0, 0)));
    let (view, size) = whole(2048, 2048);
    assert_eq!(texel((0, 0), picture, view, size), None);
    // A part of a larger target.
    let part = [0.0, 0.0, 1920.0, 1080.0];
    assert_eq!(
        texel((1920, 1080), picture, part, (3840, 2160)),
        Some((960, 540))
    );
    let beside = [1920.0, 0.0, 1920.0, 1080.0];
    assert_eq!(texel((1920, 1080), picture, beside, (1920, 1080)), None);
}

#[test]
fn texels_are_read() {
    assert_eq!(
        texel_text(41, &1.5f32.to_le_bytes()),
        "1.50000 [00, 00, c0, 3f]"
    );
    assert_eq!(
        texel_text(28, &[255, 0, 0, 51]),
        "1.00000 0.00000 0.00000 0.20000 [ff, 00, 00, 33]"
    );
    assert!(
        texel_text(10, &[0, 0x3C, 0, 0xBC, 0, 0, 0, 0x38])
            .starts_with("1.00000 -1.00000 0.00000 0.50000 ")
    );
    let v = 0x3C0u32 | 0x380 << 11 | 0x200 << 22;
    assert!(texel_text(26, &v.to_le_bytes()).starts_with("1.00000 0.50000 2.00000 "));
    assert_eq!(texel_text(42, &[1, 2, 3, 4]), "[01, 02, 03, 04]");
    // Too few bytes, or a format that is not read.
    assert_eq!(texel_text(41, &[1]), "[01]");
    assert_eq!(texel_text(98, &[1, 2]), "[01, 02]");
}

#[cfg(feature = "diagnostics")]
#[test]
fn depth_probe_reads_the_copied_plane_layout() {
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32G8X24_TYPELESS, DXGI_SAMPLE_DESC};

    let device = &crate::host::host().unwrap().device;
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: 2560,
        Height: 1440,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_R32G8X24_TYPELESS,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
        ..Default::default()
    };
    let (planes, _) = gpu::footprints(device, &desc, 0, 2);
    let depth = &planes[0].Footprint;
    let stencil = &planes[1].Footprint;
    assert_eq!(texel_bytes(depth.Format.0), 4);
    assert_eq!(depth_texel_offset(depth, 1076, 362), 362 * 10240 + 1076 * 4);
    assert_eq!(texel_bytes(stencil.Format.0), 1);
    assert_eq!(depth_texel_offset(stencil, 1076, 362), 362 * 2560 + 1076);
}

#[test]
fn an_indirect_draw_is_taken_apart() {
    let all = Cmd::Indirect {
        signature: 1,
        most: 8,
        args: 2,
        at: 100,
        count: 3,
        count_at: 4,
    };
    let one = Cmd::Indirect {
        signature: 1,
        most: 1,
        args: 2,
        at: 124,
        count: NONE,
        count_at: 0,
    };
    assert_eq!(part_of(&all, 2, 12), one);
}
