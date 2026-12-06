use super::*;

// These tests use the running test executable as a PE fixture; it is
// a PE image only on Windows. Synthetic fixtures remain portable.
#[cfg(windows)]
#[test]
fn patches_own_test_binary() {
    let original = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    let prepared = prepare(&original).unwrap();
    assert!(!prepared.info.is_dll(), "info describes the original");
    assert!(prepared.info.import_count() > 0);

    let patched = ImageInfo::parse(&prepared.bytes).unwrap();
    assert!(patched.is_dll());
    assert_eq!(patched.entry_rva, 0);
    assert!(patched.imports.is_empty());
    assert_eq!(patched.dll_characteristics & dll_flags::FORCE_INTEGRITY, 0);
    if let Some(tls) = &patched.tls {
        assert_eq!(tls.callbacks_va, 0);
        let field = tls.directory_rva + layout::TLS64_ADDRESS_OF_CALLBACKS as u32;
        assert!(
            dir64_relocations(&prepared.bytes, &patched)
                .iter()
                .all(|&(_, target)| target != field),
            "the cleared callback pointer must not be relocated"
        );
    }
    // Nothing else moved: same sections, same size.
    assert_eq!(patched.sections.len(), prepared.info.sections.len());
    assert_eq!(prepared.bytes.len(), original.len());
}

#[cfg(windows)]
#[test]
fn keeps_iat_slots_when_import_size_excludes_the_terminator() {
    let mut original = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    let info = ImageInfo::parse(&original).unwrap();
    let directory = layout::data_directory_offset(&original, dir::IMPORT).unwrap();
    // This linker layout counts the descriptors for real modules only.
    let descriptor_bytes = u32::try_from(info.imports.len()).unwrap() * IMPORT_DESCRIPTOR_SIZE;
    write_u32(&mut original, directory + 4, descriptor_bytes).unwrap();
    let prepared = prepare(&original).unwrap();
    let empty = layout::read_u32(&prepared.bytes, directory).unwrap();
    assert_eq!(
        empty,
        layout::read_u32(&original, directory).unwrap() + descriptor_bytes
    );
    assert_eq!(
        layout::read_u32(&prepared.bytes, directory + 4),
        Some(IMPORT_DESCRIPTOR_SIZE)
    );
    let at = info.rva_to_file_offset(empty).unwrap() as usize;
    assert_eq!(
        &prepared.bytes[at..at + IMPORT_DESCRIPTOR_SIZE as usize],
        &[0; 20]
    );
    let iat = layout::data_directory_offset(&original, dir::IAT).unwrap();
    assert_eq!(
        &prepared.bytes[iat..iat + layout::DATA_DIRECTORY_SIZE],
        &original[iat..iat + layout::DATA_DIRECTORY_SIZE]
    );
    assert_eq!(prepared.info.import_count(), info.import_count());
    for module in &prepared.info.imports {
        for entry in &module.entries {
            let at = info.rva_to_file_offset(entry.iat_slot_rva).unwrap() as usize;
            assert_eq!(&prepared.bytes[at..at + 8], &original[at..at + 8]);
        }
    }
}

#[cfg(windows)]
#[test]
fn windows_assigns_static_tls_to_a_prepared_dll() {
    // Model a title DLL using our own linked image. Loading a DLL leaves
    // its assigned index intact; the executable-specific redirect resets it.
    let mut original = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    let flags =
        layout::file_header_offset(&original).unwrap() + layout::FILE_HEADER_CHARACTERISTICS;
    let characteristics =
        ImageInfo::parse(&original).unwrap().characteristics | file_flags::DLL;
    write_u16(&mut original, flags, characteristics).unwrap();
    let prepared = prepare(&original).unwrap();
    let info = &prepared.info;
    let tls = info.tls.as_ref().expect("the test binary uses static TLS");
    let directory = info.rva_to_file_offset(tls.directory_rva).unwrap() as usize;
    let index_va = layout::read_u64(&original, directory + 16).unwrap();
    let index_rva = index_va.checked_sub(info.image_base).unwrap();
    assert!(index_rva + 4 <= u64::from(info.size_of_image));

    let folder = tempfile::tempdir().unwrap();
    let image = crate::load(&prepared, folder.path()).unwrap();
    // SAFETY: the mapped test image contains the checked DWORD above.
    let assigned =
        unsafe { ((image.base() + index_rva as usize) as *const u32).read_unaligned() };
    // SAFETY: the prepared DLL has never been attached or given to a caller.
    unsafe { image.unload() };
    assert_ne!(
        assigned, 0,
        "the process executable already owns TLS slot zero"
    );
}

/// A relocation block whose page RVA is not page-aligned and lies near the
/// top of the 32-bit RVA space: the target of its first entry is past
/// 4 GiB and must be skipped, not overflow.
#[cfg(windows)]
#[test]
fn relocation_targets_past_the_top_of_the_rva_space_are_skipped() {
    use victory_pe::SectionInfo;
    const BLOCK_AT: usize = 0x200;
    let mut bytes = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    let mut info = ImageInfo::parse(&bytes).unwrap();
    // RVA 0x1000 is 12 bytes of file data at BLOCK_AT; nothing runs them.
    info.sections = vec![SectionInfo {
        name: ".reloc".into(),
        rva: 0x1000,
        virtual_size: 12,
        file_offset: BLOCK_AT as u32,
        file_size: 12,
        characteristics: 0,
    }];
    let dir = layout::data_directory_offset(&bytes, dir::BASERELOC).unwrap();
    write_u32(&mut bytes, dir, 0x1000).unwrap();
    write_u32(&mut bytes, dir + 4, 12).unwrap();
    // One block: a page RVA of 0xFFFFF001 with two DIR64 entries, at
    // offsets 0xFFF (target 0x1_0000_0000, past the top) and 0x010.
    write_u32(&mut bytes, BLOCK_AT, 0xFFFF_F001).unwrap();
    write_u32(&mut bytes, BLOCK_AT + 4, 12).unwrap();
    write_u16(&mut bytes, BLOCK_AT + 8, 0xAFFF).unwrap();
    write_u16(&mut bytes, BLOCK_AT + 10, 0xA010).unwrap();
    assert_eq!(
        dir64_relocations(&bytes, &info),
        [(BLOCK_AT + 10, 0xFFFF_F011)]
    );
}

/// A TLS directory at the top of the 32-bit RVA space (in a section that
/// ends there) with one callback pointer: the RVA of the callback field
/// lies past 4 GiB. The image must still be prepared.
#[test]
fn tls_directory_at_the_top_of_the_rva_space_is_prepared() {
    const IMAGE_BASE: u64 = 0x1_4000_0000;
    const TLS_RVA: u32 = 0xFFFF_FFE8;
    const CALLBACKS_RVA: u32 = 0xFFFF_FF80;
    // The TLS directory is at file offset 0x2E8, its callback pointer 24
    // bytes in.
    const TLS_AT: usize = 0x2E8;
    let mut image = vec![0u8; 0x400];
    image[..2].copy_from_slice(b"MZ");
    write_u32(&mut image, layout::DOS_E_LFANEW, 0x40).unwrap();
    image[0x40..0x44].copy_from_slice(b"PE\0\0");
    write_u16(&mut image, 0x44, victory_pe::MACHINE_AMD64).unwrap();
    write_u16(&mut image, 0x46, 1).unwrap(); // one section
    write_u16(&mut image, 0x54, 240).unwrap(); // optional header size
    write_u16(&mut image, 0x56, 0x0022).unwrap(); // executable, large address aware
    let opt = 0x58;
    write_u16(&mut image, opt, 0x20B).unwrap(); // PE32+
    write_u64(&mut image, opt + 24, IMAGE_BASE).unwrap();
    write_u32(&mut image, opt + 32, 0x1000).unwrap(); // section alignment
    write_u32(&mut image, opt + 36, 0x200).unwrap(); // file alignment
    write_u32(&mut image, opt + 56, 0x1000).unwrap(); // size of image
    write_u32(&mut image, opt + 60, 0x200).unwrap(); // size of headers
    write_u32(&mut image, opt + layout::OPT_NUMBER_OF_RVA_AND_SIZES, 16).unwrap();
    let tls_dir = opt + layout::OPT_DATA_DIRECTORY + 9 * layout::DATA_DIRECTORY_SIZE;
    write_u32(&mut image, tls_dir, TLS_RVA).unwrap();
    write_u32(&mut image, tls_dir + 4, 0x28).unwrap();
    // The one section: raw data at 0x200, mapped at the top of the RVA space.
    let sec = opt + 240;
    image[sec..sec + 4].copy_from_slice(b".tls");
    write_u32(&mut image, sec + 8, 0x200).unwrap(); // virtual size
    write_u32(&mut image, sec + 12, 0xFFFF_FF00).unwrap(); // virtual address
    write_u32(&mut image, sec + 16, 0x200).unwrap(); // raw size
    write_u32(&mut image, sec + 20, 0x200).unwrap(); // raw pointer
    write_u64(
        &mut image,
        TLS_AT + 24,
        IMAGE_BASE + u64::from(CALLBACKS_RVA),
    )
    .unwrap();
    // The callback array (at CALLBACKS_RVA) is empty: a zero slot.

    let prepared = prepare(&image).unwrap();
    assert_eq!(
        layout::read_u64(&prepared.bytes, TLS_AT + 24),
        Some(0),
        "the callback pointer is cleared"
    );
}

#[cfg(windows)]
#[test]
fn file_name_is_stable_per_build() {
    let original = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    let a = prepare(&original).unwrap();
    let b = prepare(&original).unwrap();
    assert_eq!(a.file_name(), b.file_name());
}

#[test]
fn title_patches_check_before_they_write() {
    let original = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    let mut prepared = prepare(&original).unwrap();
    let plain = prepared.file_name();
    let section = prepared.info.sections[0].clone();
    let rva = section.rva + 16;
    let at = prepared.info.rva_to_file_offset(rva).unwrap() as usize;
    let old = prepared.bytes[at..at + 4].to_vec();
    let new: Vec<u8> = old.iter().map(|b| !b).collect();

    // Wrong expected bytes (another build): an error, nothing written.
    let before = prepared.bytes.clone();
    let wrong = (rva, new.clone(), old.clone());
    assert!(
        prepared
            .patch(&[(rva, old.clone(), new.clone()), wrong])
            .is_err()
    );
    assert_eq!(prepared.bytes, before);
    assert_eq!(prepared.file_name(), plain);
    assert!(prepared.patch(&[(rva, old.clone(), vec![0])]).is_err());

    prepared.patch(&[(rva, old.clone(), new.clone())]).unwrap();
    assert_eq!(&prepared.bytes[at..at + 4], new.as_slice());
    let patched = prepared.file_name();
    assert_ne!(patched, plain, "a patched copy has a file name of its own");
    assert!(patched.starts_with(plain.trim_end_matches(".dll")));
}
