use super::*;

#[test]
fn card_compare_hlsl_variants_compile_cleanly() {
    // SM 5.1 variants compile via host D3DCompile (FXC) with zero syntax errors.
    crate::hlsl::compile_compute("card compare test", CARD_COMPARE)
        .expect("CARD_COMPARE must compile with FXC");
    crate::hlsl::compile_compute("card compare batch test", CARD_COMPARE_BATCH)
        .expect("CARD_COMPARE_BATCH must compile with FXC");

    // SM 6.0 wave-shuffle variants must never contain stray Rust visibility tokens
    // and must compile cleanly whenever DXC (`dxcompiler.dll`) is available.
    for (name, src) in [
        ("card compare sm6 test", CARD_COMPARE_SM6),
        ("card compare batch sm6 test", CARD_COMPARE_BATCH_SM6),
        ("card compare multi sm6 test", CARD_COMPARE_MULTI_SM6),
    ] {
        assert!(!src.contains("pub("), "{name} contains stray Rust visibility token");
        match crate::hlsl::compile_compute_sm6(name, src) {
            Ok(bytes) => assert!(!bytes.is_empty(), "{name} produced empty DXIL"),
            Err(err) => {
                // On bare CI runners without dxcompiler.dll, skip only missing-DLL errors;
                // any HLSL syntax/DXC compile error must fail the test immediately.
                let msg = err.to_string();
                assert!(
                    !msg.contains("DXC:"),
                    "{name} failed HLSL compilation in DXC: {msg}"
                );
            }
        }
    }
}

#[test]
fn multi_sm6_gates_collapse_single_shadow_multi_span_and_multi_run_work() {
    assert_eq!(CARD_MULTI_SLOTS, 12);
    // Multi-group or single-group multi-span check routes to MULTI_SM6.
    assert!(should_use_multi_check(true, true, 2, 2, 4));
    assert!(should_use_multi_check(true, true, 1, 2, 4));
    assert!(!should_use_multi_check(true, true, 1, 1, 4));
    assert!(!should_use_multi_check(true, true, 2, 2, 0));
    assert!(!should_use_multi_check(false, true, 2, 2, 4));
    assert!(!should_use_multi_check(true, false, 2, 2, 4));

    // Multi-shadow or single-shadow multi-run sync routes to MULTI_SM6.
    assert!(should_use_multi_sync(true, true, 2, 2, 8));
    assert!(should_use_multi_sync(true, true, 1, 2, 8));
    assert!(!should_use_multi_sync(true, true, 1, 1, 8));
    assert!(!should_use_multi_sync(true, true, 1, 2, 0));
    assert!(!should_use_multi_sync(false, true, 1, 2, 8));
    assert!(!should_use_multi_sync(true, false, 1, 2, 8));
}
