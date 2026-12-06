use super::with_title;

/// Whether memory is all there is answered by the runtime's views of
/// physical pages where they lie, and by Windows where none does.
#[test]
fn all_there_asks_the_views_where_they_lie() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
    const BLOCK: usize = 64 << 10;
    // SAFETY: a reservation of our own, its first two blocks committed.
    let at = unsafe {
        let at = VirtualAlloc(std::ptr::null(), 4 * BLOCK, MEM_RESERVE, PAGE_READWRITE);
        VirtualAlloc(at, 2 * BLOCK, MEM_COMMIT, PAGE_READWRITE);
        at as usize
    };
    let there = |len| super::all_there(at as *const u8, len);
    assert!(there(2 * BLOCK));
    assert!(!there(3 * BLOCK));
    // The runtime's views of the first two blocks answer for them.
    for block in 0..2 {
        crate::title_memory_view(at + block * BLOCK, BLOCK, 9, 0);
    }
    assert!(there(2 * BLOCK));
    assert!(!there(3 * BLOCK));
    crate::inplace::views_gone(at, 4 * BLOCK);
    // SAFETY: our reservation, released whole.
    unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
}

/// Title memory whose tail is reserved and not committed reads through
/// the copy as its bytes and then zeros, without a fault; so does
/// memory a page of which is taken away between two reads, and the
/// zeros are zeros whatever the read buffer held before.
#[test]
fn an_uncommitted_tail_reads_as_zeros() {
    use windows_sys::Win32::System::Memory::*;
    const HEAD: usize = 0xb_0000;
    const SIZE: usize = 0x20_0000;
    // SAFETY: a private reservation of our own; only committed pages
    // are written in place, and nothing else reads them in place.
    unsafe {
        // The read buffer holds something else first.
        let other = vec![0x77u8; SIZE];
        with_title(other.as_ptr(), SIZE, |bytes| assert!(bytes.iter().all(|&b| b == 0x77)));
        let base = VirtualAlloc(std::ptr::null(), SIZE, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
        assert!(!base.is_null());
        assert_eq!(VirtualAlloc(base.cast(), HEAD, MEM_COMMIT, PAGE_READWRITE), base.cast());
        base.write_bytes(0x5a, HEAD);
        with_title(base, SIZE, |bytes| {
            assert!(bytes[..HEAD].iter().all(|&b| b == 0x5a), "what is mapped");
            assert!(bytes[HEAD..].iter().all(|&b| b == 0), "what is not: zeros");
        });
        // The title takes a page in the middle away: zeros from then
        // on, the rest as before.
        assert_ne!(VirtualFree(base.add(0x4_0000).cast(), 0x1_0000, MEM_DECOMMIT), 0);
        with_title(base, SIZE, |bytes| {
            assert!(bytes[..0x4_0000].iter().all(|&b| b == 0x5a));
            assert!(bytes[0x4_0000..0x5_0000].iter().all(|&b| b == 0));
            assert!(bytes[0x5_0000..HEAD].iter().all(|&b| b == 0x5a));
            assert!(bytes[HEAD..].iter().all(|&b| b == 0));
        });
        assert_ne!(VirtualFree(base.cast(), 0, MEM_RELEASE), 0);
    }
}

/// The texture both device-loss runs named last (16 texels wide, 4 or 8
/// high, format 10, layout 0x100, console flags 0x300000; its memory
/// began 0x300 into a page in run 73 and 0x700 in run 72, and here also
/// 0xf00, so that a page line runs through it): what the detiling is
/// given and what it writes are the same read in place and read through
/// the copy, and the rows it writes end where the staging buffer the
/// host sizes for it ends (896 bytes for 4 rows of 128 bytes 256 apart,
/// 1,920 for 8).
#[test]
fn the_small_texture_of_runs_72_and_73_detiles_the_same_both_ways() {
    use windows_sys::Win32::System::Memory::*;
    for (height, within) in [(4u32, 0x300usize), (8, 0x700), (4, 0xf00), (8, 0xf00)] {
        // The description as the log printed it, word for word.
        let words: [u32; 14] = [3, 0, 0, 0, 16, 0, height, 65537, 10, 1, 0, 256, 3_145_728, 0];
        // SAFETY: fourteen words are a resource description (56 bytes,
        // plain numbers).
        let desc: crate::resource::ResourceDesc = unsafe { std::mem::transmute(words) };
        let layout = crate::resource::texture_layout(&desc)
            .expect("a console layout")
            .planes[0]
            .layout
            .clone();
        let size = layout.size as usize;
        let (row, pitch) = (16 * 8, 256usize);
        assert!(size >= row * height as usize, "the layout holds every texel");
        // Committed pages and a reserved one after them; the texture
        // begins `within` bytes into the first, as the title placed it.
        // SAFETY: our own reservation; the committed part is written
        // and read in place, by this thread alone.
        unsafe {
            let pages = size.div_ceil(4096) + 1;
            let base = VirtualAlloc(std::ptr::null(), (pages + 1) * 4096, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
            assert!(!base.is_null());
            assert_eq!(VirtualAlloc(base.cast(), pages * 4096, MEM_COMMIT, PAGE_READWRITE), base.cast());
            for i in 0..pages * 4096 {
                base.add(i).write((i * 7 + i / 251) as u8);
            }
            let memory = base.add(within);
            let in_place = std::slice::from_raw_parts(memory, size);
            // The bytes: the same in place and through the copy.
            with_title(memory, size, |copied| assert_eq!(copied, in_place));
            // What the detiling writes: the same, and inside the bytes
            // the host's staging buffer for this texture has.
            let staged = (height as usize - 1) * pitch + row;
            assert_eq!(staged, if height == 4 { 896 } else { 1920 });
            let detile = |tiled: &[u8]| {
                // The slice `Staging::detile` hands over: whole rows.
                let mut linear = vec![0xeeu8; pitch * height as usize];
                layout
                    .detile(tiled, 0, 0, &mut linear, pitch, pitch * height as usize)
                    .expect("detiled");
                linear
            };
            let direct = detile(in_place);
            let through = with_title(memory, size, |copied| detile(copied));
            assert_eq!(direct, through);
            for y in 0..height as usize {
                assert!(direct[y * pitch..][..row].iter().any(|&b| b != 0xee), "row {y} written");
                assert!(direct[y * pitch + row..(y + 1) * pitch].iter().all(|&b| b == 0xee), "nothing past row {y}");
            }
            // A buffer of exactly the staged bytes is enough.
            let mut exact = vec![0u8; staged];
            layout
                .detile(in_place, 0, 0, &mut exact, pitch, pitch * height as usize)
                .expect("the staging buffer's bytes are enough");
            assert_ne!(VirtualFree(base.cast(), 0, MEM_RELEASE), 0);
        }
    }
}
