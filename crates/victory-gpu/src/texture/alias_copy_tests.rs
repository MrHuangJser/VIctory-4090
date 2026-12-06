use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

const WIDTH: u64 = 37;
const HEIGHT: u32 = 19;
const LEVELS: u16 = 3;
const LAYERS: u16 = 2;
const PARTS: usize = (LEVELS * LAYERS) as usize;

fn texture(
    device: &ID3D12Device,
    format: DXGI_FORMAT,
    flags: D3D12_RESOURCE_FLAGS,
) -> ID3D12Resource {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: WIDTH,
        Height: HEIGHT,
        DepthOrArraySize: LAYERS,
        MipLevels: LEVELS,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Flags: flags,
        ..Default::default()
    };
    let mut texture = None;
    unsafe {
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_DEFAULT,
                    ..Default::default()
                },
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut texture,
            )
            .unwrap();
    }
    texture.unwrap()
}

fn buffer(
    device: &ID3D12Device,
    heap: D3D12_HEAP_TYPE,
    bytes: u64,
    state: D3D12_RESOURCE_STATES,
    flags: D3D12_RESOURCE_FLAGS,
) -> ID3D12Resource {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    };
    let mut buffer = None;
    unsafe {
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: heap,
                    ..Default::default()
                },
                D3D12_HEAP_FLAG_NONE,
                &desc,
                state,
                None,
                &mut buffer,
            )
            .unwrap();
    }
    buffer.unwrap()
}

fn subresource(texture: &ID3D12Resource, index: usize) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: index as u32,
        },
    }
}

fn placed(
    buffer: &ID3D12Resource,
    row: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        pResource: unsafe { std::mem::transmute_copy(buffer) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: *row,
        },
    }
}

/// Every word a different one, the first few the edges of the shared
/// exponent format (exponent 0 and 31, all mantissas set, the top bit).
fn word(part: usize, texel: usize) -> u32 {
    const EDGES: [u32; 8] = [
        0,
        u32::MAX,
        0xf800_0000,
        0x07ff_ffff,
        0x8000_0000,
        0x0000_01ff,
        0x0003_fe00,
        0x07fc_0000,
    ];
    if part == 0 && texel < EDGES.len() {
        return EDGES[texel];
    }
    let mut x = (part as u64) << 32 | texel as u64;
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    (x ^ (x >> 31)) as u32
}

/// Fills a `written` texture with [`word`]s, copies it into a `read`
/// one as [`super::alias`] does, straight across or through a buffer,
/// and reads every level and layer of the result back.
fn copied(
    written: (DXGI_FORMAT, D3D12_RESOURCE_FLAGS),
    read: (DXGI_FORMAT, D3D12_RESOURCE_FLAGS),
    direct: bool,
) -> Vec<Vec<u32>> {
    let host = crate::host::host().unwrap();
    let device = &host.device;
    let from = texture(device, written.0, written.1);
    let to = texture(device, read.0, read.1);
    let mut rows = [[D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); PARTS]; 2];
    let mut bytes = [0u64; 2];
    unsafe {
        for (i, texture) in [&from, &to].into_iter().enumerate() {
            device.GetCopyableFootprints(
                &texture.GetDesc(),
                0,
                PARTS as u32,
                0,
                Some(rows[i].as_mut_ptr()),
                None,
                None,
                Some(&mut bytes[i]),
            );
        }
    }
    assert_eq!(bytes[0], bytes[1]);
    for (a, b) in rows[0].iter().zip(&rows[1]) {
        assert_eq!(a.Offset, b.Offset);
        let (a, b) = (a.Footprint, b.Footprint);
        assert_eq!((a.Width, a.Height, a.RowPitch), (b.Width, b.Height, b.RowPitch));
    }
    let rows = rows[0];
    let bytes = bytes[0];
    let upload = buffer(device, D3D12_HEAP_TYPE_UPLOAD, bytes, D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_FLAG_NONE);
    let back = buffer(device, D3D12_HEAP_TYPE_READBACK, bytes, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_FLAG_NONE);
    let between = buffer(device, D3D12_HEAP_TYPE_DEFAULT, bytes, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    unsafe {
        let mut data = std::ptr::null_mut();
        upload.Map(0, None, Some(&mut data)).unwrap();
        for (part, row) in rows.iter().enumerate() {
            let f = row.Footprint;
            for y in 0..f.Height as usize {
                let line = data.cast::<u8>().add(row.Offset as usize + y * f.RowPitch as usize).cast::<u32>();
                for x in 0..f.Width as usize {
                    line.add(x).write_unaligned(word(part, y * f.Width as usize + x));
                }
            }
        }
        upload.Unmap(0, None);
    }
    let list = host.new_list().unwrap();
    let cmds = &list.list;
    let (copy_dest, copy_source, common) = (
        D3D12_RESOURCE_STATE_COPY_DEST,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COMMON,
    );
    unsafe {
        for (part, row) in rows.iter().enumerate() {
            cmds.CopyTextureRegion(&subresource(&from, part), 0, 0, 0, &placed(&upload, row), None);
        }
        cmds.ResourceBarrier(&[crate::host::transition(&from, copy_dest, copy_source)]);
        if direct {
            for part in 0..PARTS {
                cmds.CopyTextureRegion(&subresource(&to, part), 0, 0, 0, &subresource(&from, part), None);
            }
        } else {
            cmds.ResourceBarrier(&[crate::host::transition(&between, common, copy_dest)]);
            for (part, row) in rows.iter().enumerate() {
                cmds.CopyTextureRegion(&placed(&between, row), 0, 0, 0, &subresource(&from, part), None);
            }
            cmds.ResourceBarrier(&[crate::host::transition(&between, copy_dest, copy_source)]);
            for (part, row) in rows.iter().enumerate() {
                cmds.CopyTextureRegion(&subresource(&to, part), 0, 0, 0, &placed(&between, row), None);
            }
        }
        cmds.ResourceBarrier(&[crate::host::transition(&to, copy_dest, copy_source)]);
        for (part, row) in rows.iter().enumerate() {
            cmds.CopyTextureRegion(&placed(&back, row), 0, 0, 0, &subresource(&to, part), None);
        }
    }
    list.close();
    host.execute(&[&list]);
    unsafe { device.GetDeviceRemovedReason().unwrap() };
    let mut parts = Vec::new();
    unsafe {
        let mut data = std::ptr::null_mut();
        back.Map(0, Some(&D3D12_RANGE { Begin: 0, End: bytes as usize }), Some(&mut data)).unwrap();
        for row in &rows {
            let f = row.Footprint;
            let mut words = Vec::new();
            for y in 0..f.Height as usize {
                let line = data.cast::<u8>().add(row.Offset as usize + y * f.RowPitch as usize).cast::<u32>();
                words.extend((0..f.Width as usize).map(|x| line.add(x).read_unaligned()));
            }
            parts.push(words);
        }
        back.Unmap(0, None);
    }
    parts
}

/// A copy straight across between the alias formats must leave the
/// same bits as the copy through a buffer, in both directions, from a
/// texture the host writes as a render target or with a shader too.
#[test]
fn a_direct_alias_copy_keeps_every_bit() {
    if crate::host::host().is_none() {
        eprintln!("skipping alias copy readback: no D3D12 device");
        return;
    }
    let none = D3D12_RESOURCE_FLAG_NONE;
    let shared = DXGI_FORMAT_R9G9B9E5_SHAREDEXP;
    let cases = [
        ((DXGI_FORMAT_R32_UINT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS), (shared, none)),
        ((DXGI_FORMAT_R32_UINT, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET), (shared, none)),
        ((DXGI_FORMAT_R32_SINT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS), (shared, none)),
        ((shared, none), (DXGI_FORMAT_R32_UINT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS)),
        ((shared, none), (DXGI_FORMAT_R32_UINT, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET)),
        ((shared, none), (DXGI_FORMAT_R32_SINT, none)),
    ];
    for (written, read) in cases {
        let direct = copied(written, read, true);
        let through = copied(written, read, false);
        let mut texels = 0;
        for (part, (direct, through)) in direct.iter().zip(&through).enumerate() {
            for (texel, (&d, &t)) in direct.iter().zip(through).enumerate() {
                let want = word(part, texel);
                assert_eq!(t, want, "through a buffer, {written:?} to {read:?}, part {part} texel {texel}");
                assert_eq!(d, want, "straight across, {written:?} to {read:?}, part {part} texel {texel}");
            }
            texels += direct.len();
        }
        assert_eq!(texels, (37 * 19 + 18 * 9 + 9 * 4) * LAYERS as usize);
    }
}
