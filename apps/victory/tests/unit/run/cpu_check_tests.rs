use super::{SKIP_CPU_CHECK_ENV, check_cpu_features_with};

#[test]
fn avx2_present_passes() {
    assert!(check_cpu_features_with(true, None).is_ok());
    assert!(check_cpu_features_with(true, Some("0")).is_ok());
    assert!(check_cpu_features_with(true, Some("1")).is_ok());
}

#[test]
fn avx2_missing_fails_with_clear_error() {
    for skip in [None, Some(""), Some("0"), Some("true")] {
        let err = check_cpu_features_with(false, skip).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("AVX2"), "unexpected error: {msg}");
        assert!(msg.contains("Xbox Series"), "unexpected error: {msg}");
        assert!(msg.contains(SKIP_CPU_CHECK_ENV), "unexpected error: {msg}");
    }
}

#[test]
fn skip_env_var_bypasses_missing_avx2() {
    assert!(check_cpu_features_with(false, Some("1")).is_ok());
}
