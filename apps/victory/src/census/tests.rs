use super::*;
use victory_pe::{ImportEntry, ImportModule};

#[test]
fn a_pe_probe_reports_io_errors() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(looks_like_pe(directory).is_err());
    assert!(!looks_like_pe(&directory.join("Cargo.toml")).unwrap());
}

fn entry(symbol: ImportSymbol) -> ImportEntry {
    ImportEntry {
        symbol,
        iat_slot_rva: 0,
    }
}

fn named(hint: u16, name: &str) -> ImportEntry {
    entry(ImportSymbol::Name {
        hint,
        name: name.into(),
    })
}

fn ordinal(ord: u16) -> ImportEntry {
    entry(ImportSymbol::Ordinal(ord))
}

fn synthetic_image(imports: Vec<ImportModule>, delay_imports: Vec<ImportModule>) -> ImageInfo {
    ImageInfo {
        machine: 0,
        characteristics: 0,
        timestamp: 0,
        subsystem: 0,
        dll_characteristics: 0,
        image_base: 0,
        size_of_image: 0,
        entry_rva: 0,
        stack_reserve: 0,
        stack_commit: 0,
        sections: Vec::new(),
        imports,
        delay_imports,
        exports: Vec::new(),
        tls: None,
        has_relocations: false,
        has_exception_table: false,
        has_load_config: false,
        codeview: None,
    }
}

#[test]
fn deduplicates_imports_ignoring_hint_across_images_and_delay_imports() {
    let resolver = HleResolver::new(HostPolicy::none());
    let mut dlls: BTreeMap<String, DllStats> = BTreeMap::new();
    let mut missing: BTreeMap<(String, String), BTreeSet<PathBuf>> = BTreeMap::new();

    let image_a = synthetic_image(
        vec![ImportModule {
            dll: "XGameRuntime.dll".into(),
            entries: vec![
                named(1, "XGameRuntimeInitialize"),
                named(10, "SyntheticMissingApi"),
                ordinal(42),
            ],
        }],
        vec![ImportModule {
            dll: "XGameRuntime.dll".into(),
            entries: vec![
                named(2, "XGameRuntimeInitialize"),
                named(20, "SyntheticMissingApi"),
            ],
        }],
    );
    let image_b = synthetic_image(
        vec![ImportModule {
            dll: "xgameruntime.dll".into(),
            entries: vec![
                named(99, "XGameRuntimeInitialize"),
                named(200, "SyntheticMissingApi"),
                ordinal(42),
            ],
        }],
        vec![ImportModule {
            dll: "XGameRuntime.dll".into(),
            entries: vec![named(300, "SyntheticMissingApi"), ordinal(42)],
        }],
    );

    tally_image(
        Path::new("image_a.exe"),
        &image_a,
        &resolver,
        &mut dlls,
        &mut missing,
    );
    tally_image(
        Path::new("image_b.dll"),
        &image_b,
        &resolver,
        &mut dlls,
        &mut missing,
    );

    assert_eq!(dlls.len(), 1);
    let stats = &dlls["xgameruntime.dll"];
    assert_eq!(stats.functions.len(), 3);
    assert_eq!(stats.hle, 1);
    assert_eq!(stats.host, 0);
    assert_eq!(stats.missing, 2);
    assert_eq!(stats.images.len(), 2);
    assert_eq!(
        dlls.values().map(|s| s.missing).sum::<usize>(),
        missing.len()
    );
    assert_eq!(
        missing[&("xgameruntime.dll".into(), "SyntheticMissingApi".into())].len(),
        2
    );
    assert_eq!(missing[&("xgameruntime.dll".into(), "#42".into())].len(), 2);
}

#[test]
fn counts_distinct_symbols_and_dlls_separately() {
    let resolver = HleResolver::new(HostPolicy::none());
    let mut dlls: BTreeMap<String, DllStats> = BTreeMap::new();
    let mut missing: BTreeMap<(String, String), BTreeSet<PathBuf>> = BTreeMap::new();

    let image = synthetic_image(
        vec![
            ImportModule {
                dll: "XGameRuntime.dll".into(),
                entries: vec![
                    named(0, "XGameRuntimeInitialize"),
                    named(0, "SyntheticMissingA"),
                    named(0, "SyntheticMissingB"),
                    ordinal(7),
                    ordinal(8),
                ],
            },
            ImportModule {
                dll: "SyntheticExtra.dll".into(),
                entries: vec![named(0, "SyntheticMissingA"), ordinal(7)],
            },
        ],
        Vec::new(),
    );

    tally_image(
        Path::new("single.exe"),
        &image,
        &resolver,
        &mut dlls,
        &mut missing,
    );

    assert_eq!(dlls.len(), 2);
    let xgr = &dlls["xgameruntime.dll"];
    assert_eq!(xgr.functions.len(), 5);
    assert_eq!(xgr.hle, 1);
    assert_eq!(xgr.missing, 4);
    assert_eq!(xgr.images.len(), 1);

    let extra = &dlls["syntheticextra.dll"];
    assert_eq!(extra.functions.len(), 2);
    assert_eq!(extra.hle, 0);
    assert_eq!(extra.missing, 2);
    assert_eq!(extra.images.len(), 1);

    assert_eq!(
        dlls.values().map(|s| s.missing).sum::<usize>(),
        missing.len()
    );
}
