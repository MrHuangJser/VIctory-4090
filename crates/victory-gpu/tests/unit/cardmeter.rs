use super::*;

#[test]
fn a_list_is_named_by_the_pipelines_it_binds() {
    let mut names = std::collections::BTreeSet::new();
    assert_eq!(name_of(&names), "no pipeline (copies, clears, barriers)");
    names.insert("compute CS_Blur".to_string());
    assert_eq!(name_of(&names), "1 pipeline: compute CS_Blur");
    names.insert("mesh VS_A, pixel PS_B".to_string());
    names.insert("a".repeat(100));
    assert_eq!(name_of(&names), format!("3 pipelines: {} / compute CS_Blur", "a".repeat(60)));
}

#[test]
fn a_pairs_length_is_in_microseconds_of_the_queues_clock() {
    assert_eq!(micros(1_000, 11_000, 10_000_000), 1_000);
    assert_eq!(micros(0, 25_000_000, 25_000_000), 1_000_000);
    // Not written, or the wrong way round: nothing.
    assert_eq!(micros(5, 5, 1_000), 0);
    assert_eq!(micros(9, 5, 1_000), 0);
    assert_eq!(micros(1, 2, 0), 0);
    // A stale second stamp from the ring's last round cannot add hours.
    assert_eq!(micros(1, u64::MAX, 1), 10_000_000);
}
