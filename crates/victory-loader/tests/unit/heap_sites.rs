use super::*;

/// What a row holds now that it holds no bytes: a window big enough for its span and the
/// jump into the stub, no two spans meeting, one window to a site, and its TLS loads inside
/// the window. The tables are pinned by their size as well — the same sites, over the same
/// bytes, as the port they come from.
///
/// (That each `Store` really is a store of the length its recipe says, and that a whole span
/// decodes, is the site generator's check, made against the title's bytes; `apply` reads a
/// window from the mapped image and refuses the whole run when its bytes are not what the row
/// hashes to, so a row that says otherwise costs the hooks and never the title.)
#[test]
fn the_sites_hold_windows_that_fit() {
    let all = sites();
    assert_eq!(all.len(), 340, "the sites of the three tables");
    assert_eq!(
        all.iter().map(|s| usize::from(s.len)).sum::<usize>(),
        11_188,
        "the bytes of the windows they name"
    );
    let mut spans: Vec<(usize, usize, &str)> = all
        .iter()
        .map(|s| (s.window + s.span, s.window + s.span + s.span_len(), s.name))
        .collect();
    spans.sort_unstable();
    for w in spans.windows(2) {
        assert!(w[1].0 >= w[0].1, "{} and {} overlap", w[0].2, w[1].2);
    }
    let mut windows: Vec<usize> = all.iter().map(|s| s.window).collect();
    windows.sort_unstable();
    assert_eq!(
        windows.windows(2).filter(|w| w[0] == w[1]).count(),
        0,
        "one window named by two sites"
    );
    for site in &all {
        let len = usize::from(site.len);
        assert!(site.span + site.span_len() <= len, "{}", site.name);
        assert!(site.span_len() >= 5, "{}: room for the jump", site.name);
        assert_ne!(site.digest, 0, "{}", site.name);
        for t in site.tls {
            assert!(
                usize::from(t.at) + 9 <= len,
                "{}: a TLS load past its window",
                site.name
            );
        }
    }
}

/// A site of the tests' and the window its tag stands for, made of code written here. The
/// tables say the same thing about the title's places, from the title's bytes — of which this
/// repository keeps offsets, lengths and hashes only.
fn made(
    name: &'static str,
    window: &[u8],
    tls: &'static [Tls],
    span: usize,
    insns: &'static [Insn],
    flags_live: bool,
) -> Site {
    Site {
        name,
        window: 0x1000,
        len: window.len() as u16,
        digest: Site::tag(window),
        tls,
        span,
        insns,
        flags_live,
    }
}

/// The shapes the tables patch, as code we wrote: a record store of the table fillers, the
/// frame allocator's own stores, a slot given back to its pool, a pool's free-list link (whose
/// flags the title reads after), a span with a branch to move, a window with a TLS-array load,
/// and a case too short for the jump: test material for `Site::window` and for the stubs.
pub(super) fn fixtures() -> Vec<(Site, Vec<u8>)> {
    let mut all = Vec::new();
    let mut put = |window: &[u8], tls, span, insns: &'static [Insn], flags, name| {
        all.push((made(name, window, tls, span, insns, flags), window.to_vec()));
    };
    // and ecx, 7FE0h ; vmovups ymm0, [rdx] ; vmovups [rcx+rsi], ymm0 ; movzx eax, byte
    // [rbx+10h] ; cmp eax, [rbp]  — a record store, flags set again by the cmp.
    put(
        &[
            0x81, 0xe1, 0xe0, 0x7f, 0x00, 0x00, 0xc5, 0xfc, 0x10, 0x02, 0xc5, 0xfc, 0x11,
            0x04, 0x31, 0x0f, 0xb6, 0x43, 0x10, 0x3b, 0x45, 0x00,
        ],
        &[],
        10,
        &[Insn::Store(5, Note::Record)],
        false,
        "record store",
    );
    // lea rdx, [rcx+rax] ; mov [rdi+10h], rdx ; mov rdx, [rcx+rax+48h] ; mov [rbx], rdx ;
    // mov [rcx+rax+48h], rbx — the allocator's own lists, not records.
    put(
        &[
            0x48, 0x8d, 0x14, 0x01, 0x48, 0x89, 0x57, 0x10, 0x48, 0x8b, 0x54, 0x01, 0x48,
            0x48, 0x89, 0x13, 0x48, 0x89, 0x5c, 0x01, 0x48,
        ],
        &[],
        4,
        &[
            Insn::Store(4, Note::Other),
            Insn::Plain(5),
            Insn::Store(3, Note::Other),
            Insn::Store(5, Note::Other),
        ],
        false,
        "lists of the allocator",
    );
    // mov r11, rdx ; mov [rcx], edx ; mov rax, rdx ; and r11, r13 — a slot back to the pool
    // of persistent ones: its first word is the pool's link.
    put(
        &[0x49, 0x89, 0xd3, 0x89, 0x11, 0x48, 0x89, 0xd0, 0x4d, 0x21, 0xcb],
        &[],
        3,
        &[Insn::Store(2, Note::Freed), Insn::Plain(3)],
        false,
        "slot given back",
    );
    // mov [r14], ebp ; lea rdx, [r12+r*8+200h] — a free list's link, and the flags the title
    // reads after it.
    put(
        &[0x41, 0x89, 0x2e, 0x49, 0x8d, 0x94, 0x14, 0x00, 0x00, 0x02, 0x00],
        &[],
        0,
        &[Insn::Store(3, Note::Link), Insn::Plain(8)],
        true,
        "free list's link",
    );
    // mov [rbx], rdx ; jmp rel32 — a store and a branch that moves with the stub.
    put(
        &[0x48, 0x89, 0x13, 0xe9, 0x00, 0x01, 0x00, 0x00],
        &[],
        0,
        &[Insn::Store(3, Note::Other), Insn::Relative(5, 1)],
        false,
        "store and branch",
    );
    // mov rax, gs:[58h] ; mov [rbx], rdx ; mov [rbx+8], rcx — the title's thread's TLS array
    // read, which `crate::tls` may have made a call of its thunk, and two stores after it.
    put(
        &[
            0x65, 0x48, 0x8b, 0x04, 0x25, 0x58, 0x00, 0x00, 0x00, 0x48, 0x89, 0x13, 0x48,
            0x89, 0x4b, 0x08,
        ],
        &[Tls { at: 0, reg: 0 }],
        0,
        &[
            Insn::Plain(9),
            Insn::Store(3, Note::Other),
            Insn::Store(4, Note::Other),
        ],
        false,
        "tls window",
    );
    // mov word ptr [rsi+2], ax — a case too short for a jump of its own (the special pool's
    // switch reaches it through its table).
    put(
        &[0x66, 0x89, 0x46, 0x02],
        &[],
        0,
        &[Insn::Store(4, Note::Record)],
        false,
        "case of the switch",
    );
    // mov qword ptr [r14], 0 ; mov [r14+8], rbx — a node's first two words, filled.
    put(
        &[0x49, 0xc7, 0x06, 0x00, 0x00, 0x00, 0x00, 0x49, 0x89, 0x5e, 0x08],
        &[],
        0,
        &[Insn::Store(7, Note::Other), Insn::Store(4, Note::Other)],
        false,
        "node filled",
    );
    all
}

/// The title's bytes, where a private copy of them is at hand: one window per line, as its
/// offset in the image and its bytes in hex (`VICTORY_HEAP_WINDOWS`). They are the title's
/// code, so they are not in this repository; the tests over the tables run only with them.
pub(super) fn title_windows() -> Option<std::collections::HashMap<usize, Vec<u8>>> {
    let text = std::fs::read_to_string(std::env::var_os("VICTORY_HEAP_WINDOWS")?).ok()?;
    let mut out = std::collections::HashMap::new();
    for line in text.lines() {
        let (at, hex) = line.trim_end().split_once(' ')?;
        let at = usize::from_str_radix(at, 16).ok()?;
        let hex = hex.as_bytes();
        if hex.len() % 2 != 0 {
            return None;
        }
        let mut window = Vec::with_capacity(hex.len() / 2);
        for c in hex.chunks(2) {
            window.push(u8::from_str_radix(std::str::from_utf8(c).ok()?, 16).ok()?);
        }
        out.insert(at, window);
    }
    (!out.is_empty()).then_some(out)
}

/// What `crate::tls` takes is a whole `mov r64, gs:[58h]`, wherever it lies: a window that
/// reached into one — to its first bytes, where the image no longer shows them, or past
/// them, where the row could not name it — would hash bytes the running title does not
/// have. Only the title's own windows show a load to look for (`VICTORY_HEAP_WINDOWS`).
#[test]
fn no_row_holds_bytes_the_tls_redirect_changes() {
    let Some(windows) = title_windows() else {
        return;
    };
    let mut met = 0;
    for site in sites() {
        let Some(here) = windows.get(&site.window) else {
            continue;
        };
        let len = usize::from(site.len);
        assert_eq!(here.len(), len, "{}", site.name);
        for at in 0..len {
            if !begins_a_tls_load(&here[at..]) {
                continue;
            }
            met += 1;
            assert!(
                site.tls.iter().any(|t| usize::from(t.at) == at) && at + 9 <= len,
                "{}: a TLS-array load at +{at:#x} the row neither names nor stops before",
                site.name
            );
        }
    }
    assert!(
        met >= 1,
        "a TLS-array load among the title's windows of the tables"
    );
}

/// A row whose window ends before a TLS-array load is the title's row however far the
/// loader's call reaches: `tls::redirect` writes `call rel32` and four nops over the load's
/// nine bytes, and that displacement is the distance to a page `near()` allocated, which no
/// build gives twice. A window that hashed even the call's first byte would hash the
/// allocation instead of the title — this is the shape of the row at +0x325bbf3, whose window
/// stops with the jump before its load, and it is what the row looked like before it stopped.
#[test]
fn a_window_that_stops_before_a_load_hashes_the_title_not_the_thunk() {
    // mov [rbx], rdx ; mov [rbx+8], rcx ; jmp rel32 ; mov rax, gs:[58h]
    let code: Vec<u8> = [
        &[0x48, 0x89, 0x13, 0x48, 0x89, 0x4b, 0x08][..],
        &[0xe9, 0x00, 0x01, 0x00, 0x00][..],
        &tls_load_insn(0)[..],
    ]
    .concat();
    let insns: &[Insn] = &[
        Insn::Store(3, Note::Other),
        Insn::Store(4, Note::Other),
        Insn::Relative(5, 1),
    ];
    let (base, place) = (0x1_4000_0000usize, 0x1_3ff0_0000usize);
    let stops = made("stops before the load", &code[..12], &[], 0, insns, false);
    let cuts = made("cuts into the load", &code[..14], &[], 0, insns, false);
    let at = base + 0x1000; // `made` places its window there
    let mut made_stub: Option<Vec<u8>> = None;
    for thunk in [0x1_3fe0_0000usize, 0x1_1000_0000] {
        // The image as `crate::tls` left it, with the thunk page here.
        let mut image = code.clone();
        let rel = (thunk as i64 - (at + 12 + 5) as i64) as i32;
        image[12] = 0xe8;
        image[13..17].copy_from_slice(&rel.to_le_bytes());
        image[17..21].copy_from_slice(&[0x0f, 0x1f, 0x40, 0x00]);
        let there = stops
            .window(&image[..12])
            .unwrap_or_else(|| panic!("thunk {thunk:#x}: the title's bytes, stopped short"));
        assert_eq!(there, code[..12], "the same bytes either way");
        let code_of_stub = stub(
            &stops,
            &there,
            at,
            place + 0x100,
            0x7ff6_1234_5678,
            place,
            place + 0x80,
        )
        .unwrap();
        if let Some(first) = &made_stub {
            assert_eq!(first, &code_of_stub, "the stub does not reach the thunk");
        } else {
            made_stub = Some(code_of_stub);
        }
        // The row that hashed into the load: the title's own image is its recorded one, and
        // either redirect is not.
        assert_eq!(cuts.window(&code[..14]).unwrap(), code[..14]);
        assert!(cuts.window(&image[..14]).is_none(), "thunk {thunk:#x}");
    }
}

/// A load a row names in `tls` is one its stub can make a call of: either it lies outside
/// the span the stub replays, where the name only says what the window's tag stands for, or
/// it is a `Plain(9)` of the span, which is the shape `stub_with` turns into a call of the
/// same thunk. Any other shape would go into the stub as the image has it, and the image's
/// call reaches its thunk from the title's place, not from the stub's.
#[test]
fn named_tls_loads_are_whole_instructions_of_the_span() {
    let mut met = 0;
    for site in sites() {
        let end = site.span + site.insns.iter().map(|i| i.len()).sum::<usize>();
        for t in site.tls {
            let at = usize::from(t.at);
            met += 1;
            if at < site.span || at >= end {
                continue; // outside the span: only the window's tag holds its bytes
            }
            let mut offset = site.span;
            let whole = site.insns.iter().any(|insn| {
                let here = offset == at && matches!(*insn, Insn::Plain(9));
                offset += insn.len();
                here
            });
            assert!(
                whole,
                "{}: a TLS load at +{at:#x} of its span that no Plain(9) is",
                site.name
            );
        }
    }
    assert!(met >= 1, "the tables name TLS loads of their own");
}

/// The beginning of a `mov r64, gs:[58h]`, judged from as much of it as a window shows.
/// Whole, this is what `tls_load` takes; cut short by the window's end it is the title's
/// load still, and `crate::tls` takes it no less. A load into rsp it leaves alone.
fn begins_a_tls_load(code: &[u8]) -> bool {
    if code.len() >= 9 {
        return tls_load(code).is_some();
    }
    let nth = |i: usize| code.get(i).copied();
    if nth(0) != Some(0x65) || !matches!(nth(1), Some(0x48) | Some(0x4c)) {
        return false;
    }
    if nth(2).is_some_and(|b| b != 0x8b) {
        return false;
    }
    // The ModRM says which register loads, and only that: 04h-form, and not into rsp.
    if let Some(m) = nth(3) {
        let reg = m >> 3 & 7 | (nth(1).unwrap_or(0x48) & 4) << 1;
        if m & 0xc7 != 0x04 || reg == 4 {
            return false;
        }
    }
    let tail = [0x25, 0x58, 0, 0, 0];
    [4, 5, 6, 7, 8]
        .into_iter()
        .all(|i| nth(i).is_none_or(|b| b == tail[i - 4]))
}

/// A window is the recorded one and only itself: every byte changed at every place, a byte
/// too few, and a byte too many are refused; what fits comes back as the image's own bytes.
#[test]
fn a_window_that_differs_is_not_the_recorded_one() {
    for (site, window) in fixtures() {
        assert_eq!(
            site.window(&window).unwrap(),
            window,
            "{}: the recorded bytes come back",
            site.name
        );
        for at in 0..window.len() {
            let mut other = window.clone();
            other[at] ^= 0x01;
            assert!(
                site.window(&other).is_none(),
                "{}: byte {at} changed",
                site.name
            );
        }
        assert!(
            site.window(&window[..window.len() - 1]).is_none(),
            "{}: a byte too few",
            site.name
        );
        let mut longer = window.clone();
        longer.push(0x90);
        assert!(
            site.window(&longer).is_none(),
            "{}: a byte too many",
            site.name
        );
    }
}

#[test]
fn stores_are_taken_apart_and_made_to_a_register() {
    // vmovups [rcx+rsi], ymm0
    let s = decode(&[0xc5, 0xfc, 0x11, 0x04, 0x31]).unwrap();
    assert_eq!((s.size, s.source), (32, None));
    assert_eq!(s.lea(0), [0x48, 0x8d, 0x04, 0x31]); // lea rax, [rcx+rsi]
    assert_eq!(s.to(2), [0xc5, 0xfc, 0x11, 0x02]); // vmovups [rdx], ymm0
    // vmovups [r9+rsi], ymm0
    let s = decode(&[0xc4, 0xc1, 0x7c, 0x11, 0x04, 0x31]).unwrap();
    assert_eq!(s.lea(0), [0x49, 0x8d, 0x04, 0x31]);
    assert_eq!(s.to(2), [0xc4, 0xe1, 0x7c, 0x11, 0x02]);
    // vmovups [r10+r8], ymm0
    let s = decode(&[0xc4, 0x81, 0x7c, 0x11, 0x04, 0x02]).unwrap();
    assert_eq!(s.lea(0), [0x4b, 0x8d, 0x04, 0x02]);
    assert_eq!(s.to(1), [0xc4, 0xe1, 0x7c, 0x11, 0x01]);
    // mov [rbx], rdx
    let s = decode(&[0x48, 0x89, 0x13]).unwrap();
    assert_eq!((s.size, s.source), (8, Some(2)));
    assert_eq!(s.lea(0), [0x48, 0x8d, 0x03]);
    assert_eq!(s.to(1), [0x48, 0x89, 0x11]);
    // mov [rcx], edx
    let s = decode(&[0x89, 0x11]).unwrap();
    assert_eq!((s.size, s.source), (4, Some(2)));
    assert_eq!(s.to(3), [0x89, 0x13]);
    // mov qword [r14], 0
    let s = decode(&[0x49, 0xc7, 0x06, 0, 0, 0, 0]).unwrap();
    assert_eq!((s.size, s.source), (8, None));
    assert_eq!(s.lea(0), [0x49, 0x8d, 0x06]);
    assert_eq!(s.to(2), [0x48, 0xc7, 0x02, 0, 0, 0, 0]);
    // mov [r14+8], rbx
    let s = decode(&[0x49, 0x89, 0x5e, 0x08]).unwrap();
    assert_eq!((s.size, s.source), (8, Some(3)));
    assert_eq!(s.lea(0), [0x49, 0x8d, 0x46, 0x08]);
    assert_eq!(s.to(2), [0x48, 0x89, 0x1a]);
    // mov [r14+10h], eax
    let s = decode(&[0x41, 0x89, 0x46, 0x10]).unwrap();
    assert_eq!((s.size, s.source), (4, Some(0)));
    assert_eq!(s.lea(1), [0x49, 0x8d, 0x4e, 0x10]);
    assert_eq!(s.to(2), [0x40, 0x89, 0x02]);
    // mov [r12+rax*8+100h], r9d
    let s = decode(&[0x45, 0x89, 0x8c, 0xc4, 0x00, 0x01, 0x00, 0x00]).unwrap();
    assert_eq!((s.size, s.source), (4, Some(9)));
    assert_eq!(s.lea(0), [0x49, 0x8d, 0x84, 0xc4, 0x00, 0x01, 0x00, 0x00]);
    // mov [rcx], ah: the high byte of rax.
    assert_eq!(decode(&[0x88, 0x21]).unwrap().source, Some(0));
    // Not taken: the stack, an address relative to the instruction, a
    // load, a register, a lock.
    assert!(decode(&[0x48, 0x89, 0x04, 0x24]).is_none());
    assert!(decode(&[0x48, 0x89, 0x05, 0, 0, 0, 0]).is_none());
    assert!(decode(&[0x48, 0x8b, 0x13]).is_none());
    assert!(decode(&[0x48, 0x89, 0xd3]).is_none());
    assert!(decode(&[0xf0, 0x48, 0x89, 0x13]).is_none());
    assert!(decode(&[0xc5, 0xfc, 0x10, 0x04, 0x31]).is_none());
}

/// A pool's free-list link, as `victory-gpu` gives it to the pool hooks. Only its place is
/// of use here: the stubs of the fixtures are made, never run.
extern "system" fn no_link(_: u64, _: u32) {}

/// Each fixture's span becomes a stub, and the stub goes back to where the span ends. (The
/// store given back to a pool is made a call of the pool's link, so a link is named.)
#[test]
fn every_fixture_site_has_a_stub() {
    let (base, place) = (0x1_4000_0000usize, 0x1_3ff0_0000usize);
    for (site, window) in fixtures() {
        let at = base + site.window + site.span;
        let code = stub_with(
            &site,
            &window,
            &window,
            at,
            place + 0x100,
            0x7ff6_1234_5678,
            place,
            place + 0x80,
            no_link as *const () as usize,
        )
        .unwrap_or_else(|| panic!("{}", site.name));
        // Back to the title's code after the span.
        let back = i32::from_le_bytes(code[code.len() - 4..].try_into().unwrap()) as i64;
        assert_eq!(
            (place + 0x100 + code.len()) as i64 + back,
            (at + site.span_len()) as i64,
            "{}",
            site.name
        );
    }
    assert!(slow(place, 0x7ff6_0000_1000).is_some());
}

/// The tables themselves, over the title's bytes: a row's tag is what the bytes at its place
/// hash to, they come back unchanged, and its span makes a stub. Only with a private copy of
/// the windows (`VICTORY_HEAP_WINDOWS`), which are the title's code and so not here; the
/// fixtures above are what a stub is asked of without them.
#[test]
fn every_site_of_the_tables_has_a_stub() {
    let Some(windows) = title_windows() else {
        return;
    };
    let (base, place) = (0x1_4000_0000usize, 0x1_3ff0_0000usize);
    for site in sites() {
        let window = windows.get(&site.window).unwrap_or_else(|| {
            panic!("{}: no window of the title's at {:#x}", site.name, site.window)
        });
        assert_eq!(window.len(), usize::from(site.len), "{}", site.name);
        assert_eq!(&site.window(window).unwrap(), window, "{}", site.name);
        for at in 0..window.len() {
            let mut other = window.clone();
            other[at] ^= 0x01;
            assert!(site.window(&other).is_none(), "{}: byte {at}", site.name);
        }
        let at = base + site.window + site.span;
        let code = stub(&site, window, at, place + 0x100, 0x7ff6_1234_5678, place, place + 0x80)
            .unwrap_or_else(|| panic!("{}", site.name));
        let back = i32::from_le_bytes(code[code.len() - 4..].try_into().unwrap()) as i64;
        assert_eq!(
            (place + 0x100 + code.len()) as i64 + back,
            (at + site.span_len()) as i64,
            "{}",
            site.name
        );
    }
}

/// A window whose TLS-array load `crate::tls` redirected (the title's `mov rax, gs:[58h]`
/// made `call thunk; nop4`) is the title's still: its stub calls the same thunk through the
/// register the load loaded, and is otherwise the stub of the title's bytes. Over the
/// fixtures, and over the tables wherever a private copy of the title's bytes is at hand.
#[test]
fn tls_redirected_loads_are_the_titles_and_call_the_same_thunk() {
    let mut met = 0;
    for (site, window) in fixtures() {
        met += redirected(&site, &window) as usize;
    }
    for (site, window) in table_fixtures() {
        met += redirected(&site, &window) as usize;
    }
    assert!(
        met >= 1,
        "a window with a TLS-array load among the fixtures (the tables have them at +0x399cdf,
         +0x399d03 and +0x399e04)"
    );
}

/// The title's windows of the tables, where they are at hand (`VICTORY_HEAP_WINDOWS`): empty
/// without them, so a test over them runs the fixtures alone.
fn table_fixtures() -> Vec<(Site, Vec<u8>)> {
    let Some(windows) = title_windows() else {
        return Vec::new();
    };
    sites()
        .into_iter()
        .filter_map(|s| windows.get(&s.window).map(|w| (s, w.clone())))
        .collect()
}

/// `site` with its window made the way `crate::tls` leaves it (every TLS-array load a call of
/// its thunk, 32 bytes apart): that it is the title's window still, that a window which is
/// not its redirect is not, and that its stub is the stub of the title's bytes with the load
/// made a call of the same thunk. Whether the window had a load to redirect at all.
fn redirected(site: &Site, window: &[u8]) -> bool {
    let (base, place, thunks) = (0x1_4000_0000usize, 0x1_3ff0_0000usize, 0x1_3fe0_0000usize);
    // The image as `crate::tls` leaves it (thunk per register, 32 bytes each).
    let mut found = window.to_vec();
    let mut loads = vec![];
    let mut i = 0;
    while i + 9 <= found.len() {
        if let Some(reg) = tls_load(&found[i..]) {
            let thunk = thunks + 32 * usize::from(reg);
            let rel = (thunk as i64 - (base + site.window + i + 5) as i64) as i32;
            found[i] = 0xe8;
            found[i + 1..i + 5].copy_from_slice(&rel.to_le_bytes());
            found[i + 5..i + 9].copy_from_slice(&[0x0f, 0x1f, 0x40, 0x00]);
            loads.push((i, reg, thunk));
            i += 9;
        } else {
            i += 1;
        }
    }
    if loads.is_empty() {
        return false;
    }
    assert_eq!(&site.window(&found).unwrap(), window, "{}", site.name);
    let mut other = found.clone();
    other[loads[0].0 + 5] = 0x90;
    assert!(
        site.window(&other).is_none(),
        "{}: not the redirect's nop",
        site.name
    );
    let at = base + site.window + site.span;
    let (to, cells, mirror) = (place + 0x100, 0x7ff6_1234_5678, place + 0x80);
    let plain = stub_with(site, window, window, at, to, cells, place, mirror, 0).unwrap();
    let redirected = stub_with(site, window, &found, at, to, cells, place, mirror, 0)
        .unwrap_or_else(|| panic!("{}", site.name));
    // A call of the thunk is longer than the load it replaces, and the stub's own branches
    // reach across it: what the two stubs owe each other is the sequences, and the length.
    let holds = |code: &[u8], seq: &[u8]| code.windows(seq.len()).any(|w| w == seq);
    let mut longer = 0;
    for &(i, reg, thunk) in &loads {
        if !(site.span..site.span + site.span_len()).contains(&i) {
            continue; // after the span: neither stub holds the load
        }
        let mut call = vec![0x48 | reg >> 3, 0xb8 | reg & 7];
        call.extend((thunk as u64).to_le_bytes());
        if reg >= 8 {
            call.push(0x41);
        }
        call.extend([0xff, 0xd0 | reg & 7]);
        assert!(
            holds(&plain, &tls_load_insn(reg)[..]),
            "{}: the plain stub holds the title's load",
            site.name
        );
        assert!(
            holds(&redirected, &call),
            "{}: the redirected stub calls the same thunk",
            site.name
        );
        assert!(
            !holds(&plain, &call),
            "{}: the plain stub does not",
            site.name
        );
        longer += call.len() - 9;
    }
    assert_eq!(redirected.len(), plain.len() + longer, "{}", site.name);
    for (code, what) in [(&plain, "as the title has it"), (&redirected, "redirected")] {
        // Back to the title's code after the span, from each stub's own end.
        let back = i32::from_le_bytes(code[code.len() - 4..].try_into().unwrap()) as i64;
        assert_eq!(
            (to + code.len()) as i64 + back,
            (at + site.span_len()) as i64,
            "{}: {} jumps back",
            site.name,
            what
        );
    }
    true
}

/// Each hooked site run as code in memory of a test's, twice, once as the
/// title has it and once hooked: what the hooked one writes goes to the
/// other copy of the heap that the cells name, the notes are made, the
/// registers and the flags come out the same.
#[cfg(windows)]
#[test]
fn hooked_stores_write_through_our_view_and_note_their_slots() {
    // A run needs the code itself, which is not in this repository.
    if title_windows().is_none() {
        return;
    }
    stub_tests::run();
}

/// `P0-A12`: distinguishes clean preflight refusal (`patched == 0` or mismatched
/// bytes -> `ApplyError::Refused`, safe fallback) from partial-patch failure
/// (`patched > 0` -> `ApplyError::PartialPatch`, unrecoverable abort).
#[test]
fn w1_heap_sites_apply_error_distinguishes_clean_refusal_and_partial_patch() {
    let clean = classify_patch_failure(0, 12, "VirtualProtect failed".to_owned());
    assert!(!clean.is_partial_patch());
    assert_eq!(clean, ApplyError::Refused("VirtualProtect failed".to_owned()));
    assert_eq!(clean.reason(), "VirtualProtect failed");

    // `P0-4 (A12)`: failure AFTER writing even the first site (`patched + 1 == 1`,
    // e.g. `VirtualProtect` restore or `FlushInstructionCache` failure) MUST be
    // classified as `PartialPatch` so `run.rs` aborts before `spawn_main`.
    let first_post_write = classify_patch_failure(1, 12, "FlushInstructionCache failed".to_owned());
    assert!(first_post_write.is_partial_patch());
    assert_eq!(
        first_post_write,
        ApplyError::PartialPatch {
            patched: 1,
            total: 12,
            reason: "FlushInstructionCache failed".to_owned(),
        }
    );

    let partial = classify_patch_failure(5, 12, "VirtualProtect failed mid-loop".to_owned());
    assert!(partial.is_partial_patch());
    assert_eq!(
        partial,
        ApplyError::PartialPatch {
            patched: 5,
            total: 12,
            reason: "VirtualProtect failed mid-loop".to_owned(),
        }
    );
    assert!(partial.to_string().contains("5/12"));

    #[cfg(windows)]
    {
        // A mismatched image buffer returns a clean `ApplyError::Refused` without
        // modifying any byte of the buffer.
        let (site, _) = fixtures().into_iter().next().unwrap();
        let buf = vec![0xCCu8; site.window + usize::from(site.len) + 16];
        // SAFETY: read-only preflight check over our live local buffer.
        let err = unsafe { apply(buf.as_ptr() as usize, buf.len(), 0, 0, &[site]) }.unwrap_err();
        assert!(!err.is_partial_patch(), "mismatched bytes must be a clean refusal: {err}");
        assert!(buf.iter().all(|&b| b == 0xCC));
    }
}
