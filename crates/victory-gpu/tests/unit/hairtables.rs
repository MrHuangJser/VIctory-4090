use super::*;

#[test]
fn resolves_matches_hair_resolve_cs_hashes_case_insensitively() {
    for hash in HAIR_RESOLVE_CS_HASHES {
        assert!(resolves(hash));
        assert!(resolves(&hash.to_ascii_uppercase()));
    }
    assert!(!resolves("0000000000000000"));
    assert!(!resolves("a09dcf112c9345a7"));
}

#[test]
fn only_the_textures_the_last_resolve_named_are_tables() {
    let tables = Tables::new();
    // Before the first resolve none is, the null object neither.
    assert!(!tables.holds(0) && !tables.holds(0x10));
    tables.note([Some(View::Shader(0x10, None)), Some(View::Shader(0x20, None))]);
    assert!(tables.holds(0x10) && tables.holds(0x20) && !tables.holds(0x30));
    // A view that is missing or of another kind leaves the known tables intact.
    tables.note([None, Some(View::Constant(0x30, 256))]);
    assert!(tables.holds(0x10) && tables.holds(0x20) && !tables.holds(0x30));
    // Replaced by the title: the new one is tracked and the old one is not.
    tables.note([Some(View::Shader(0x40, None)), None]);
    assert!(tables.holds(0x40) && !tables.holds(0x10));
}

#[test]
fn a_released_table_is_forgotten_and_only_it() {
    let tables = Tables::new();
    tables.note([Some(View::Shader(0x10, None)), Some(View::Shader(0x20, None))]);
    tables.forget(0x10);
    assert!(!tables.holds(0x10) && tables.holds(0x20));
    // Releasing another object leaves the tracked table alone.
    tables.forget(0x30);
    assert!(tables.holds(0x20));
    // Named again by a later resolve: tracked again.
    tables.note([Some(View::Shader(0x10, None)), None]);
    assert!(tables.holds(0x10) && tables.holds(0x20));
}

#[test]
fn note_with_retries_when_forget_races_view_lookup() {
    let tables = Tables::new();
    let mut attempts = 0usize;
    tables.note_with(|| {
        attempts += 1;
        if attempts == 1 {
            // Simulate concurrent `Resource::drop` invalidating the lookup.
            tables.forget(0x100);
            [Some(View::Shader(0x100, None)), None]
        } else {
            [Some(View::Shader(0x200, None)), None]
        }
    });
    assert_eq!(attempts, 2);
    assert!(!tables.holds(0x100));
    assert!(tables.holds(0x200));
}

#[test]
fn only_a_copy_into_a_table_texture_is_read_at_recording() {
    TABLES.note([Some(View::Shader(0x7a10, None)), Some(View::Shader(0x7a20, None))]);
    assert!(read_at_recording(false, 0x7a10) && read_at_recording(false, 0x7a20));
    // Into a buffer by footprint, or into any other texture: stays deferred.
    assert!(!read_at_recording(true, 0x7a10));
    assert!(!read_at_recording(false, 0x7a30) && !read_at_recording(false, 0));
    forget(0x7a10);
    assert!(!read_at_recording(false, 0x7a10) && read_at_recording(false, 0x7a20));
    forget(0x7a20);
}

#[test]
fn fill_at_recording_preserves_recorded_rows_after_source_reuse() {
    for len in [1, 31, 256, 4096, 8193] {
        let mut source = vec![0x35u8; len];
        let mut staging = vec![0xa5u8; len + 2];
        crate::host::fill_at_recording(staging[1..].as_mut_ptr(), source.as_ptr(), len);
        source.fill(0x88);
        assert_eq!(staging[0], 0xa5);
        assert_eq!(staging[len + 1], 0xa5);
        assert!(staging[1..=len].iter().all(|&v| v == 0x35));
    }
}
