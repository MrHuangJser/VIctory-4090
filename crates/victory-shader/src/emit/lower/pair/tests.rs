#[test]
fn a_program_is_kept_out_of_the_pair_form_by_the_hash_the_log_names_it_by() {
    let container = b"not a container, but bytes to hash";
    let hash = blake3::hash(container).to_hex()[..16].to_uppercase();
    assert!(super::listed(&format!("0123456789abcdef, {hash}"), container));
    assert!(super::listed(&hash[..6], container));
    assert!(!super::listed("0123456789abcdef", container));
    assert!(!super::listed(" , ", container));
}
