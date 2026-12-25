/// One shader's panic is a failed shader; the next job still runs.
#[test]
fn a_shader_panic_does_not_escape_the_precompile_job() {
    let failed: Result<(), String> = super::contain_panic(|| panic!("bad shader"));
    assert_eq!(failed, Err("translation panicked: bad shader".to_owned()));
    assert_eq!(super::contain_panic(|| Ok::<_, String>(7)), Ok(7));
    let unknown: Result<(), String> =
        super::contain_panic(|| std::panic::panic_any(17_u32));
    assert_eq!(unknown, Err("translation panicked: non-string panic".to_owned()));
}

#[test]
fn progress_line_prints_against_the_totals() {
    assert_eq!(
        super::progress_line(25000, (812, 2410, 41, 100), 173.2),
        "25000 shaders in the cache, file 812 of 2410 (33 %, 41 % of bytes), 173 s"
    );
    assert_eq!(
        super::progress_line(1000, (1, 1, 0, 0), 0.0),
        "1000 shaders in the cache, file 1 of 1 (100 %, 0 % of bytes), 0 s"
    );
}

/// Shader dumps are game-derived, so a dump directory in the repo is refused.
#[test]
fn emit_dump_inside_repo_is_refused() {
    // SAFETY: no other test in this binary touches the environment.
    unsafe { std::env::set_var("VICTORY_EMIT_DUMP", env!("CARGO_MANIFEST_DIR")) };
    let missing = std::env::temp_dir().join("victory-translate-no-such-dir");
    let err = super::run(vec![missing], false, false, false, Some(1)).unwrap_err();
    // SAFETY: as above; unset so a later test's `run` is not refused.
    unsafe { std::env::remove_var("VICTORY_EMIT_DUMP") };
    assert!(
        matches!(
            err.downcast_ref(),
            Some(victory_core::PolicyError::InsideRepo { .. })
        ),
        "{err}"
    );
}

#[test]
fn precompile_visits_each_source_once_and_singletons_stay_on_the_caller() {
    use super::{AtomicUsize, Ordering, for_sources};
    let caller = std::thread::current().id();
    for (n, threads) in [(0, 8), (1, 8), (7, 1), (137, 6)] {
        let jobs: Vec<_> = (0..n).map(|_| AtomicUsize::new(0)).collect();
        for_sources(&jobs, threads, |seen| {
            if n.min(threads) == 1 { assert_eq!(caller, std::thread::current().id()); }
            seen.fetch_add(1, Ordering::Relaxed);
        });
        assert!(jobs.into_iter().all(|s| s.into_inner() == 1));
    }
}

#[test]
fn census_line_formats_stable_stage_full_hash_fingerprint_and_new_columns() {
    use victory_shader::HwStage;
    use victory_shader::emit::census::{Census, KINDS};

    assert_eq!(super::stage_name(HwStage::Vs), "vertex");
    assert_eq!(super::stage_name(HwStage::Ps), "pixel");
    assert_eq!(super::stage_name(HwStage::Cs), "compute");
    assert_eq!(super::stage_name(HwStage::Ms), "mesh");

    let mut census = Census::default();
    let set = |c: &mut Census, name: &str, v: u32| {
        let idx = KINDS.iter().position(|k| *k == name).expect("kind");
        c.counts[idx] = v;
    };
    set(&mut census, "total", 120);
    set(&mut census, "nonuniform_handle", 3);
    set(&mut census, "f16_emulated", 7);
    set(&mut census, "guarded_either_diamonds", 2);
    set(&mut census, "rq_allocs", 1);
    set(&mut census, "precise_fmad_split", 5);

    let full_hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let fp = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
    for variant in ["standalone", "linked"] {
        let line = super::format_census_line(
            "shader.cdxil #0123456789abcdef ~deadbeef Cs",
            HwStage::Cs,
            variant,
            full_hash,
            fp,
            true,
            [10, 4, 2, 1, 1, 0, 1, 1, 0],
            &census,
        );
        assert!(line.ends_with('\n'));
        let fields: Vec<&str> = line.trim_end_matches('\n').split('\t').collect();
        assert_eq!(fields[0], "shader.cdxil #0123456789abcdef ~deadbeef Cs");
        assert_eq!(fields[1], "stage=compute");
        assert_eq!(fields[2], format!("variant={variant}"));
        assert_eq!(fields[3], format!("container_hash={full_hash}"));
        assert_eq!(fields[4], format!("fp={fp}"));
        assert_eq!(fields[5], "wave64=1");
        assert!(fields.contains(&"nonuniform_handle=3"));
        assert!(fields.contains(&"f16_emulated=7"));
        assert!(fields.contains(&"guarded_either_diamonds=2"));
        assert!(fields.contains(&"rq_allocs=1"));
        assert!(fields.contains(&"precise_fmad_split=5"));
    }
}

#[test]
fn census_output_inside_repo_is_refused_and_mode_dedups_by_container_hash() {
    let inside = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("census-test.tsv");
    let err = super::CensusWriter::open(&inside).err().expect("inside-repo census path must fail");
    assert!(
        matches!(err.downcast_ref(), Some(victory_core::PolicyError::InsideRepo { .. })),
        "{err}"
    );
    assert!(!inside.exists(), "refused census path must not be created");

    let code = blake3::hash(b"same-dxil-code");
    let c1 = blake3::hash(b"container-wrapper-1");
    let c2 = blake3::hash(b"container-wrapper-2");
    assert_ne!(
        super::dedup_hash(c1, code, true),
        super::dedup_hash(c2, code, true),
        "census mode must deduplicate by full container hash so distinct wrappers are retained"
    );
    assert_eq!(
        super::dedup_hash(c1, code, true),
        super::dedup_hash(c1, code, true),
        "identical containers still deduplicate in census mode"
    );
    assert_eq!(
        super::dedup_hash(c1, code, false),
        super::dedup_hash(c2, code, false),
        "non-census mode keeps code-hash deduplication"
    );
}

#[test]
fn host_nvidia_from_honours_env_override_and_adapter_description() {
    assert!(super::host_nvidia_from(None, Some("NVIDIA GeForce RTX 4090 D")));
    assert!(super::host_nvidia_from(None, Some("nvidia rtx 5090")));
    assert!(!super::host_nvidia_from(None, Some("AMD Radeon RX 7900 XTX")));
    assert!(!super::host_nvidia_from(None, None));
    assert!(super::host_nvidia_from(Some("1"), Some("AMD Radeon RX 7900 XTX")));
    assert!(!super::host_nvidia_from(Some("0"), Some("NVIDIA GeForce RTX 4090 D")));
}
