use super::*;

fn name(n: &str) -> ImportSymbol {
    ImportSymbol::Name {
        hint: 0,
        name: n.into(),
    }
}

#[test]
fn console_api_resolves_to_hle() {
    let r = HleResolver::new(HostPolicy::none());
    assert_eq!(
        r.classify("XGameRuntime.dll", &name("XGameRuntimeInitialize")),
        Some(Provenance::Hle)
    );
}

#[test]
fn strict_policy_reports_missing() {
    let r = HleResolver::new(HostPolicy::none());
    assert_eq!(
        r.classify("api-ms-win-core-synch-l1-1-0.dll", &name("Sleep")),
        None
    );
}

/// ExitProcess is an exit a title can reach without the CRT's exit:
/// it must be ours, so the loader's process-detach notices run before
/// the host ends the process.
#[test]
fn exit_process_resolves_to_our_export() {
    let r = HleResolver::default();
    for dll in [
        "kernel32.dll",
        "kernelbase.dll",
        "api-ms-win-core-processthreads-l1-1-0.dll",
    ] {
        assert_eq!(
            r.classify(dll, &name("ExitProcess")),
            Some(Provenance::Hle),
            "{dll}"
        );
    }
}

#[cfg(windows)]
#[test]
fn shared_api_sets_pass_through_to_host() {
    let r = HleResolver::default();
    assert_eq!(
        r.classify("api-ms-win-core-synch-l1-2-0.dll", &name("Sleep")),
        Some(Provenance::Host)
    );
    // Console-only DLLs never pass through.
    assert_eq!(
        r.classify("xmem.dll", &name("XMemSetAllocationHooks")),
        None
    );
}

#[cfg(windows)]
#[test]
fn overrides_win_over_host() {
    let r = HleResolver::default();
    assert_eq!(
        r.classify(
            "api-ms-win-core-libraryloader-l1-2-0.dll",
            &name("GetModuleHandleW")
        ),
        Some(Provenance::Hle)
    );
}

// #510: the RPC runtime's GUID calls are ours, so the DLL itself stays
// outside the host policy (its own `ws2_32` imports would be a network
// path `modules::net` never sees).
#[test]
fn the_rpc_runtime_is_implemented_here() {
    let r = HleResolver::new(HostPolicy::none());
    for call in [
        "UuidCreate",
        "UuidCreateSequential",
        "UuidFromStringA",
        "UuidFromStringW",
        "UuidToStringA",
        "UuidToStringW",
        "RpcStringFreeA",
        "RpcStringFreeW",
    ] {
        assert_eq!(
            r.classify("rpcrt4.dll", &name(call)),
            Some(Provenance::Hle),
            "{call}"
        );
    }
    // A call we do not implement is not passed to the host either.
    assert_eq!(r.classify("rpcrt4.dll", &name("RpcServerRegisterIf")), None);
}
