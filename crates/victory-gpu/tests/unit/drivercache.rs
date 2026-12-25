use super::*;

#[test]
fn drivercache_matches_only_nvidia_cache_paths() {
    assert!(is_nvidia_cache_path(r"\Device\HarddiskVolume3\Users\u\AppData\Local\NVIDIA\DXCache\abc.bin"));
    assert!(is_nvidia_cache_path(r"\Device\HarddiskVolume3\Users\u\AppData\LocalLow\NVIDIA Corporation\NV_Cache\x.toc"));
    assert!(!is_nvidia_cache_path(r"\Device\HarddiskVolume3\Windows\System32\d3d12core.dll"));
    assert!(!is_nvidia_cache_path(r"\Device\HarddiskVolume3\Cache\other.bin"));
}

#[test]
fn drivercache_pressure_trim_respects_threshold_loading_and_cooldown() {
    const GIB: u64 = 1 << 30;
    let last = AtomicU64::new(0);
    // Above 2 GiB -> no trim.
    assert!(!should_request_pressure_trim(false, Some(3 * GIB), 10_000, &last));
    // Loading active -> no pressure trim.
    assert!(!should_request_pressure_trim(true, Some(GIB), 10_000, &last));
    // Unknown physical RAM -> no trim.
    assert!(!should_request_pressure_trim(false, None, 10_000, &last));
    // Below 2 GiB while idle -> triggers and records timestamp.
    assert!(should_request_pressure_trim(false, Some(GIB), 10_000, &last));
    // Within 60 s cooldown -> suppressed.
    assert!(!should_request_pressure_trim(false, Some(GIB), 69_999, &last));
    // At 60 s cooldown -> allowed again.
    assert!(should_request_pressure_trim(false, Some(GIB), 70_000, &last));
}
