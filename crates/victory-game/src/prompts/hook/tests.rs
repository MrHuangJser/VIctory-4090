use std::ffi::{CStr, c_char, c_void};
use std::sync::Mutex;

use super::super::fixtures::{icon_movie, known_icons};
use super::{
    InMemory, LARGEST_MOVIE_BYTES, Location, Request, TEXT_BUFFER_BYTES, TITLE, Title,
    UiString, UiText, address_text, movie_address,
};

/// A UI runtime string block: twelve bytes of header, then the text and
/// its NUL, in words so that it is aligned like the title's.
fn block(text: &[u8]) -> Vec<u64> {
    let mut bytes = vec![0u8; 12];
    bytes.extend(text);
    bytes.push(0);
    bytes.resize(bytes.len().next_multiple_of(8), 0);
    let (words, _) = bytes.as_chunks::<8>();
    words.iter().map(|word| u64::from_le_bytes(*word)).collect()
}

fn string(block: &[u64]) -> UiString {
    UiString(block.as_ptr().addr())
}

#[test]
fn an_address_in_memory_gives_its_address_length_and_tag() {
    assert_eq!(
        InMemory::parse("memory:$00000000DEADBEEF,300,0:tag-one"),
        Some(InMemory {
            address: 0xDEAD_BEEF,
            len: 300,
            tag: "tag-one",
        })
    );
}

#[test]
fn other_addresses_are_not_in_memory() {
    for text in [
        "disk:/our/movie",
        "memory:$0000000000000000,10,0:tag",
        "memory:$00000000DEADBEEF,0,0:tag",
        "memory:$00000000DEADBEEF,7,0:tag",
        "memory:$00000000DEADBEEF,ten,0:tag",
        "memory:$00000000DEADBEEF,10,0",
        "memory:$XYZ,10,0:tag",
    ] {
        assert_eq!(InMemory::parse(text), None, "{text}");
    }
    let too_large = format!("memory:$00000000DEADBEEF,{},0:tag", LARGEST_MOVIE_BYTES + 1);
    assert_eq!(InMemory::parse(&too_large), None);
    assert!(InMemory::parse("memory:$00000000DEADBEEF,8,0:tag").is_some());
}

#[test]
fn our_address_text_parses_back_to_our_movie() {
    let movie = [1u8; 9];

    let text = address_text(&movie, "our.movie").unwrap();

    assert_eq!(
        InMemory::parse(text.to_str().unwrap()),
        Some(InMemory {
            address: movie.as_ptr().addr(),
            len: 9,
            tag: "victory:our.movie",
        })
    );
}

#[test]
fn a_string_gives_its_text_whatever_its_flag_bits() {
    let block = block(b"memory:$1,2,0:tag");

    // SAFETY: the block is ours and ends in a NUL.
    let read = unsafe { UiText::read(UiString(block.as_ptr().addr() | 2)) };

    assert_eq!(read.as_ref().map(UiText::as_str), Some("memory:$1,2,0:tag"));
}

#[test]
fn a_null_an_empty_an_overlong_or_a_wrapping_string_gives_nothing() {
    let empty = block(b"");
    let longest = block(&[b'a'; TEXT_BUFFER_BYTES - 1]);
    let overlong = block(&[b'a'; TEXT_BUFFER_BYTES]);

    // SAFETY: a null string and one whose text would start past the end
    // of the address space are not read; the blocks are ours, end in a
    // NUL and are read no further than it.
    let read = unsafe {
        [
            UiText::read(UiString(1)).is_some(),
            UiText::read(UiString(usize::MAX)).is_some(),
            UiText::read(string(&empty)).is_some(),
            UiText::read(string(&longest)).is_some(),
            UiText::read(string(&overlong)).is_some(),
        ]
    };

    assert_eq!(read, [false, false, false, true, false]);
}

#[test]
fn only_two_kinds_of_request_are_acted_on() {
    assert_eq!(Request::try_from(0), Ok(Request::HandedOver));
    assert_eq!(Request::try_from(3), Ok(Request::LoadedByAMovie));
    for kind in [1, 2, 4, u32::MAX] {
        assert_eq!(Request::try_from(kind), Err(kind));
    }
}

/// A stand-in for the title's function: the answer is the string its
/// first argument names.
unsafe extern "system" fn build_address(
    this: *mut c_void,
    out: *mut UiString,
    _: *const Location,
) {
    // SAFETY: the test passes a live answer slot.
    unsafe { out.write(UiString(this.addr())) };
}

static ASSIGNED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// A stand-in for the title's string assignment: it records the text.
unsafe extern "system" fn assign_string(_: *mut UiString, text: *const c_char) {
    // SAFETY: the hook passes NUL-terminated text.
    let text = unsafe { CStr::from_ptr(text) }.to_str().unwrap().to_owned();
    ASSIGNED.lock().unwrap().push(text);
}

/// Asks the hook as the UI runtime would: `kind` of request, the name
/// `name` names, and the store's answer `answer` names. Returns the
/// texts the hook assigned.
fn ask(kind: u32, name: &[u64], answer: &[u64]) -> Vec<String> {
    let location = Location {
        kind,
        name: string(name),
    };
    let mut out = UiString(0);
    movie_address(
        answer.as_ptr().cast_mut().cast(),
        &raw mut out,
        &raw const location,
    );
    assert_eq!(out.0, answer.as_ptr().addr());
    std::mem::take(&mut *ASSIGNED.lock().unwrap())
}

fn in_memory(movie: &[u8], tag: &str) -> Vec<u64> {
    block(
        format!(
            "memory:${:016X},{},0:{tag}",
            movie.as_ptr().addr(),
            movie.len()
        )
        .as_bytes(),
    )
}

#[test]
fn a_movie_loaded_by_name_is_answered_with_the_redrawn_copy_of_what_the_store_holds() {
    assert!(
        TITLE
            .set(Title {
                build_address,
                assign_string,
            })
            .is_ok()
    );
    let name = block(b"our.movie");
    let icons = icon_movie(&known_icons());
    let again = icons.clone();
    let other = [&b"GFX\x0b"[..], &13u32.to_le_bytes(), &[0; 5]].concat();
    let (one, two) = (in_memory(&icons, "tag-one"), in_memory(&again, "tag-two"));

    // Nothing is kept yet: the title's answer stands.
    assert_eq!(ask(3, &name, &one), [""; 0]);

    assert_eq!(ask(0, &name, &one), [""; 0]);
    let served = ask(3, &name, &one);
    assert_eq!(served.len(), 1);
    let ours = InMemory::parse(&served[0]).unwrap();
    assert_eq!(ours.tag, "victory:our.movie");
    assert_ne!(ours.address, icons.as_ptr().addr());
    // Only a movie loaded by a movie is answered with the copy.
    assert_eq!(ask(2, &name, &one), [""; 0]);

    // The same movie under another tag shares the copy.
    assert_eq!(ask(0, &name, &two), [""; 0]);
    assert_eq!(ask(3, &name, &two), served);

    // The tag at another address is not the movie the copy was made of.
    let moved = in_memory(&again, "tag-one");
    assert_eq!(ask(3, &name, &moved), [""; 0]);

    // Another movie handed over under the tag ends the copy's use there.
    let replaced = in_memory(&other, "tag-one");
    assert_eq!(ask(0, &name, &replaced), [""; 0]);
    assert_eq!(ask(3, &name, &one), [""; 0]);
    assert_eq!(ask(3, &name, &two), served);
}
