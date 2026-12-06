use super::*;

/// The cells, as `victory-gpu` lays them out.
#[repr(C)]
struct Cells {
    base: u64,
    len: u64,
    deltas: *mut u64,
    slots: *mut u8,
    blocks: *mut u8,
    told: *mut u8,
    any: u8,
    _pad: [u8; 7],
}

const _: () = assert!(size_of::<Cells>() == CELLS_LEN);

/// What the stubs' call was told last, and what it answers.
static ASKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
static ANSWER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

extern "system" fn resolve(block: u64) -> u64 {
    ASKED.store(block, std::sync::atomic::Ordering::Relaxed);
    ANSWER.load(std::sync::atomic::Ordering::Relaxed)
}

/// The pool hooks' link, as `victory-gpu` makes it when the slot lies in
/// none of its regions: the store at the title's address.
extern "system" fn link(at: u64, value: u32) {
    // SAFETY: the test's title memory, which the site's store writes.
    unsafe { (at as *mut u32).write_unaligned(value) };
}

/// The registers a run starts with and ends with (by number; the stack
/// pointer's place unused), the flags, and ymm0 to ymm15.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct State {
    regs: [u64; 16],
    flags: u64,
    ymm: [u8; 512],
}

fn alloc(len: usize, exec: bool) -> usize {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, PAGE_READWRITE, VirtualAlloc,
    };
    // SAFETY: fresh memory of the test's.
    let at = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            len,
            MEM_COMMIT | MEM_RESERVE,
            if exec {
                PAGE_EXECUTE_READWRITE
            } else {
                PAGE_READWRITE
            },
        )
    } as usize;
    assert_ne!(at, 0);
    at
}

/// `fn(state: *mut State)` at `at`: loads the state, runs `span` (which
/// is placed where the returned offset says), and stores the state back.
fn harness(span: &[u8]) -> (Vec<u8>, usize) {
    let mut code = vec![
        0x53, 0x56, 0x57, 0x55, 0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41, 0x57,
    ]; // push rbx..r15
    // xmm6-15 are the caller's (Windows' convention): kept, as the
    // registers above are. Loading ymm6-9 for the span changes them.
    code.extend([0x48, 0x81, 0xec, 0xa0, 0, 0, 0]); // sub rsp, 160
    for k in 6u8..16 {
        // vmovdqu [rsp + 16(k-6)], xmmk
        code.extend([
            0xc5,
            if k < 8 { 0xfa } else { 0x7a },
            0x7f,
            0x84 | (k & 7) << 3,
            0x24,
        ]);
        code.extend((16 * u32::from(k - 6)).to_le_bytes());
    }
    code.push(0x51); // push rcx
    code.extend([0xff, 0xb1, 0x80, 0, 0, 0, 0x9d]); // push qword [rcx+128] ; popfq
    for k in 0u8..16 {
        // vmovdqu ymmk, [rcx + 136 + 32k]
        code.extend([
            0xc5,
            if k < 8 { 0xfe } else { 0x7e },
            0x6f,
            0x81 | (k & 7) << 3,
        ]);
        code.extend((136 + 32 * u32::from(k)).to_le_bytes());
    }
    for reg in (0u8..16).filter(|&r| r != 1 && r != 4) {
        // mov reg, [rcx + 8*reg]
        code.extend([0x48 | (reg >> 3) << 2, 0x8b, 0x81 | (reg & 7) << 3]);
        code.extend((8 * u32::from(reg)).to_le_bytes());
    }
    code.extend([0x48, 0x8b, 0x49, 0x08]); // mov rcx, [rcx+8]
    // 128 bytes of zeros on the stack, for spans that load from it.
    for _ in 0..16 {
        code.extend([0x6a, 0x00]); // push 0
    }
    let at = code.len();
    code.extend(span);
    code.extend([0x48, 0x8d, 0xa4, 0x24, 0x80, 0, 0, 0]); // lea rsp, [rsp+128]
    code.extend([0x51, 0x48, 0x8b, 0x4c, 0x24, 0x08]); // push rcx ; mov rcx, [rsp+8]
    for reg in (0u8..16).filter(|&r| r != 1 && r != 4) {
        // mov [rcx + 8*reg], reg
        code.extend([0x48 | (reg >> 3) << 2, 0x89, 0x81 | (reg & 7) << 3]);
        code.extend((8 * u32::from(reg)).to_le_bytes());
    }
    code.extend([0x9c, 0x58, 0x48, 0x89, 0x81, 0x80, 0, 0, 0]); // pushfq ; pop rax ; mov [rcx+128], rax
    code.extend([0x58, 0x48, 0x89, 0x41, 0x08]); // pop rax ; mov [rcx+8], rax
    for k in 0u8..16 {
        // vmovdqu [rcx + 136 + 32k], ymmk
        code.extend([
            0xc5,
            if k < 8 { 0xfe } else { 0x7e },
            0x7f,
            0x81 | (k & 7) << 3,
        ]);
        code.extend((136 + 32 * u32::from(k)).to_le_bytes());
    }
    code.push(0x59); // pop rcx
    for k in 6u8..16 {
        // vmovdqu xmmk, [rsp + 16(k-6)]
        code.extend([
            0xc5,
            if k < 8 { 0xfa } else { 0x7a },
            0x6f,
            0x84 | (k & 7) << 3,
            0x24,
        ]);
        code.extend((16 * u32::from(k - 6)).to_le_bytes());
    }
    code.extend([0x48, 0x8d, 0xa4, 0x24, 0xa0, 0, 0, 0]); // lea rsp, [rsp+160]
    code.extend([
        0x41, 0x5f, 0x41, 0x5e, 0x41, 0x5d, 0x41, 0x5c, 0x5d, 0x5f, 0x5e, 0x5b,
    ]); // pop r15..rbx
    code.extend([0xc5, 0xf8, 0x77, 0xc3]); // vzeroupper ; ret
    (code, at)
}

/// 32 blocks of title memory, as many of ours, and the cells over them.
struct Heap {
    title: usize,
    ours: usize,
    slots: Vec<u8>,
    blocks: Vec<u8>,
    told: Vec<u8>,
    deltas: Vec<u64>,
    cells: Box<Cells>,
    /// The heap's first byte and length as the stubs compare them.
    mirror: Box<[u64; 2]>,
    /// What the stubs' call was told in the run.
    asked: u64,
}

const LEN: usize = 32 << 16;
const PLAIN_LEN: usize = 0x80000;

/// The title's blocks and ours, the same for every run: registers and
/// stored values that are addresses in them are then the same in each;
/// and memory for the bases of a generated span's plain instructions.
fn memory() -> (usize, usize, usize) {
    static MEMORY: std::sync::OnceLock<(usize, usize, usize)> = std::sync::OnceLock::new();
    *MEMORY.get_or_init(|| {
        (
            alloc(LEN, false),
            alloc(LEN, false),
            alloc(PLAIN_LEN, false),
        )
    })
}

/// Whether `site` is the generator's (`frame_users`).
fn generated(site: &Site) -> bool {
    site.name.starts_with("frame user")
}

impl Heap {
    /// The cells over [`memory`], whose bytes are made as at the start of a
    /// run: zeros and a word a node site loads, or (`pointers`, for the
    /// generated sites) a pointer into the title's memory everywhere, which
    /// a load of an object pointer finds.
    fn new(len: u64, pointers: bool) -> Heap {
        let (title, ours, plain) = memory();
        let middle = (title + LEN / 2) as u64;
        for at in [title, ours] {
            // SAFETY: the test's memory.
            unsafe { std::ptr::write_bytes(at as *mut u8, 0, LEN) };
            if pointers {
                // SAFETY: as above.
                unsafe { std::slice::from_raw_parts_mut(at as *mut u64, LEN / 8) }.fill(middle);
            } else {
                // A word the node site loads (rcx + rax + 48h).
                // SAFETY: inside the test's memory.
                unsafe {
                    ((at + 0x10040 + 0x60 + 0x48) as *mut u64).write(0x0bad_cafe_f00d_d00d)
                };
            }
        }
        // SAFETY: as above.
        unsafe { std::slice::from_raw_parts_mut(plain as *mut u64, PLAIN_LEN / 8) }
            .fill(middle);
        let mut heap = Heap {
            title,
            ours,
            slots: vec![0; LEN / 32 + 1],
            blocks: vec![0; (LEN / 0x10000 + 1) * LINE],
            told: vec![0; (LEN / 0x10000 + 1) * LINE],
            // The even blocks known, the odd ones asked for.
            deltas: (0..=LEN / 0x10000)
                .map(|b| {
                    if b % 2 == 0 {
                        ours.wrapping_sub(title) as u64
                    } else {
                        0
                    }
                })
                .collect(),
            cells: Box::new(Cells {
                base: title as u64,
                len,
                deltas: std::ptr::null_mut(),
                slots: std::ptr::null_mut(),
                blocks: std::ptr::null_mut(),
                told: std::ptr::null_mut(),
                any: 0,
                _pad: [0; 7],
            }),
            mirror: Box::new([0; 2]),
            asked: u64::MAX,
        };
        heap.cells.deltas = heap.deltas.as_mut_ptr();
        heap.cells.slots = heap.slots.as_mut_ptr();
        heap.cells.blocks = heap.blocks.as_mut_ptr();
        heap.cells.told = heap.told.as_mut_ptr();
        heap.mirror = Box::new([heap.cells.base, heap.cells.len]);
        heap
    }

    fn bytes(at: usize) -> Vec<u8> {
        // SAFETY: the test's memory.
        unsafe { std::slice::from_raw_parts(at as *const u8, LEN) }.to_vec()
    }

    /// The registers `site`'s stores land in the title's two blocks with.
    fn state(&self, site: &Site) -> State {
        let t = self.title as u64;
        let mut regs = [0u64; 16];
        regs[0] = 0x60; // rax
        regs[1] = t + 0x10040; // rcx: block 1
        regs[2] = 0x1122_3344_5566_7788; // rdx
        regs[3] = t + 0x308; // rbx
        regs[5] = 0x55; // rbp
        regs[6] = 0x60; // rsi
        regs[7] = t + 0x200; // rdi
        regs[8] = 0x20;
        regs[9] = t + 0x40;
        regs[10] = t + 0x10100;
        regs[11] = 0xabcdef;
        regs[12] = 0x12;
        regs[13] = 0x13;
        regs[14] = t + 0x418;
        regs[15] = 0x1000;
        // The registers some sites' stores go through.
        let over: &[(usize, u64)] = match site.window {
            0x1228e4 => &[(0, 0x10200)],
            0x325bbf3 => &[(6, 0x600)],
            0x325be0c => &[(0, 0x700)],
            0x399c96 => &[(15, 0x800)],
            0x5574df1 => &[(0, 0x10400)],
            0x12639f => &[(2, 0x900)],
            0x13b3def => &[(2, 0xa00)],
            0x555e3ad | 0x555e3c0 => &[(0, 0x10000)],
            0x18853e | 0x2474b9e => &[(0, 0xb00)],
            0x188554 | 0x2474bb4 => &[(0, 0xc00)],
            0x2474a42 | 0x2474a62 => &[(2, 0xd00)],
            0x4e9b4fa | 0x4e9b580 => &[(6, 0xe00)],
            _ => &[],
        };
        for &(reg, offset) in over {
            regs[reg] = t + offset;
        }
        // The special pool's switch: its fresh slot in rsi.
        if site.name.starts_with("special pool slot index") {
            regs[6] = t + 0x600;
        }
        if generated(site) {
            let setup = frame_users::SETUP
                .iter()
                .find(|s| s.0 == site.window)
                .map_or(&[][..], |s| s.1);
            for &(reg, kind, value) in setup {
                regs[reg as usize] = match kind {
                    1 => t + u64::from(value),
                    2 => memory().2 as u64 + u64::from(value),
                    _ => u64::from(value),
                };
            }
        }
        State {
            regs,
            flags: 0xad7,
            ymm: std::array::from_fn(|k| (k as u8).wrapping_mul(7) ^ 0xa5),
        }
    }
}

type Run = unsafe extern "system" fn(*mut State);

/// Fails with `what` and the first offsets where `a` and `b` differ, with
/// their bytes (the arrays are 128 KiB, nearly all zeros).
fn same(a: &[u8], b: &[u8], what: &str) {
    let differ: Vec<String> = (0..a.len().max(b.len()))
        .filter(|&k| a.get(k) != b.get(k))
        .take(12)
        .map(|k| format!("{k:#x}: {:02x?} / {:02x?}", a.get(k), b.get(k)))
        .collect();
    assert!(differ.is_empty(), "{what}: differ at {}", differ.join(", "));
}

/// `window` with the site's loads relative to the instruction pointing at `zeros`, when
/// its span lies in the harness placed at `place`: the bytes the row's tag stands for,
/// moved to where this test runs them.
fn retarget(site: &Site, window: &[u8], place: usize, zeros: usize) -> Vec<u8> {
    let (_, at) = harness(&window[site.span..site.span + site.span_len()]);
    let mut bytes = window.to_vec();
    let mut offset = site.span;
    for insn in site.insns {
        if let Insn::Relative(n, disp) = *insn {
            let end = place + at + (offset - site.span) + n;
            let rel = i32::try_from(zeros as i64 - end as i64).unwrap();
            bytes[offset + disp..offset + disp + 4].copy_from_slice(&rel.to_le_bytes());
        }
        offset += insn.len();
    }
    bytes
}

/// Runs `site`'s span (over `window`, the title's bytes there) as the title has it, and
/// hooked with the heap's cells on and off: (state, title bytes, our bytes) of each.
fn runs(
    site: &Site,
    window: &[u8],
    code: usize,
    slow_at: usize,
) -> [(State, Vec<u8>, Vec<u8>, Heap); 3] {
    std::array::from_fn(|n| {
        let mut heap = Heap::new(if n == 2 { 0 } else { LEN as u64 }, generated(site));
        // (Room for the longest stubs, some kilobytes, after each.)
        let place = code + 0x8000 * (n + 1);
        // The window's bytes, as `apply` would have read them from the image.
        let window = &retarget(site, window, place, code + 0x3f000);
        let span = &window[site.span..site.span + site.span_len()];
        // (A span too short for the jump, a case of the special pool's switch, which the
        // title reaches through its table: five nops before it, where the hooked run jumps
        // to the stub, which goes back after the span.)
        let short = span.len() < 5;
        let padded: Vec<u8> = if short {
            [0x90; 5].iter().chain(span).copied().collect()
        } else {
            span.to_vec()
        };
        let (body, at) = harness(&padded);
        let at_span = at + if short { 5 } else { 0 };
        // SAFETY: the test's code memory, written before it runs.
        unsafe { std::ptr::copy_nonoverlapping(body.as_ptr(), place as *mut u8, body.len()) };
        if n > 0 {
            let to = place + 0x800;
            let stub = stub_with(
                site,
                window,
                window,
                place + at_span,
                to,
                &raw const *heap.cells as usize,
                slow_at,
                heap.mirror.as_ptr() as usize,
                link as *const () as usize,
            )
            .unwrap();
            let jump = crate::console_insn::jump(place + at, to).unwrap();
            // SAFETY: as above.
            unsafe {
                std::ptr::copy_nonoverlapping(stub.as_ptr(), to as *mut u8, stub.len());
                std::ptr::write_bytes((place + at) as *mut u8, 0x90, padded.len());
                std::ptr::copy_nonoverlapping(jump.as_ptr(), (place + at) as *mut u8, 5);
            }
        }
        ANSWER.store(
            heap.ours.wrapping_sub(heap.title) as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        ASKED.store(u64::MAX, std::sync::atomic::Ordering::Relaxed);
        let mut state = heap.state(site);
        // SAFETY: the code just written, of the harness's signature.
        unsafe { std::mem::transmute::<usize, Run>(place)(&mut state) };
        heap.asked = ASKED.load(std::sync::atomic::Ordering::Relaxed);
        let (title, ours) = (Heap::bytes(heap.title), Heap::bytes(heap.ours));
        (state, title, ours, heap)
    })
}

pub(super) fn run() {
    let code = alloc(0x40000, true);
    let slow_at = code + 0x20000;
    let body = slow(slow_at, resolve as *const () as usize).unwrap();
    // SAFETY: the test's code memory.
    unsafe { std::ptr::copy_nonoverlapping(body.as_ptr(), slow_at as *mut u8, body.len()) };
    // (The generated sites the generator's harness could run with its setup.)
    // (And the pool hooks' places.)
    let pools = pool_users::LINKS
        .iter()
        .chain(pool_users::SPECIAL)
        .copied()
        .chain(pool_users::CASES.iter().map(|c| c.1));
    let windows = super::tests::title_windows().expect("the title's windows, for this test");
    let mut missing = 0;
    for site in sites()
        .into_iter()
        .filter(|s| !generated(s) || frame_users::TESTED.contains(&s.window))
        .chain(pools)
    {
        let Some(window) = windows.get(&site.window) else {
            missing += 1; // (a window the private copy of them does not have)
            continue;
        };
        let [
            (plain, title_plain, _, before),
            (hooked, title_hooked, ours_hooked, heap),
            (off, title_off, ours_off, quiet),
        ] = runs(&site, window, code, slow_at);
        let name = site.name;
        let initial = Heap::bytes(Heap::new(0, generated(&site)).title);
        // (Every run has the same title memory; an address in it is
        // compared as its offset there all the same.)
        let status = |s: &State, h: &Heap| State {
            regs: s.regs.map(|r| {
                let off = r.wrapping_sub(h.title as u64);
                if off < 2 * LEN as u64 {
                    off | 1 << 63
                } else {
                    r
                }
            }),
            flags: if site.flags_live { s.flags & 0x8d5 } else { 0 },
            ..*s
        };
        // Registers, ymm0-9 and (where they are read after) the flags as the title's.
        assert_eq!(
            status(&hooked, &heap),
            status(&plain, &before),
            "{name}: hooked"
        );
        if site
            .insns
            .iter()
            .any(|i| matches!(i, Insn::Store(_, Note::Link)))
        {
            // A free list's link: the call, as the title's store, nothing noted.
            same(
                &title_hooked,
                &title_plain,
                &format!("{name}: the link at the title's address"),
            );
            assert!(
                heap.slots.iter().all(|&b| b == 0) && heap.cells.any == 0,
                "{name}: nothing noted"
            );
            continue;
        }
        assert_eq!(
            status(&off, &quiet),
            status(&plain, &before),
            "{name}: hooked, no heap"
        );
        // Hooked: the title's bytes untouched, ours as the title's would be.
        same(
            &title_hooked,
            &initial,
            &format!("{name}: the title's memory is not written"),
        );
        same(
            &ours_hooked,
            &title_plain,
            &format!("{name}: our view has what the title's would"),
        );
        // With no heap in the cells: the store as before, nothing noted.
        same(
            &title_off,
            &title_plain,
            &format!("{name}: no heap, the title's address"),
        );
        same(&ours_off, &initial, &format!("{name}: no heap, not ours"));
        assert!(
            quiet
                .slots
                .iter()
                .chain(&quiet.blocks)
                .chain(&quiet.told)
                .all(|&b| b == 0)
                && quiet.cells.any == 0,
            "{name}: no heap, no notes"
        );
        // The notes: every slot whose bytes changed, its block, the flag; each with the site's note.
        for slot in (0..LEN)
            .filter(|&k| title_plain[k] != initial[k])
            .map(|k| k / 32)
        {
            assert_ne!(heap.slots[slot], 0, "{name}: slot {slot} noted");
            assert_eq!(
                (
                    heap.blocks[((slot * 32) >> 16) * LINE],
                    heap.told[((slot * 32) >> 16) * LINE]
                ),
                (1, 1),
                "{name}: its block"
            );
        }
        assert_eq!(heap.cells.any, 1, "{name}");
        let stores = site
            .insns
            .iter()
            .filter(|i| matches!(i, Insn::Store(..)))
            .count();
        let notes: Vec<u8> = site
            .insns
            .iter()
            .filter_map(|i| match *i {
                Insn::Store(_, note) => Some(note as u8),
                Insn::Plain(_) | Insn::Relative(..) => None,
            })
            .collect();
        let noted: Vec<u8> = heap.slots.iter().copied().filter(|&s| s != 0).collect();
        assert!(
            !noted.is_empty()
                && noted.len() <= 2 * stores
                && noted.iter().all(|s| notes.contains(s)),
            "{name}: {noted:?}"
        );
        // Block 1's way to our view was asked for where a store went there.
        let second = (0x10000..0x20000).any(|k| title_plain[k] != initial[k]);
        if !generated(&site) {
            assert_eq!(
                heap.asked,
                if second { 1 } else { u64::MAX },
                "{name}: asked"
            );
        }
    }
    assert_eq!(missing, 0, "windows of the tables the private copy does not have");
}
