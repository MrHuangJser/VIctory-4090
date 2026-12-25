use super::*;

fn shader() -> HostShader {
    HostShader {
        stage: HwStage::Ps,
        dxil: b"DXBC and the rest".to_vec(),
        user_data: vec![UserData {
            index: 8,
            slot: 1,
            root: RootType::Table,
            dword: 0,
        }],
        samplers: vec![[0x400, 0xc0_0000, 0x18f0_0000, 0]],
        static_samplers: vec![StaticSampler::from_words([
            0x400,
            0xc0_0000,
            0x18f0_0000,
            0,
        ])],
        root_cbvs: vec![2],
        root_srvs: vec![0, 3],
        root_uavs: vec![1],
        root_indexed_views: vec![RootIndexedView {
            table_slot: 1,
            constant_slot: 2,
            constant_dword: 3,
            byte_offset: 32,
            shift: 5,
        }],
        tlas_srvs: vec![(232, 1, 16)],
        promoted_cbvs: vec![(200, 1, 2)],
        promoted_srvs: vec![(200, 1, 3, 4096)],
        promoted_table_srvs: vec![(0, 1, 4, 2)],
        promoted_bundle: 0,
        promoted_samplers: vec![(0, 2, 1, 4)],
        promoted_table_uavs: vec![(0, 1, 5, 11)],
        raw_uav_shift_base: 1,
        packed_shifts: false,
    }
}

#[test]
fn unset_and_empty_settings_do_not_reuse_a_cached_translation() {
    let dir = tempfile::tempdir().unwrap();
    let cache = Cache::open(dir.path()).unwrap();
    let runs = AtomicU64::new(0);
    let mut outputs = Vec::new();
    for setting in [Some(""), None, Some("skip-one"), None, Some("")] {
        let mut input = b"setting".to_vec();
        append_setting_value(&mut input, setting.map(std::ffi::OsStr::new));
        let build = blake3::hash(&input);
        let result = cached(&cache, build.as_bytes(), b"synthetic", |_| {
            runs.fetch_add(1, Ordering::Relaxed);
            let mut value = shader();
            value.dxil.push(match setting { None => 0, Some("") => 1, _ => 2 });
            Ok(value)
        }).unwrap();
        outputs.push(*result.dxil.last().unwrap());
    }
    assert_eq!(outputs, [1, 0, 2, 0, 1]);
    assert_eq!(runs.load(Ordering::Relaxed), 3);
}

#[test]
fn nv06_linked_pixel_mask_cache_identity() {
    let base = [7u8; 32];

    let linked = MeshLink::Pixel { masked: false };
    let linked_masked = MeshLink::Pixel { masked: true };
    let depth_only = MeshLink::Mesh(None);
    let paired_a = MeshLink::Mesh(Some(b"synthetic pixel A"));
    let paired_b = MeshLink::Mesh(Some(b"synthetic pixel B"));

    assert!(!variant_masked(None, false));
    assert!(variant_masked(None, true));
    assert!(!variant_masked(Some(&linked), false));
    assert!(variant_masked(Some(&linked_masked), false));
    assert!(!variant_masked(Some(&depth_only), false));

    let keys = [
        variant_key(base, None, false),
        variant_key(base, None, true),
        variant_key(base, Some(&linked), false),
        variant_key(base, Some(&linked_masked), false),
        variant_key(base, Some(&depth_only), false),
        variant_key(base, Some(&paired_a), false),
        variant_key(base, Some(&paired_b), false),
    ];

    let distinct: std::collections::HashSet<_> =
        keys.iter().collect();

    assert_eq!(distinct.len(), keys.len());
    assert_eq!(keys[0], base);

    // Existing linked-pixel cache keys remain unchanged.
    let mut hash = blake3::Hasher::new();
    hash.update(&base);
    hash.update(b"linked pixel");
    assert_eq!(keys[2], *hash.finalize().as_bytes());

    // The linked and masked modes compose into a distinct key.
    let mut hash = blake3::Hasher::new();
    hash.update(&keys[2]);
    hash.update(b"pixel-mask");
    assert_eq!(keys[3], *hash.finalize().as_bytes());

    assert_eq!(
        keys[3],
        variant_key(base, Some(&linked_masked), true)
    );
}

#[test]
fn translations_come_back_from_the_cache() {
    let dir = tempfile::tempdir().unwrap();
    let cache = Cache::open(dir.path()).unwrap();
    let build = [7u8; 32];
    let container = b"a console container".as_slice();
    let runs = AtomicU64::new(0);
    let translate = |_: &[u8]| {
        runs.fetch_add(1, Ordering::Relaxed);
        Ok(shader())
    };
    assert_eq!(cached(&cache, &build, container, translate), Ok(shader()));
    assert_eq!(cached(&cache, &build, container, translate), Ok(shader()));
    assert_eq!(runs.load(Ordering::Relaxed), 1, "the second came from disk");

    // Another build translates again.
    assert_eq!(cached(&cache, &[8; 32], container, translate), Ok(shader()));
    assert_eq!(runs.load(Ordering::Relaxed), 2);

    // A damaged entry is a miss, translated and stored again.
    for e in walk(dir.path()) {
        std::fs::write(e, b"VSH1 broken").unwrap();
    }
    assert_eq!(cached(&cache, &build, container, translate), Ok(shader()));
    assert_eq!(runs.load(Ordering::Relaxed), 3);
    assert_eq!(cached(&cache, &build, container, translate), Ok(shader()));
    assert_eq!(runs.load(Ordering::Relaxed), 3);

    // Failures are not stored.
    let fail = |_: &[u8]| Err::<HostShader, _>("unsupported".to_owned());
    assert!(cached(&cache, &build, b"other", fail).is_err());
}

/// No more than the limit translate at once, and every one gets a turn.
#[test]
fn turns_hold_the_limit() {
    use std::sync::atomic::AtomicU32;
    let turns = &Turns::new(3);
    let (now, most) = (&AtomicU32::new(0), &AtomicU32::new(0));
    std::thread::scope(|s| {
        for _ in 0..12 {
            s.spawn(move || {
                for _ in 0..20 {
                    let _turn = turns.take();
                    most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    std::thread::yield_now();
                    now.fetch_sub(1, Ordering::SeqCst);
                }
            });
        }
    });
    assert!((1..=3).contains(&most.load(Ordering::SeqCst)));
    assert_eq!(*turns.busy.lock().unwrap(), 0);
    assert_eq!(Turns::new(0).limit, 1);
}

#[test]
fn unreplaceable_cache_entry_still_yields_the_translation() {
    let dir = tempfile::tempdir().unwrap();
    let cache = Cache::open(dir.path()).unwrap();
    let build = [7; 32];
    let container = b"synthetic shader";
    assert_eq!(cached(&cache, &build, container, |_| Ok(shader())), Ok(shader()));
    let path = walk(dir.path()).pop().expect("published cache entry");
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    let runs = AtomicU64::new(0);
    assert_eq!(cached(&cache, &build, container, |_| {
        runs.fetch_add(1, Ordering::Relaxed);
        Ok(shader())
    }), Ok(shader()));
    assert_eq!(runs.load(Ordering::Relaxed), 1);
    assert!(path.is_dir());
    assert!(walk(dir.path()).is_empty());
}

fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        if e.path().is_dir() {
            files.extend(walk(&e.path()));
        } else {
            files.push(e.path());
        }
    }
    files
}

#[test]
fn encoded_size_matches_large_and_empty_records() {
    let key = [0x3cu8; 32];
    let mut large = shader();
    large.dxil = vec![0x5a; 1 << 20];
    large.user_data = (0..513).map(|_| shader().user_data.remove(0)).collect();
    large.samplers = vec![[1, 2, 3, 4]; 257];
    large.root_indexed_views = (0..513).map(|_| shader().root_indexed_views.remove(0)).collect();
    let encoded = encode(&large, &key);
    assert_eq!(encoded.len(), encoded_len(&large));
    assert_eq!(decode(&encoded, &key), Some(large));

    let mut empty = shader();
    empty.dxil.clear();
    empty.user_data.clear();
    empty.samplers.clear();
    empty.static_samplers.clear();
    empty.root_cbvs.clear();
    empty.root_srvs.clear();
    empty.root_uavs.clear();
    empty.root_indexed_views.clear();
    empty.tlas_srvs.clear();
    empty.promoted_cbvs.clear();
    empty.promoted_srvs.clear();
    empty.promoted_table_srvs.clear();
    empty.promoted_bundle = 0;
    empty.promoted_samplers.clear();
    empty.promoted_table_uavs.clear();
    empty.raw_uav_shift_base = 0;
    empty.packed_shifts = false;
    assert_eq!(encoded_len(&empty), HEADER_LEN + 40 + 32);
    let empty_encoded = encode(&empty, &key);
    assert_eq!(empty_encoded.len(), encoded_len(&empty));
    assert_eq!(decode(&empty_encoded, &key), Some(empty));
}

#[test]
fn impossible_record_counts_and_all_truncated_prefixes_are_rejected() {
    let key = [0x55u8; 32];
    let s = shader();
    let bytes = encode(&s, &key);
    let user = HEADER_LEN + 8 + s.dxil.len();
    let samplers = user + 4 + 16 * s.user_data.len();
    let static_samplers = samplers + 4 + 16 * s.samplers.len();
    let indexed = static_samplers + 4 + 40 * s.static_samplers.len()
        + 12 + s.root_cbvs.len() + s.root_srvs.len() + s.root_uavs.len();
    for offset in [user, samplers, static_samplers, indexed] {
        let mut corrupt = bytes.clone();
        corrupt[offset..offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        // Re-sign the corrupt body so we exercise count-bound rejection directly too.
        let mac = entry_mac(&key, &corrupt[HEADER_LEN..]);
        corrupt[4..HEADER_LEN].copy_from_slice(&mac);
        assert_eq!(decode(&corrupt, &key), None, "count at {offset}");
    }
    for end in 0..bytes.len() {
        assert_eq!(decode(&bytes[..end], &key), None, "truncation at {end}");
    }
    assert_eq!(decode(&bytes, &key), Some(s));
}

#[test]
fn entries_round_trip_and_reject_damage_and_wrong_key() {
    let key = [0x11u8; 32];
    let other_key = [0x22u8; 32];
    let bytes = encode(&shader(), &key);
    assert_eq!(decode(&bytes, &key), Some(shader()));
    assert_eq!(decode(&bytes, &other_key), None, "VSH5 must bind entry to key");
    let mut flipped = bytes.clone();
    flipped[HEADER_LEN] ^= 1;
    assert_eq!(decode(&flipped, &key), None, "body tamper must fail MAC");
    assert_eq!(decode(&bytes[..bytes.len() - 1], &key), None);
    assert_eq!(decode(&[bytes.as_slice(), &[0]].concat(), &key), None);
    assert_eq!(decode(b"VSH1", &key), None);
    assert_eq!(decode(b"VSH0", &key), None);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("entry.bin");
    std::fs::write(&path, &bytes).unwrap();
    assert_eq!(read_cached_shader(&path, &key), Some(shader().dxil));
    assert_eq!(read_cached_shader(&path, &other_key), None);
}

/// Toggling `VICTORY_BVH_NO_HIT` or `VICTORY_BVH_BUILDER` separates the
/// shader cache key so no-hit translations never collide with full BVH
/// traversal translations.
#[test]
fn bvh_no_hit_changes_the_shader_cache_key() {
    const CHILD: &str = "VICTORY_CACHE_BVH_NO_HIT_KEY_CHILD";
    if std::env::var_os(CHILD).is_some() {
        println!("\nbvh-cache-key={}", blake3::Hash::from_bytes(build()));
        return;
    }
    let key = |no_hit: Option<&str>, builder: Option<&str>| {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "bvh_no_hit_changes_the_shader_cache_key",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .env_remove("VICTORY_BVH_NO_HIT")
        .env_remove("VICTORY_BVH_BUILDER");
        if let Some(v) = no_hit {
            cmd.env("VICTORY_BVH_NO_HIT", v);
        }
        if let Some(v) = builder {
            cmd.env("VICTORY_BVH_BUILDER", v);
        }
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .find_map(|line| line.split_once("bvh-cache-key=").map(|(_, k)| k.to_owned()))
            .expect("child printed its cache key")
    };
    let default_key = key(None, None);
    let disabled = key(Some("0"), None);
    let builder_on = key(None, Some("1"));
    let builder_overrides_no_hit = key(Some("1"), Some("1"));
    let opt_in_on = key(Some("1"), None);
    let opt_in_builder_off = key(Some("1"), Some("0"));
    assert_eq!(default_key, disabled, "default is off and matches VICTORY_BVH_NO_HIT=0");
    assert_eq!(default_key, builder_on, "default shares key with VICTORY_BVH_BUILDER=1");
    assert_eq!(
        default_key, builder_overrides_no_hit,
        "VICTORY_BVH_BUILDER=1 disables VICTORY_BVH_NO_HIT=1"
    );
    assert_eq!(opt_in_on, opt_in_builder_off, "opt-in no-hit shares one key");
    assert_ne!(default_key, opt_in_on, "VICTORY_BVH_NO_HIT=1 must use a distinct key");
}

/// Every switch the translator reads (`victory_shader::emit::SWITCHES`,
/// gathered from its sources at build time) is in the key by name
/// ([`KEYED`]), in it another way, or changes no translation. A new one
/// that is none of these fails here instead of being served translations
/// made without it.
#[test]
fn every_switch_of_the_translator_is_in_the_key() {
    // `loop_limit`, `group_sync`, `early_depth`, `shader_opt`, `bvh_no_hit` (which reads
    // `VICTORY_BVH_BUILDER` too), and `host_settings` (`host_rdna`).
    const ELSEWHERE: &[&str] = &[
        "VICTORY_SHADER_LOOP_LIMIT",
        "VICTORY_GROUP_SYNC",
        "VICTORY_EARLY_DEPTH",
        "VICTORY_NAN_SCRUB",
        "VICTORY_SHADER_OPT",
        "VICTORY_BVH_NO_HIT",
        "VICTORY_BVH_BUILDER",
        "VICTORY_RDNA_FLOAT",
        // #404: keyed only when on, beside VICTORY_BVH_NO_HIT.
        "VICTORY_PORT_CBV",
        // Keyed only when on, likewise.
        "VICTORY_HW_RT",
        // Keyed only when non-zero, likewise.
        "VICTORY_FAST_FLOAT",
        // Keyed semantically when active (`raw_views() == 0`).
        "VICTORY_HEAP_CBV_RAW",
        "VICTORY_TBUF_BRANCHLESS",
        // Keyed semantically (default on in production).
        "VICTORY_MESH_SINGLE_EMIT",
        "VICTORY_SPINE_HANDLE_CACHE",
        // Keyed semantically (default on in production, `=0` disables).
        "VICTORY_QUAD_HELPER",
    ];
    // What it says or writes out beside a translation, the host it is told
    // of (`host_settings` holds what it learns of it), and where its tools are.
    // (Test-only files are excluded by `victory-shader/build.rs`, so test-only
    // switches no longer appear in `SWITCHES`.)
    const NOT_TRANSLATION: &[&str] = &[
        "VICTORY_WAVE_WHY",
        "VICTORY_FOLD_DUMP",
        "VICTORY_DESC_WHY",
        "VICTORY_SHADER_CENSUS",
        "VICTORY_ADAPTER",
        "VICTORY_WARP",
        "VICTORY_D3D12_DEBUG",
        "VICTORY_DXIL",
        "VICTORY_SHADER_SOURCE_HASH",
        "VICTORY_SHADER_SWITCHES",
        // Hardware RT's lifting: why a query stayed a software walk.
        "VICTORY_HW_RT_WHY",
    ];
    let read: Vec<&str> = victory_shader::emit::SWITCHES.split(',').filter(|s| !s.is_empty()).collect();
    assert!(read.contains(&"VICTORY_WAVE_WIDE"), "the translator's switches are listed: {read:?}");
    let unkeyed: Vec<&str> = read
        .iter()
        .copied()
        .filter(|s| !KEYED.contains(s) && !ELSEWHERE.contains(s) && !NOT_TRANSLATION.contains(s))
        .collect();
    assert!(unkeyed.is_empty(), "switches the translator reads that the shader cache's key leaves out: {unkeyed:?}");
    // And no name above is one the translator no longer reads.
    for name in KEYED.iter().chain(ELSEWHERE).chain(NOT_TRANSLATION) {
        assert!(read.contains(name), "{name} is not read by the translator any more");
    }
}

/// The key of a run with `vars` set (and the other names of `clear`
/// unset), from a process of its own: the key is made once a process.
fn key_with(test: &str, clear: &[&str], vars: &[(&str, &str)]) -> String {
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args([test, "--nocapture", "--test-threads=1"]).env(KEY_CHILD, "1");
    for name in clear {
        cmd.env_remove(name);
    }
    for (name, value) in vars {
        cmd.env(name, value);
    }
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .find_map(|line| line.split_once("cache-key-of-child=").map(|(_, k)| k.to_owned()))
        .expect("child printed its cache key")
}

const KEY_CHILD: &str = "VICTORY_CACHE_KEY_CHILD";

/// `victory play` sets `VICTORY_BVH_MISS=1` in every run, and the menu's
/// RAY TRACING sets `VICTORY_BVH_BUILDER=1` beside it, which turns the
/// misses off in the translator. The two runs had one key: each was
/// served the other's translations.
#[test]
fn the_builder_beside_bvh_miss_changes_the_shader_cache_key() {
    const ME: &str = "the_builder_beside_bvh_miss_changes_the_shader_cache_key";
    if std::env::var_os(KEY_CHILD).is_some() {
        println!("\ncache-key-of-child={}", blake3::Hash::from_bytes(build()));
        return;
    }
    let clear = ["VICTORY_BVH_MISS", "VICTORY_BVH_BUILDER", "VICTORY_BVH_NO_HIT"];
    let miss = key_with(ME, &clear, &[("VICTORY_BVH_MISS", "1")]);
    let miss_and_builder = key_with(ME, &clear, &[("VICTORY_BVH_MISS", "1"), ("VICTORY_BVH_BUILDER", "1")]);
    let miss_builder_off = key_with(ME, &clear, &[("VICTORY_BVH_MISS", "1"), ("VICTORY_BVH_BUILDER", "0")]);
    let neither = key_with(ME, &clear, &[]);
    let builder_alone = key_with(ME, &clear, &[("VICTORY_BVH_BUILDER", "1")]);
    assert_ne!(miss, miss_and_builder, "rays that miss every node and rays that walk are two translations");
    assert_eq!(miss, miss_builder_off, "a builder that is off changes nothing");
    assert_ne!(miss, neither);
    assert_eq!(neither, builder_alone, "without the switch the builder changes no translation");
}

#[test]
fn semantic_defaults_and_diagnostics_do_not_bust_cache_or_fingerprint() {
    const ME: &str = "semantic_defaults_and_diagnostics_do_not_bust_cache_or_fingerprint";
    if std::env::var_os(KEY_CHILD).is_some() {
        let key = blake3::Hash::from_bytes(build());
        let fp = blake3::hash(&victory_shader::emit::translation_fingerprint());
        println!("\ncache-key-of-child={key}:{fp}");
        return;
    }
    let clear = [
        "VICTORY_FAST_FLOAT",
        "VICTORY_NAN_SCRUB",
        "VICTORY_EARLY_DEPTH",
        "VICTORY_HEAP_CBV_RAW",
        "VICTORY_TBUF_BRANCHLESS",
        "VICTORY_MESH_SINGLE_EMIT",
        "VICTORY_SPINE_HANDLE_CACHE",
        "VICTORY_ADAPTER",
        "VICTORY_WAVE_WHY",
        "VICTORY_SHADER_CENSUS",
        "VICTORY_HW_RT_WHY",
    ];
    let base = key_with(ME, &clear, &[]);
    let with_diag = key_with(
        ME,
        &clear,
        &[
            ("VICTORY_ADAPTER", "RTX 4090 D"),
            ("VICTORY_WAVE_WHY", "1"),
            ("VICTORY_SHADER_CENSUS", "1"),
            ("VICTORY_HW_RT_WHY", "1"),
        ],
    );
    assert_eq!(base, with_diag, "diagnostic and adapter switches must not change cache key or fingerprint");

    // `victory-shader` is compiled as a non-test dependency here, so its
    // production defaults (`NAN_SCRUB=1`, `EARLY_DEPTH=1`, `FAST_FLOAT=188`)
    // are active: unset and explicit default values MUST hash identically.
    let nan_one = key_with(ME, &clear, &[("VICTORY_NAN_SCRUB", "1")]);
    let nan_zero = key_with(ME, &clear, &[("VICTORY_NAN_SCRUB", "0")]);
    assert_eq!(base, nan_one, "unset and explicit NAN_SCRUB=1 must share one key");
    assert_ne!(base, nan_zero, "disabling NAN_SCRUB must produce a distinct key");

    let early_one = key_with(ME, &clear, &[("VICTORY_EARLY_DEPTH", "1")]);
    let early_zero = key_with(ME, &clear, &[("VICTORY_EARLY_DEPTH", "0")]);
    assert_eq!(base, early_one, "unset and explicit EARLY_DEPTH=1 must share one key");
    assert_ne!(base, early_zero, "disabling EARLY_DEPTH must produce a distinct key");

    let ff_dec = key_with(ME, &clear, &[("VICTORY_FAST_FLOAT", "188")]);
    let ff_hex = key_with(ME, &clear, &[("VICTORY_FAST_FLOAT", "0xbc")]);
    let ff_zero = key_with(ME, &clear, &[("VICTORY_FAST_FLOAT", "0")]);
    assert_eq!(base, ff_dec, "unset and explicit FAST_FLOAT=188 must share one key");
    assert_eq!(ff_dec, ff_hex, "equivalent decimal and hex FAST_FLOAT masks must share one key");
    assert_ne!(base, ff_zero, "Safe-preset FAST_FLOAT=0 must produce a distinct key");

    let cbv_raw_one = key_with(ME, &clear, &[("VICTORY_HEAP_CBV_RAW", "1")]);
    let cbv_raw_zero = key_with(ME, &clear, &[("VICTORY_HEAP_CBV_RAW", "0")]);
    assert_eq!(base, cbv_raw_zero, "unset and explicit HEAP_CBV_RAW=0 must share one key");
    assert_ne!(base, cbv_raw_one, "enabling HEAP_CBV_RAW=1 must produce a distinct key");

    let tbuf_one = key_with(ME, &clear, &[("VICTORY_TBUF_BRANCHLESS", "1")]);
    let tbuf_zero = key_with(ME, &clear, &[("VICTORY_TBUF_BRANCHLESS", "0")]);
    assert_eq!(base, tbuf_one, "unset and explicit TBUF_BRANCHLESS=1 must share one key");
    assert_ne!(base, tbuf_zero, "disabling TBUF_BRANCHLESS=0 must produce a distinct key");

    let mesh_emit_one = key_with(ME, &clear, &[("VICTORY_MESH_SINGLE_EMIT", "1")]);
    let mesh_emit_zero = key_with(ME, &clear, &[("VICTORY_MESH_SINGLE_EMIT", "0")]);
    assert_eq!(base, mesh_emit_one, "unset and explicit MESH_SINGLE_EMIT=1 must share one key");
    assert_ne!(base, mesh_emit_zero, "disabling MESH_SINGLE_EMIT=0 must produce a distinct key");

    let spine_one = key_with(ME, &clear, &[("VICTORY_SPINE_HANDLE_CACHE", "1")]);
    let spine_zero = key_with(ME, &clear, &[("VICTORY_SPINE_HANDLE_CACHE", "0")]);
    assert_eq!(base, spine_one, "unset and explicit SPINE_HANDLE_CACHE=1 must share one key");
    assert_ne!(base, spine_zero, "disabling SPINE_HANDLE_CACHE=0 must produce a distinct key");
}

#[test]
fn host_nvidia_flag_changes_shader_cache_build_key() {
    const ME: &str = "host_nvidia_flag_changes_shader_cache_build_key";
    if std::env::var_os(KEY_CHILD).is_some() {
        let on = std::env::var("VICTORY_HOST_NVIDIA").as_deref() == Ok("1");
        victory_shader::emit::set_host_nvidia(on);
        let key = blake3::Hash::from_bytes(build());
        let fp = blake3::hash(&victory_shader::emit::translation_fingerprint());
        println!("\ncache-key-of-child={key}:{fp}");
        return;
    }
    let clear = ["VICTORY_HOST_NVIDIA"];
    let off = key_with(ME, &clear, &[("VICTORY_HOST_NVIDIA", "0")]);
    let on = key_with(ME, &clear, &[("VICTORY_HOST_NVIDIA", "1")]);
    assert_ne!(
        off, on,
        "toggling set_host_nvidia must change both shader_cache::build() and translation_fingerprint()"
    );
}
