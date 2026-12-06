use super::*;

/// A pipeline that ended a process stays out under the fingerprint it did
/// so under, and is tried again under another; lines without one stay out
/// whatever the fingerprint, and those with the fingerprint first are read.
#[test]
fn the_quarantine_follows_the_fingerprint_and_keeps_older_lines() {
    let [current, stale, legacy, first] = ['1', '2', '3', '4'].map(|c| c.to_string().repeat(32));
    let fp = "1234567890abcdef";
    let other = "ffffffffffffffff";
    let listed = format!(
        "# not a key\n\n{current} fp={fp} timed out\n{stale} fp={other} ended the process\n{legacy} timed out\n{fp} {first}\n"
    );
    assert_eq!(bad_keys(&listed, fp), HashSet::from([current.as_str(), legacy.as_str(), first.as_str()]));
    assert_eq!(bad_keys(&listed, other), HashSet::from([stale.as_str(), legacy.as_str()]));
    // A fingerprint is compared without case; a word that is not one is a reason.
    assert!(bad_keys(&format!("{current} fp=1234567890ABCDEF x"), fp).contains(current.as_str()));
    assert!(bad_keys(&format!("{current} fp=nothex x"), other).contains(current.as_str()));
}

#[test]
fn library_workers_each_have_a_pipeline() {
    assert_eq!(library_workers(Some(64), 0), 0);
    assert_eq!(library_workers(Some(64), 3), 3);
    assert_eq!(library_workers(Some(2), 9), 2);
    assert_eq!(library_workers(Some(0), 1), 1);
}

#[test]
fn used_list_ignores_empty_lines() {
    assert!(!super::used_list_has_pipelines("", 1));
    assert!(!super::used_list_has_pipelines("  \n\t\n", 1));
    assert!(super::used_list_has_pipelines("0123456789abcdef\n", 1));
    assert!(super::used_list_has_pipelines("\n  \n0123456789abcdef", 1));
}

#[test]
fn a_short_used_list_does_not_replace_the_full_warm_up() {
    let line = "0123456789abcdef\n";
    assert!(!super::used_list_has_pipelines(line, super::USED_LIST_MIN));
    assert!(!super::used_list_has_pipelines(&line.repeat(super::USED_LIST_MIN - 1), super::USED_LIST_MIN));
    assert!(super::used_list_has_pipelines(&line.repeat(super::USED_LIST_MIN), super::USED_LIST_MIN));
}

use std::path::Path;

#[test]
fn library_folder_follows_a_shared_folder_when_named() {
    let here = Path::new("pipelines");
    assert_eq!(library_folder(here, None), here);
    assert_eq!(library_folder(here, Some("".into())), here);
    assert_eq!(library_folder(here, Some("shared".into())), Path::new("shared"));
}

#[test]
fn shared_mark_ignores_the_program() {
    let a = mark_fingerprint("base", r"e:\a\target\diag\victory.exe", "card", true);
    let b = mark_fingerprint("base", r"e:\b\target\diag\victory.exe", "card", true);
    assert_eq!(a, b);
}

#[test]
fn shared_mark_follows_translator_driver_and_card() {
    let a = mark_fingerprint("base", "p", "card", true);
    assert_ne!(a, mark_fingerprint("base2", "p", "card", true), "translator, driver, samplers");
    assert_ne!(a, mark_fingerprint("base", "p", "card2", true), "card");
}

#[test]
fn default_mark_keeps_the_program_and_its_old_value() {
    let a = mark_fingerprint("base", r"e:\a\victory.exe", "card", false);
    assert_ne!(a, mark_fingerprint("base", r"e:\b\victory.exe", "card", false));
    // The value as it was made before VICTORY_WARM_SHARED existed.
    let mut h = blake3::Hasher::new();
    h.update(b"base");
    h.update(r"e:\a\victory.exe".as_bytes());
    h.update(b"card");
    assert_eq!(a, h.finalize().to_hex()[..16].to_owned());
}

#[test]
fn shared_and_default_marks_differ() {
    assert_ne!(mark_fingerprint("base", "p", "card", true), mark_fingerprint("base", "p", "card", false));
}
