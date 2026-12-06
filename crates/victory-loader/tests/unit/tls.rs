use super::*;

/// Reads the thread's TLS array pointer the way title code does.
fn tls_array() -> usize {
    let array: usize;
    // SAFETY: reads TEB.ThreadLocalStoragePointer.
    unsafe { std::arch::asm!("mov {}, gs:[0x58]", out(reg) array) };
    array
}

#[test]
fn loads_become_calls_that_yield_the_title_slot() {
    let page = near(tls_array as *const () as usize, 0).unwrap();
    let thunks = thunks(near(page as usize, 4096).unwrap(), 3).unwrap();
    // (before the load, REX, ModRM, after the load): each case returns
    // the loaded register in rax; r12 is saved, being callee-saved.
    let cases: [(&[u8], u8, u8, &[u8]); 3] = [
        (&[], 0x48, 0x04, &[0xC3]),                   // rax
        (&[], 0x4C, 0x04, &[0x4C, 0x89, 0xC0, 0xC3]), // r8
        (
            &[0x41, 0x54],
            0x4C,
            0x24,
            &[0x4C, 0x89, 0xE0, 0x41, 0x5C, 0xC3],
        ), // r12
    ];
    for (before, rex, modrm, after) in cases {
        let mut code = before.to_vec();
        code.extend([0x65, rex, 0x8B, modrm, 0x25, 0x58, 0, 0, 0]);
        code.extend(after);
        // SAFETY: the page is ours and writable.
        let bytes = unsafe { std::slice::from_raw_parts_mut(page, code.len()) };
        bytes.copy_from_slice(&code);
        assert_eq!(patch(bytes, page as usize, thunks), 1);
        let mut old = 0;
        // SAFETY: our page, made executable to run the patched code.
        unsafe { VirtualProtect(page as _, 4096, PAGE_EXECUTE_READ, &mut old) };
        // SAFETY: the page holds the patched load and a return.
        let f: extern "system" fn() -> usize = unsafe { std::mem::transmute(page) };
        assert_eq!(f(), tls_array() + 3 * 8, "REX {rex:#x} ModRM {modrm:#x}");
        // SAFETY: our page again.
        unsafe { VirtualProtect(page as _, 4096, PAGE_READWRITE, &mut old) };
    }
}
