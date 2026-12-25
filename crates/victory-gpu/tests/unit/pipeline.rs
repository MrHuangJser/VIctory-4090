/// `GetInformationX` (slot 0x58) fails for both of its types and leaves
/// the blob null, whatever the caller's pointer held.
#[test]
fn information_is_refused_with_a_null_blob() {
    type Info =
        extern "system" fn(super::This, u32, u64, *mut *mut std::ffi::c_void) -> super::HRESULT;
    // SAFETY: slot 0x58 holds `information_x`, of this signature.
    let info: Info = unsafe { std::mem::transmute(super::FUNCTIONS.0[0x58 / 8]) };
    for kind in [0, 1] {
        let mut blob = std::ptr::dangling_mut::<std::ffi::c_void>();
        assert_eq!(
            info(std::ptr::null(), kind, 0, &mut blob),
            crate::object::E_NOTIMPL
        );
        assert!(blob.is_null());
    }
    assert_eq!(
        info(std::ptr::null(), 0, 0, std::ptr::null_mut()),
        crate::object::E_NOTIMPL
    );
}

#[cfg(all(windows, feature = "diagnostics"))]
#[test]
fn skip_hashes_accepts_full_hashes_only() {
    assert!(super::parse_skip_hashes(" , ").is_empty());
    assert_eq!(
        super::parse_skip_hashes(" 0123456789ABCDEF, 0123456789abcde, xyz, 0011223344556677,"),
        ["0123456789abcdef", "0011223344556677"]
    );
}

use super::*;
use crate::object::{S_OK, slot};

/// The parts of a `VICTORY_DUMP_PSO` file: the 128-byte description, then
/// each (address, size, bytes).
fn dumped_parts(file: &[u8]) -> Vec<&[u8]> {
    let (mut parts, mut at) = (Vec::new(), 128);
    while at + 16 <= file.len() {
        let size = u64::from_le_bytes(file[at + 8..at + 16].try_into().unwrap()) as usize;
        parts.push(&file[at + 16..at + 16 + size]);
        at += 16 + size;
    }
    parts
}

/// The four parts of a program that does nothing (`s_endpgm`, one thread
/// to a group), made by hand, go into a container that reads back as one
/// compute program of that code.
#[test]
fn loose_parts_make_a_container_that_reads_back() {
    let code = 0xBF81_0000u32.to_le_bytes();
    // Registers (0x1c bytes): thread-group size 1 x 1 x 1 at +0x0c, flags at +0x12.
    let mut packet = vec![0u8; 0x1c];
    for axis in 0..3 {
        packet[0x0c + 2 * axis] = 1;
    }
    let hash = [0u8; 0x14];
    // Metadata: the header (0x403, its size less 0x14, code dwords, 0, 0x40, first
    // user data dword, no 0x41 record), then the 0x43 record that ends it.
    let mut meta = vec![0u8; 0x18 + 32];
    meta[0..4].copy_from_slice(&0x403u32.to_le_bytes());
    let size = meta.len() as u32 - 0x14;
    meta[4..8].copy_from_slice(&size.to_le_bytes());
    meta[8..12].copy_from_slice(&1u32.to_le_bytes());
    meta[20] = 0x40;
    meta[0x18] = 0x43;
    let container = fspx_container(&[(0, &packet), (1, &hash), (6, &code), (7, &meta)]);
    let c = victory_shader::Container::parse(&container).expect("a container");
    let part = c.part(victory_shader::FourCC::ACCC).expect("the ACCC part");
    let programs = victory_shader::native_programs(part.data).expect("reads as native programs");
    let [program] = programs.as_slice() else { panic!("{} programs", programs.len()) };
    assert_eq!(program.stage, victory_shader::HwStage::Cs);
    assert_eq!(program.code, code);
    // The same parts give the same container; another code another one.
    let again = fspx_container(&[(0, &packet), (1, &hash), (6, &code), (7, &meta)]);
    assert_eq!(container, again);
    let other = fspx_container(&[(0, &packet), (1, &hash), (6, &[0u8; 4]), (7, &meta)]);
    assert_ne!(container, other);
}

/// `VICTORY_TEST_PSO_DIR=<dir>` of `VICTORY_DUMP_PSO` files: every
/// `0x218-*.bin` goes into a container, which has to read as a compute
/// program and translate.
#[test]
#[ignore = "needs VICTORY_TEST_PSO_DIR"]
fn loose_compute_dumps_translate() {
    let Some(dir) = std::env::var_os("VICTORY_TEST_PSO_DIR") else { return };
    // A host with 32 lanes in a wave, as the run's GPU says.
    victory_shader::emit::set_host_max_wave(32);
    let (mut seen, mut read, mut translated) = (0, 0, 0);
    let mut errors = std::collections::BTreeMap::<String, u32>::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        if !entry.file_name().to_string_lossy().starts_with("0x218-") {
            continue;
        }
        let file = std::fs::read(entry.path()).unwrap();
        let parts = dumped_parts(&file);
        let [packet, hash, code, meta, ..] = parts.as_slice() else { continue };
        seen += 1;
        let container = fspx_container(&[(0, packet), (1, hash), (6, code), (7, meta)]);
        let c = victory_shader::Container::parse(&container).unwrap();
        let part = c.part(victory_shader::FourCC::ACCC).unwrap();
        match victory_shader::native_programs(part.data) {
            Ok(programs) if programs.len() == 1 => read += 1,
            other => {
                *errors.entry(format!("read: {:?}", other.err())).or_default() += 1;
                continue;
            }
        }
        match victory_shader::emit::translate(&container) {
            Ok(_) => translated += 1,
            Err(e) => *errors.entry(format!("translate: {e}")).or_default() += 1,
        }
    }
    eprintln!("{seen} dumps, {read} read, {translated} translated");
    for (what, n) in &errors {
        eprintln!("  {n:4} {what}");
    }
    assert!(seen > 0 && read == seen, "{seen} dumps, {read} read");
}

fn shaders(p: This) -> Vec<(&'static str, Vec<u8>)> {
    pipeline(p)
        .shaders
        .iter()
        .map(|s| (s.stage, s.container.clone()))
        .collect()
}

/// A compute pipeline's serialized parts, made up: an 8x4x2 group of
/// wave32 lanes, two code dwords, no resources (the metadata's records
/// end at once with the hash record).
fn compute_parts() -> [Vec<u8>; 4] {
    let mut packet = vec![0u8; 0x1c];
    for (i, n) in [8u16, 4, 2].into_iter().enumerate() {
        packet[0x0c + 2 * i..0x0e + 2 * i].copy_from_slice(&n.to_le_bytes());
    }
    packet[0x12..0x14].copy_from_slice(&(1u16 << 4).to_le_bytes());
    packet[0x14..0x18].copy_from_slice(&3u32.to_le_bytes());
    packet[0x18..0x1c].copy_from_slice(&0x90u32.to_le_bytes());
    let metadata = vec![7u8; 20];
    let code = [0xbf81_0000u32, 0xbf81_0000]
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .collect::<Vec<u8>>();
    let mut code_metadata = vec![0u8; 0x18 + 32];
    code_metadata[0..4].copy_from_slice(&0x403u32.to_le_bytes());
    code_metadata[4..8].copy_from_slice(&((0x18 + 32 - 0x14) as u32).to_le_bytes());
    code_metadata[8..12].copy_from_slice(&2u32.to_le_bytes());
    code_metadata[0x18] = 0x43;
    [packet, metadata, code, code_metadata]
}

/// The parts come back as the compiler's own containers carry them: the
/// translator's reader finds the same program in them.
#[test]
fn serialized_compute_parts_read_as_a_shader_container() {
    let parts = compute_parts();
    let container = fspx_container_parts([&parts[0], &parts[1], &parts[2], &parts[3]]);
    let c = victory_shader::Container::parse(&container).unwrap();
    assert_eq!(c.parts.len(), 1);
    let accc = c.part(victory_shader::FourCC::ACCC).unwrap();
    let programs = victory_shader::native_programs(accc.data).unwrap();
    assert_eq!(programs.len(), 1);
    let p = &programs[0];
    assert!(!p.wave64);
    assert_eq!(p.vgprs, 32);
    assert_eq!(p.code, parts[2]);
    match &p.io {
        victory_shader::native::StageIo::Cs(cs) => {
            assert_eq!(cs.threads, [8, 4, 2]);
            assert_eq!(cs.rsrc2, 0x90);
        }
        other => panic!("not a compute program: {other:?}"),
    }
}

/// `DeserializeComputePipelineStateX` makes a pipeline of that container;
/// one with a part missing or a program that does not read fails with
/// `out` null.
#[test]
fn serialized_compute_pipelines_load() {
    let parts = compute_parts();
    let stage = |code: &[u8], meta: &[u8]| DeserializedStage {
        code: code.as_ptr(),
        code_size: code.len(),
        metadata: meta.as_ptr(),
        metadata_size: meta.len(),
    };
    let desc = |cs| DeserializeCompute {
        root: std::ptr::null(),
        packet: parts[0].as_ptr(),
        packet_size: parts[0].len(),
        metadata: parts[1].as_ptr(),
        metadata_size: parts[1].len(),
        cs,
    };
    let mut p = std::ptr::dangling();
    let whole = desc(stage(&parts[2], &parts[3]));
    assert_eq!(
        load_compute(&whole, &PIPELINE_IIDS[0], &mut p),
        S_OK
    );
    let expected = fspx_container_parts([&parts[0], &parts[1], &parts[2], &parts[3]]);
    assert_eq!(shaders(p), [("compute", expected)]);
    assert_eq!(slot::<extern "system" fn(This) -> u32>(p, 0x10)(p), 0);

    let mut q = std::ptr::dangling();
    let no_code = desc(stage(&[], &parts[3]));
    assert_eq!(
        load_compute(&no_code, &PIPELINE_IIDS[0], &mut q),
        E_INVALIDARG
    );
    assert!(q.is_null());
    // The code's size disagrees with its metadata.
    let short = desc(stage(&parts[2][..4], &parts[3]));
    let mut r = std::ptr::dangling();
    assert_eq!(
        load_compute(&short, &PIPELINE_IIDS[0], &mut r),
        E_INVALIDARG
    );
    assert!(r.is_null());
}

/// Every `FSPX` blob in the title's FidelityFX upscaler, taken apart
/// into the parts a deserialize description holds and put back with
/// [`fspx_container`], reads as the same program as the blob itself.
/// `VICTORY_FFX_DLL` names the DLL (`amd_fidelityfx_upscaler_xbox.dll`).
#[test]
#[ignore = "needs the title's FidelityFX upscaler: set VICTORY_FFX_DLL"]
fn the_upscalers_serialized_pipelines_read_back() {
    let path = std::env::var_os("VICTORY_FFX_DLL").expect("VICTORY_FFX_DLL");
    let image = std::fs::read(path).unwrap();
    let le32 =
        |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize;
    let mut checked = 0;
    let mut at = 0;
    while let Some(found) = image[at..].windows(4).position(|w| w == b"FSPX") {
        let start = at + found;
        at = start + 4;
        let Some(blob) = image.get(start..start + le32(&image, start + 12)) else {
            continue;
        };
        let part = |kind: usize| {
            (0..le32(blob, 8))
                .map(|i| 16 + 16 * i)
                .find(|&e| le32(blob, e) == kind)
                .map(|e| {
                    let (offset, size) = (le32(blob, e + 4), le32(blob, e + 8));
                    &blob[offset..offset + size]
                })
        };
        let (Some(packet), Some(metadata), Some(code), Some(meta)) =
            (part(0), part(1), part(6), part(7))
        else {
            continue;
        };
        let original = victory_shader::native::fspx_program(blob).unwrap();
        let container = fspx_container_parts([packet, metadata, code, meta]);
        let back = victory_shader::native::fspx_program(&container[0x2c..]).unwrap();
        assert_eq!(
            format!("{back:?}"),
            format!("{original:?}"),
            "blob at {start:#x}"
        );
        checked += 1;
    }
    assert!(checked > 0, "no FSPX blob found");
    println!("{checked} serialized pipelines read back");
}

#[test]
fn pipelines_keep_their_shaders() {
    let (vs, ps) = ([1u8, 2, 3], [4u8; 5]);
    let none = || Bytecode {
        code: std::ptr::null(),
        size: 0,
    };
    let desc = GraphicsHead {
        root: std::ptr::null(),
        stages: [
            Bytecode {
                code: vs.as_ptr(),
                size: vs.len(),
            },
            Bytecode {
                code: ps.as_ptr(),
                size: ps.len(),
            },
            none(),
            none(),
            none(),
        ],
    };
    let mut p = std::ptr::null();
    assert_eq!(
        create_graphics(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut p),
        S_OK
    );
    assert_eq!(
        shaders(p),
        [("vertex", vs.to_vec()), ("pixel", ps.to_vec())]
    );
    // A second pipeline with the same pixel shader shares its container.
    let mut q = std::ptr::null();
    create_graphics(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut q);
    assert!(Arc::ptr_eq(
        &pipeline(p).shaders[1],
        &pipeline(q).shaders[1]
    ));
    assert_eq!(slot::<extern "system" fn(This) -> u32>(p, 0x10)(p), 0);
}

/// The stream layout the title builds (title+0x86f090): root
/// signature, five shader slots (the first a mesh shader), blend, sample
/// mask, rasterizer, depth-stencil 1, sample description, input layout,
/// topology, render target and depth formats: 0x2b0 bytes.
#[test]
fn streams_yield_their_shaders() {
    let (ms, ps) = ([9u8; 7], [4u8; 5]);
    let mut stream = vec![0u8; 0x2b0];
    let mut put = |at: usize, v: u64| stream[at..at + 8].copy_from_slice(&v.to_le_bytes());
    for (at, kind) in [
        (0x10, 24),
        (0x28, 2),
        (0x40, 3),
        (0x58, 4),
        (0x70, 5),
        (0x88, 8),
        (0x1d8, 9),
        (0x1e0, 10),
        (0x210, 21),
        (0x250, 17),
        (0x260, 12),
        (0x278, 14),
        (0x280, 15),
        (0x2a8, 16),
    ] {
        put(at, kind);
    }
    put(0x18, ms.as_ptr() as u64);
    put(0x20, ms.len() as u64);
    put(0x30, ps.as_ptr() as u64);
    put(0x38, ps.len() as u64);
    // Topology type 3 (triangles), one render target of format 28.
    put(0x278, 14 | 3 << 32);
    put(0x280, 15 | 28 << 32);
    put(0x2a0, 1 << 32);
    let desc = StreamDesc {
        size: stream.len(),
        stream: stream.as_ptr(),
    };
    let mut p = std::ptr::null();
    let hr = create_stream(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut p);
    assert_eq!(hr, S_OK);
    assert_eq!(shaders(p), [("mesh", ms.to_vec()), ("pixel", ps.to_vec())]);
    #[cfg(windows)]
    {
        let g = pipeline(p).host.graphics.as_deref().unwrap();
        assert_eq!(g.topology.0, 3);
        assert_eq!(
            (g.targets.NumRenderTargets, g.targets.RTFormats[0].0),
            (1, 28)
        );
    }
}

/// Wave 21 Track B: `Shader::release_dxil` drops the in-RAM DXIL bytecode
/// while preserving all hot metadata, and a subsequent `Shader::dxil_bytes`
/// transparently reloads identical bytes.
#[cfg(windows)]
#[test]
fn shader_release_dxil_frees_ram_and_reloads_identically() {
    let code = 0xBF81_0000u32.to_le_bytes();
    let mut packet = vec![0u8; 0x1c];
    for axis in 0..3 {
        packet[0x0c + 2 * axis] = 1;
    }
    let hash = [0u8; 0x14];
    let mut meta = vec![0u8; 0x18 + 32];
    meta[0..4].copy_from_slice(&0x403u32.to_le_bytes());
    let size = meta.len() as u32 - 0x14;
    meta[4..8].copy_from_slice(&size.to_le_bytes());
    meta[8..12].copy_from_slice(&1u32.to_le_bytes());
    meta[20] = 0x40;
    meta[0x18] = 0x43;
    let container = fspx_container(&[(0, &packet), (1, &hash), (6, &code), (7, &meta)]);
    let shader = Shader {
        stage: "compute",
        hash: "test-release-dxil".into(),
        container,
        ambient: None,
        mirror: None,
        masked: false,
        translated: std::sync::OnceLock::new(),
        masked_twin: std::sync::OnceLock::new(),
    };
    let initial = shader.dxil_bytes().expect("minimal compute shader translates");
    assert!(!initial.is_empty());
    let t = shader.translated().expect("translated");
    assert!(t.host.dxil.is_empty(), "host.dxil moved into Mutex<Option<Vec<u8>>>");
    assert!(t.dxil.lock().unwrap().is_some(), "dxil resident before release");
    shader.release_dxil();
    assert!(t.dxil.lock().unwrap().is_none(), "dxil released from RAM");
    let reloaded = shader.dxil_bytes().expect("reloads transparently after release");
    assert_eq!(reloaded, initial);
    assert!(
        t.dxil.lock().unwrap().is_none(),
        "reload must not re-pin dxil back into RAM"
    );
}

#[test]
fn r3_sun_tile_lean_compute_guard_matches_builtins_alias_and_env_override() {
    use super::sun_tile_lean_compute_guard_for;

    // Built-in `tiled_lighting_classify_cs` hashes trigger on compute stage only.
    assert!(sun_tile_lean_compute_guard_for("compute", "2f03a2df10503cef", None));
    assert!(sun_tile_lean_compute_guard_for("compute", "9991e29feaa26e3e", None));
    assert!(!sun_tile_lean_compute_guard_for("pixel", "2f03a2df10503cef", None));
    assert!(!sun_tile_lean_compute_guard_for("compute", "0123456789abcdef", None));

    // `VICTORY_LEAN_SHADERS` adds custom prefixes and recognizes the alias.
    assert!(sun_tile_lean_compute_guard_for(
        "compute",
        "deadbeef12345678",
        Some("tiled_lighting_classify_cs, deadbeef")
    ));
    assert!(sun_tile_lean_compute_guard_for(
        "pixel",
        "deadbeef12345678",
        Some("deadbeef")
    ));
    assert!(!sun_tile_lean_compute_guard_for(
        "compute",
        "cafebabe00000000",
        Some("deadbeef")
    ));

    // Explicit `0` / `none` / `off` disables even the built-in list for A/B testing.
    assert!(!sun_tile_lean_compute_guard_for("compute", "2f03a2df10503cef", Some("0")));
    assert!(!sun_tile_lean_compute_guard_for("compute", "9991e29feaa26e3e", Some("none")));
    assert!(!sun_tile_lean_compute_guard_for("compute", "2f03a2df10503cef", Some("OFF")));
}
