use super::*;

/// No raw reports: false, and the title's pointer is cleared.
#[test]
fn raw_reports_are_absent_and_cleared() {
    let mut report = 0x1234 as *mut c_void;
    assert!(!raw_report(std::ptr::null(), &mut report));
    assert!(report.is_null());
    assert!(!raw_report(std::ptr::null(), std::ptr::null_mut()));
}
