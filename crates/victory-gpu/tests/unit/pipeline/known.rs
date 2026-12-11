use super::*;

#[test]
fn a_state_comes_back_as_it_was() {
    let mut g = GraphicsState { sample_mask: 7, depth_bounds: true, depth_16_to_24: true, ..Default::default() };
    g.rasterizer.DepthBias = -3;
    g.rasterizer.SlopeScaledDepthBias = 1.25;
    g.blend.RenderTarget[3].RenderTargetWriteMask = 5;
    g.depth.StencilReadMask = 9;
    g.targets.NumRenderTargets = 2;
    g.targets.RTFormats[1] = DXGI_FORMAT_R8_UNORM;
    g.depth_format = DXGI_FORMAT_D32_FLOAT;
    g.names = vec![CString::new("POSITION").unwrap(), CString::new("T").unwrap()];
    g.inputs = g
        .names
        .iter()
        .enumerate()
        .map(|(n, name)| D3D12_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(name.as_ptr().cast()),
            SemanticIndex: n as u32,
            Format: DXGI_FORMAT_R32G32_FLOAT,
            InputSlot: 2,
            AlignedByteOffset: D3D12_APPEND_ALIGNED_ELEMENT,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA,
            InstanceDataStepRate: 4,
        })
        .collect();
    let mut bytes = Vec::new();
    g.put(&mut bytes);
    let back = GraphicsState::get(&bytes).expect("whole");
    assert_eq!(back.describe(), g.describe());
    assert!(GraphicsState::get(&bytes[..bytes.len() - 1]).is_none());
    assert!(GraphicsState::get(&bytes[..9]).is_none());
}

#[test]
fn streamed_records_match_whole_records_at_every_truncation() {
    let records: [&[u8]; 5] = [b"", b"abc", &[42; 173], b"", b"last"];
    let full: Vec<u8> = records.iter().flat_map(|r| {
        (r.len() as u32).to_le_bytes().into_iter().chain(r.iter().copied())
    }).chain(u32::MAX.to_le_bytes()).collect();
    for cap in [1, 4, 17, 256] {
        for len in 0..=full.len() {
            let mut end = 0;
            let want = records.iter().take_while(|r| {
                if end + 4 + r.len() > len { return false }
                end += 4 + r.len(); true
            }).count();
            let mut count = 0;
            let actual = scan_records(BufReader::with_capacity(cap, &full[..len]), len as u64, |i, row| {
                assert_eq!(i, count);
                assert_eq!(row, records[i]);
                count += 1;
            }).unwrap();
            assert_eq!((actual, count), (end as u64, want));
        }
    }
    // A short read of a length-validated record is an I/O error, not a
    // torn-tail offset that book() is allowed to truncate the file to.
    assert!(scan_records(BufReader::new(&full[..7]), 17, |_, _| ()).is_err());
}

#[test]
fn a_torn_end_is_not_read() {
    let dir = std::env::temp_dir().join(format!("victory-known-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut bytes = Vec::new();
    for n in 0..3u8 {
        bytes.extend(20u32.to_le_bytes());
        bytes.extend([n; 20]);
    }
    std::fs::write(dir.join(PIPELINES), &bytes[..bytes.len() - 5]).unwrap();
    assert_eq!(count(&dir), 2);
    assert_eq!(keys(&dir)[1], "01".repeat(16));
    assert_eq!(walk_pipelines(&dir, |_, _| ()).unwrap(), 48);
    let mut shader = vec![5u8];
    shader.extend([9; 32]);
    shader.extend(4u32.to_le_bytes());
    shader.extend([1, 2, 3, 4]);
    let one = shader.len() as u64;
    shader.extend_from_slice(&shader.clone()[..20]);
    std::fs::write(dir.join(SHADERS), &shader).unwrap();
    let mut seen = Vec::new();
    assert_eq!(walk_shaders(&dir, |stage, hash, at, len| seen.push((stage, hash[0], at, len))), one);
    assert_eq!(seen, [(5, 9, 37, 4)]);
    let _ = std::fs::remove_dir_all(&dir);
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("victory-known-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn what_waited_is_noted_against_the_files() {
    let dir = scratch("waited");
    let a = super::super::shader("pixel", b"known test a");
    let b = super::super::shader("pixel", b"known test b");
    let mut book = Book::new(dir.clone());
    book.note([1; 16], std::slice::from_ref(&a), None);
    book.note([2; 16], &[a.clone(), b.clone()], Some(&[7, 8]));
    book.note([2; 16], &[a.clone(), b.clone()], Some(&[7, 8]));
    book.note([3; 16], &[], None);
    assert!(book.take().is_none());
    let mut shader = vec![1u8];
    shader.extend(blake3::hash(&a.container).as_bytes());
    shader.extend((a.container.len() as u32).to_le_bytes());
    shader.extend(&a.container);
    std::fs::write(dir.join(SHADERS), &shader).unwrap();
    let mut entry = 17u32.to_le_bytes().to_vec();
    entry.extend([1; 16]);
    entry.push(0);
    std::fs::write(dir.join(PIPELINES), &entry).unwrap();
    let (keys, shaders) = read(&dir);
    book.read(keys, shaders);
    assert!(book.waiting.is_empty());
    let (_, new, added) = book.take().expect("one new pipeline");
    assert_eq!(added, 1);
    assert_eq!(new[0].len(), 37 + b.container.len());
    assert_eq!(&new[0][1..33], blake3::hash(&b.container).as_bytes());
    assert_eq!(&new[1][4..20], &[2; 16]);
    assert_eq!(&new[1][new[1].len() - 3..], &[1, 7, 8]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_torn_end_is_cut_before_anything_is_added() {
    let dir = scratch("cut");
    let mut bytes = Vec::new();
    for n in 0..2u8 {
        bytes.extend(20u32.to_le_bytes());
        bytes.extend([n; 20]);
    }
    std::fs::write(dir.join(PIPELINES), &bytes[..bytes.len() - 5]).unwrap();
    let c = super::super::shader("pixel", b"known test c");
    let mut book = Book::new(dir.clone());
    book.note([9; 16], &[c], None);
    let (known, shaders) = read(&dir);
    book.read(known, shaders);
    flush(&Mutex::new(book));
    assert_eq!(count(&dir), 2);
    assert_eq!(keys(&dir)[1], "09".repeat(16));
    assert_eq!(walk_shaders(&dir, |_, _, _, _| ()), 37 + 12);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn masked_pipelines_round_trip_and_backfill_from_early_list() {
    let dir = scratch("masked-backfill");
    let mesh = super::super::shader("mesh", b"fake mesh container");
    let pixel = super::super::shader("pixel", b"fake pixel container");
    let g = GraphicsState { sample_mask: 0xffff_ffff, ..Default::default() };
    let unmasked = super::super::make::Pending::new(vec![mesh.clone(), pixel.clone()], Some(Box::new(g.clone())));
    let masked = super::super::make::Pending::new(vec![mesh.clone(), pixel.masked()], Some(Box::new(g.clone())));
    assert_ne!(unmasked.key(), masked.key());

    // Write only the unmasked pipeline into known-pipelines.bin (simulating legacy runs).
    let mut gbytes = Vec::new();
    g.put(&mut gbytes);
    let mut book = Book::new(dir.clone());
    book.read(HashSet::new(), HashSet::new());
    let unmasked_id = parse_key16(unmasked.key()).unwrap();
    book.note(unmasked_id, &[mesh.clone(), pixel.clone()], Some(&gbytes));
    flush(&Mutex::new(book));
    assert_eq!(count(&dir), 1);

    // Put the masked key in early-pipelines.txt, backfill, and confirm idempotency.
    std::fs::write(dir.join("early-pipelines.txt"), format!("{}\n", masked.key())).unwrap();
    assert_eq!(record_early_masked(&dir), 1);
    assert_eq!(record_early_masked(&dir), 0);
    assert_eq!(count(&dir), 2);
    assert!(keys(&dir).iter().any(|k| k == masked.key()));

    // Recipes for the masked key must restore `masked == true` on the pixel shader only.
    let wanted: HashSet<String> = [masked.key().to_owned()].into_iter().collect();
    let recs = recipes(&dir, &wanted);
    assert_eq!(recs.len(), 1);
    let (rec_shaders, rec_g) = &recs[0];
    assert_eq!(rec_shaders.len(), 2);
    assert_eq!(rec_shaders[0].stage, "mesh");
    assert!(!rec_shaders[0].masked);
    assert_eq!(rec_shaders[1].stage, "pixel");
    assert!(rec_shaders[1].masked);
    assert_eq!(rec_g.as_ref().unwrap().describe(), g.describe());
    let _ = std::fs::remove_dir_all(&dir);
}
