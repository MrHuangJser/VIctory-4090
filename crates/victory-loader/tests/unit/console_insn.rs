use super::*;

#[test]
fn wait_instructions_are_replaced_inside_sixteen_aligned_bytes() {
    let word = u128::from_le_bytes([1, 2, 3, 4, 5, 6, 7, 0x0f, 0x01, 0xfb, 11, 12, 13, 14, 15, 16]);
    let new = with_patch(word, 0x1007, &[0xf3, 0x90, 0x90]).unwrap();
    assert_eq!(new.to_le_bytes(), [1, 2, 3, 4, 5, 6, 7, 0xf3, 0x90, 0x90, 11, 12, 13, 14, 15, 16]);
    assert!(with_patch(word, 0x100d, &[0; 3]).is_some());
    assert!(with_patch(word, 0x100e, &[0; 3]).is_none(), "crosses into the next sixteen");
}

/// `monitorx; mwaitx; ret` in a page of its own: each is replaced at its first fault,
/// and the page is protected as before.
#[test]
fn a_wait_faults_once_and_the_page_keeps_its_protection() {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        VirtualProtect, VirtualQuery,
    };
    // SAFETY: memory of our own, read, written and run within its page.
    unsafe {
        let page = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE).cast::<u8>();
        assert!(!page.is_null());
        let code = [0x0f, 0x01, 0xfa, 0x0f, 0x01, 0xfb, 0xc3];
        // The first over the end of its aligned eight bytes, as the title's is; and one
        // over the end of its sixteen (at 46), which is left alone.
        std::ptr::copy_nonoverlapping(code.as_ptr(), page.add(6), code.len());
        std::ptr::copy_nonoverlapping(code.as_ptr(), page.add(46), code.len());
        let mut old = 0;
        assert_ne!(VirtualProtect(page.cast(), 4096, PAGE_EXECUTE_READ, &mut old), 0);
        let at = page as usize;
        let mut context: CONTEXT = std::mem::zeroed();
        for rip in [at + 6, at + 9, at + 46] {
            context.Rip = rip as u64;
            assert_eq!(emulate(&mut context), CONTINUE_EXECUTION);
            assert_eq!(context.Rip, rip as u64 + 3);
        }
        if patches_waits() {
            let now = std::slice::from_raw_parts(page.add(6), 7);
            assert_eq!(now, [0x0f, 0x1f, 0x00, 0xf3, 0x90, 0x90, 0xc3]);
            // They run now.
            let run: extern "system" fn() = std::mem::transmute(page.add(6));
            run();
            // A second thread that faulted at the same place meanwhile.
            assert!(patch(at + 6, [0x0f, 0x01, 0xfa], [0x0f, 0x1f, 0x00]));
            assert!(!patch(at + 46, [0x0f, 0x01, 0xfa], [0x0f, 0x1f, 0x00]), "crosses its sixteen bytes");
        }
        assert_eq!(std::slice::from_raw_parts(page.add(46), 3), [0x0f, 0x01, 0xfa]);
        let mut m: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
        VirtualQuery(page.cast(), &mut m, size_of_val(&m));
        assert_eq!(m.Protect, PAGE_EXECUTE_READ);
        VirtualFree(page.cast(), 0, MEM_RELEASE);
    }
}

/// A `clzero` on a line that is committed but write-protected, as the write watch guards
/// title memory, zeroes it through a fault the guard resolves ([`zero_through_fault`]),
/// alone and as the first line of the 12-byte loop; before, the emulation refused the line
/// and the illegal instruction ended the run. On free memory it is still the title's.
#[test]
fn clzero_on_a_guarded_line_goes_through_the_guard() {
    use std::sync::atomic::AtomicUsize;
    use windows_sys::Win32::Foundation::STATUS_ACCESS_VIOLATION;
    use windows_sys::Win32::System::Diagnostics::Debug::{AddVectoredExceptionHandler, EXCEPTION_POINTERS, RemoveVectoredExceptionHandler};
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, PAGE_READONLY, PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualProtect,
    };
    /// The page the stand-in guard opens, and how often it did.
    static GUARDED: AtomicUsize = AtomicUsize::new(0);
    static OPENED: AtomicUsize = AtomicUsize::new(0);
    /// As the write watch's handler: a write to the guarded page opens it.
    unsafe extern "system" fn guard(info: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: Windows hands the handler a valid record.
        let record = unsafe { &*(*info).ExceptionRecord };
        let page = GUARDED.load(Relaxed);
        let at = record.ExceptionInformation[1];
        if record.ExceptionCode == STATUS_ACCESS_VIOLATION && page != 0 && (page..page + 4096).contains(&at) {
            let mut old = 0;
            // SAFETY: the test's own page.
            unsafe { VirtualProtect(page as *const _, 4096, PAGE_READWRITE, &mut old) };
            OPENED.fetch_add(1, Relaxed);
            return CONTINUE_EXECUTION;
        }
        0
    }
    // SAFETY: memory and code of our own; the handler only acts on the guarded page.
    unsafe {
        let code = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
        let page = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) as usize;
        assert!(code != 0 && page != 0);
        let guard_on = |page: usize| {
            std::ptr::write_bytes(page as *mut u8, 0xaa, 4096);
            let mut old = 0;
            assert_ne!(VirtualProtect(page as *const _, 4096, PAGE_READONLY, &mut old), 0);
            GUARDED.store(page, Relaxed);
        };
        let handler = AddVectoredExceptionHandler(1, Some(guard));
        assert!(!handler.is_null());
        let bytes = |at: usize, n: usize| std::slice::from_raw_parts(at as *const u8, n).to_vec();

        // Alone: the line `rax` is in.
        std::ptr::copy_nonoverlapping([0x0f, 0x01, 0xfc, 0xc3].as_ptr(), (code + 16) as *mut u8, 4);
        guard_on(page);
        let mut context: CONTEXT = std::mem::zeroed();
        context.Rip = code as u64 + 16;
        context.Rax = page as u64 + 64 + 8;
        let opened = OPENED.load(Relaxed);
        assert_eq!(emulate(&mut context), CONTINUE_EXECUTION, "a clzero on a guarded line");
        assert_eq!(context.Rip, code as u64 + 19);
        assert!(OPENED.load(Relaxed) > opened, "through the guard");
        assert!(bytes(page + 64, 64).iter().all(|&b| b == 0));
        assert!(bytes(page, 64).iter().chain(&bytes(page + 128, 4096 - 128)).all(|&b| b == 0xaa));

        // The 12-byte loop against rdx, its first line guarded: that line, then the loop
        // goes on at the next one (the same instruction again).
        std::ptr::copy_nonoverlapping(
            [0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xd0, 0x72, 0xf4, 0xc3].as_ptr(),
            (code + 32) as *mut u8,
            13,
        );
        guard_on(page);
        let mut context: CONTEXT = std::mem::zeroed();
        context.Rip = code as u64 + 32;
        context.Rax = page as u64;
        context.Rdx = page as u64 + 192;
        assert_eq!(emulate(&mut context), CONTINUE_EXECUTION, "a clzero loop whose first line is guarded");
        assert_eq!(context.Rax, page as u64 + 64, "the first line, then the loop goes on");
        assert!(bytes(page, 64).iter().all(|&b| b == 0));

        RemoveVectoredExceptionHandler(handler);
        GUARDED.store(0, Relaxed);
        // Free memory: the exception stays the title's.
        VirtualFree(page as *mut _, 0, MEM_RELEASE);
        let mut context: CONTEXT = std::mem::zeroed();
        context.Rip = code as u64 + 16;
        context.Rax = page as u64;
        assert_eq!(emulate(&mut context), 0, "a clzero on free memory");
        VirtualFree(code as *mut _, 0, MEM_RELEASE);
    }
}

/// `clzero` loops run as plain stores: the lines they name are zero and no other byte,
/// and the pointer, the scratch register and the flags come out as from the loop.
#[test]
fn a_clzero_loop_becomes_plain_stores() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree};
    // Against rdx (rm rax, reg rdx) and against rcx, the scratch register.
    for (cmp, by) in [([0x48, 0x39, 0xd0], 2), ([0x48, 0x39, 0xc8], 1), ([0x4c, 0x39, 0xc0], 8)] {
        // SAFETY: memory of our own, written and run inside it.
        unsafe {
            let page = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
            assert_ne!(page, 0);
            // A function of (start, end): the start in rax, the end in its register, the
            // loop at 16, and what rax became.
            let mut head = vec![0x48, 0x89, 0xc8]; // mov rax, rcx
            match by {
                1 => head.extend([0x48, 0x89, 0xd1]),  // mov rcx, rdx
                8 => head.extend([0x49, 0x89, 0xd0]),  // mov r8, rdx
                _ => {}
            }
            head.resize(16, 0x90);
            let mut code = head;
            code.extend([0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40]);
            code.extend(cmp);
            code.extend([0x72, 0xf4]);
            code.push(0xc3);
            std::ptr::copy_nonoverlapping(code.as_ptr(), page as *mut u8, code.len());
            let mut context: CONTEXT = std::mem::zeroed();
            let mut block = vec![0xaau8; 64 * 8 + 64];
            let base = block.as_mut_ptr() as usize;
            let first = base.next_multiple_of(64);
            // The fault itself: emulated whole, and replaced.
            context.Rip = page as u64 + 16;
            context.Rax = first as u64;
            context.Rdx = first as u64 + 128;
            context.Rcx = context.Rdx;
            context.R8 = context.Rdx;
            assert_eq!(emulate(&mut context), CONTINUE_EXECUTION);
            assert_eq!((context.Rip, context.Rax), (page as u64 + 28, first as u64 + 128));
            if patches_clzero() {
                assert_eq!(*((page + 16) as *const u8), 0xe9, "a jump");
                block.fill(0xaa);
                let run: extern "system" fn(usize, usize) -> usize = std::mem::transmute(page);
                // From inside a line to inside the third: whole lines, one past the end.
                assert_eq!(run(first + 8, first + 130), first + 8 + 128);
                let at = first - base;
                assert!(block[at..at + 128].iter().all(|&b| b == 0));
                assert!(block[..at].iter().chain(&block[at + 128..]).all(|&b| b == 0xaa));
                // An end at the start: one line.
                block.fill(0xaa);
                assert_eq!(run(first, first), first + 64);
                assert!(block[at..at + 64].iter().all(|&b| b == 0) && block[at + 64] == 0xaa);
            }
            VirtualFree(page as *mut _, 0, MEM_RELEASE);
        }
    }
    assert!(clzero_stub(0x1000, 0x2000, [0x48, 0x39, 0xc0]).is_none(), "against rax itself");
}

/// `extrq` / `insertq` with immediates run as SSE2 after their first fault: the result is
/// the emulation's, and the borrowed register and the others come out as they went in.
#[test]
fn an_sse4a_instruction_becomes_sse2() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree};
    let (a, b, c) = ([0x0123_4567_89ab_cdefu64, 0x1111_2222_3333_4444], [0xfedc_ba98_7654_3210u64, 0x5555_6666_7777_8888], [7u64, 9]);
    // (instruction, xmm0 then xmm1 then xmm2 expected after it)
    let cases: [([u8; 6], [[u64; 2]; 3]); 6] = [
        ([0xf2, 0x0f, 0x78, 0xc1, 16, 16], [[decode::insertq(a[0], b[0], 16, 16), 0], b, c]),
        ([0xf2, 0x0f, 0x78, 0xc8, 8, 4], [a, [decode::insertq(b[0], a[0], 8, 4), 0], c]),
        ([0xf2, 0x0f, 0x78, 0xc0, 4, 60], [[decode::insertq(a[0], a[0], 4, 60), 0], b, c]),
        ([0xf2, 0x0f, 0x78, 0xc1, 0, 0], [[b[0], 0], b, c]),
        ([0x66, 0x0f, 0x78, 0xc0, 12, 8], [[decode::extrq(a[0], 12, 8), 0], b, c]),
        ([0x66, 0x0f, 0x78, 0xc1, 0, 3], [a, [decode::extrq(b[0], 0, 3), 0], c]),
    ];
    for (insn, want) in cases {
        // SAFETY: memory of our own, written and run inside it.
        unsafe {
            let page = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
            assert_ne!(page, 0);
            // fn(xmm0 at rcx, xmm1 at rdx, xmm2 at r8): loads them, the instruction at 16,
            // stores them back.
            let mut code = vec![0xf3, 0x0f, 0x6f, 0x01, 0xf3, 0x0f, 0x6f, 0x0a, 0xf3, 0x41, 0x0f, 0x6f, 0x10];
            code.resize(16, 0x90);
            code.extend(insn);
            code.extend([0xf3, 0x0f, 0x7f, 0x01, 0xf3, 0x0f, 0x7f, 0x0a, 0xf3, 0x41, 0x0f, 0x7f, 0x10, 0xc3]);
            std::ptr::copy_nonoverlapping(code.as_ptr(), page as *mut u8, code.len());
            let mut context: CONTEXT = std::mem::zeroed();
            context.Rip = page as u64 + 16;
            assert_eq!(emulate(&mut context), CONTINUE_EXECUTION);
            assert_eq!(context.Rip, page as u64 + 22);
            if patches_sse4a() {
                assert_eq!(*((page + 16) as *const u8), 0xe9, "a jump");
                let (mut x0, mut x1, mut x2) = (a, b, c);
                let run: extern "system" fn(*mut [u64; 2], *mut [u64; 2], *mut [u64; 2]) = std::mem::transmute(page);
                run(&mut x0, &mut x1, &mut x2);
                assert_eq!([x0, x1, x2], want, "{insn:02x?}");
            }
            VirtualFree(page as *mut _, 0, MEM_RELEASE);
        }
    }
    let insertq = ConsoleOnly::Insertq { dst: 0, src: 1, reg: true, len: 0, idx: 0 };
    assert!(sse4a_stub(0x1000, 4, insertq, 0x2000).is_none(), "the register form is not replaced");
    assert!(jump(0x1000, 0x9000_0000_0000).is_none(), "out of reach");
}

/// `clzero` loops more than 2 GiB apart (in two images, say) are each replaced. The room
/// for the stubs was one region, put near the first loop replaced, and a loop out of a
/// `jmp rel32`'s reach of it was emulated at every pass. (On an Intel CPU,
/// `crash::tests::clzero_loops_end_like_their_last_pass` runs such a loop in the test
/// program's image: when it was replaced first, `a_clzero_loop_becomes_plain_stores`,
/// whose loop is in memory of its own, failed, about one run of this crate's tests in
/// seven.)
#[test]
fn clzero_loops_far_apart_are_each_replaced() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree};
    /// Memory at the highest free address (winnt.h; `windows-sys` has it in a module this
    /// crate does not ask for).
    const MEM_TOP_DOWN: u32 = 0x0010_0000;
    if !std::is_x86_feature_detected!("cmpxchg16b") {
        return; // nothing is replaced without it
    }
    // A function of (start, end): mov rax, rcx; the loop against rdx at 16; what rax became.
    let mut code = vec![0x48, 0x89, 0xc8];
    code.resize(16, 0x90);
    code.extend([0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xd0, 0x72, 0xf4, 0xc3]);
    // SAFETY: memory of our own, written and run inside it.
    unsafe {
        let low = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
        let high = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE | MEM_TOP_DOWN, PAGE_EXECUTE_READWRITE) as usize;
        assert!(low != 0 && high != 0);
        assert!(high.abs_diff(low) > 1 << 32, "{low:#x} and {high:#x} are within reach of each other");
        for page in [high, low] {
            std::ptr::copy_nonoverlapping(code.as_ptr(), page as *mut u8, code.len());
            assert!(patch_clzero(page + 16, &code[16..28]), "the loop at {:#x}", page + 16);
            assert_eq!(*((page + 16) as *const u8), 0xe9, "a jump at {:#x}", page + 16);
            let mut block = vec![0xaau8; 64 * 4];
            let base = block.as_mut_ptr() as usize;
            let first = base.next_multiple_of(64);
            let run: extern "system" fn(usize, usize) -> usize = std::mem::transmute(page);
            assert_eq!(run(first, first + 128), first + 128);
            let at = first - base;
            assert!(block[at..at + 128].iter().all(|&b| b == 0));
            assert!(block[..at].iter().chain(&block[at + 128..]).all(|&b| b == 0xaa));
        }
        VirtualFree(low as *mut _, 0, MEM_RELEASE);
        VirtualFree(high as *mut _, 0, MEM_RELEASE);
    }
}

/// A loop of a form the stub lacks takes no room. It faults again at every pass, and
/// each try reserved a region of its own: here `cmp rax, rax`, which the decoder takes as
/// a loop against rax but the stub refuses.
#[test]
fn a_loop_the_stub_cannot_take_reserves_no_room() {
    let code = [0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xc0, 0x72, 0xf4];
    assert_eq!(decode::decode(&code), Some((ConsoleOnly::ClzeroLoop { end_reg: 0 }, 12)));
    let page = [0u8; 64];
    let at = (page.as_ptr() as usize).next_multiple_of(16);
    let regions = || STUBS.lock().unwrap_or_else(|e| e.into_inner()).len();
    let before = regions();
    for _ in 0..50 {
        // SAFETY: nothing is written at `at` for a loop that is not replaced.
        assert!(!unsafe { patch_clzero(at, &code) });
    }
    // (other tests may reserve a region or two meanwhile)
    let more = regions() - before;
    assert!(more < 10, "{more} regions reserved for a loop that was not replaced");
}
