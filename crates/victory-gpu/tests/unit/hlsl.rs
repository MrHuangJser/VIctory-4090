use super::*;

const PROBE: &str = r#"
    RWByteAddressBuffer b : register(u0);
    [RootSignature("UAV(u0)")]
    [numthreads(1, 1, 1)]
    void main() { b.Store(0, b.Load(0)); }
"#;

/// A root signature counts as declared for the function it is put on
/// only.
#[test]
fn a_root_signature_is_declared_for_its_function() {
    assert!(declares_root_signature(PROBE, "main"));
    assert!(!declares_root_signature(PROBE, "other"));
    let two = "float4 corner() : SV_Position { return 0; }\n[RootSignature(RS)]\nfloat plane() : SV_Depth { return 0; }";
    assert!(declares_root_signature(two, "plane"));
    assert!(!declares_root_signature(two, "corner"));
}

/// The code a helper is given holds the root signature its source
/// declares, whichever compiler made it (Wine's own leaves it out).
#[test]
fn compiled_code_holds_its_root_signature() {
    if let Ok(code) = compile_compute("probe", PROBE) {
        assert!(parts(&code).any(|p| &p == b"RTS0"));
    }
    assert_eq!(parts(b"not a container").count(), 0);
}

/// A raw-buffer compute shader compiles with one of the two compilers
/// whenever either is present, and both give shader containers.
#[test]
fn raw_buffer_shader_compiles_with_a_fallback() {
    let system = system_compile("probe", PROBE);
    let dxc = dxc_compile("probe", PROBE);
    for code in [system.as_ref().ok(), dxc.as_ref().ok()]
        .into_iter()
        .flatten()
    {
        assert_eq!(&code[..4], b"DXBC");
    }
    if system.is_ok() || dxc.is_ok() {
        assert_eq!(&compile_compute("probe", PROBE).unwrap()[..4], b"DXBC");
    } else {
        assert!(compile_compute("probe", PROBE).is_err());
    }
}
