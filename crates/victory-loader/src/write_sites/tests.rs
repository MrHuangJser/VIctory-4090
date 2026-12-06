use super::*;

#[test]
fn what_can_be_looked_at_first() {
    // or byte [r9+9eh], 1
    let (len, rex, modrm, rest, constant) = or_byte(&[0x41, 0x80, 0x89, 0x9e, 0, 0, 0, 1, 0, 0]).unwrap();
    assert_eq!((len, rex, modrm, rest, constant), (8, 0x41, 0x89, &[0x9e, 0, 0, 0][..], 1));
    // or byte [r9+31h], 80h; [rax+rcx*8+5]; [r12+5] (a base of its own)
    assert_eq!(or_byte(&[0x41, 0x80, 0x49, 0x31, 0x80]).unwrap().0, 5);
    assert_eq!(or_byte(&[0x80, 0x4c, 0xc8, 5, 1]).unwrap().0, 5);
    assert_eq!(or_byte(&[0x41, 0x80, 0x4c, 0x24, 5, 1]).unwrap().0, 6);
    // Of the stack, beside the instruction, a register's, another operation.
    assert!(or_byte(&[0x80, 0x4c, 0x24, 5, 1]).is_none());
    assert!(or_byte(&[0x80, 0x0d, 1, 0, 0, 0, 1]).is_none());
    assert!(or_byte(&[0x80, 0xc9, 1]).is_none());
    assert!(or_byte(&[0x80, 0x61, 5, 1, 0]).is_none());
}

/// The instruction in code of a test's, changed, run: the byte, the registers and the flags
/// are what it makes of them unchanged.
#[test]
#[allow(clippy::missing_transmute_annotations)] // the function type is named on the binding
fn a_changed_write_does_what_it_did() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualProtect};
    type F = unsafe extern "system" fn(*mut u8, *mut [u64; 3]);
    for (constant, with) in [(0x80u8, 0x49u8), (1, 0x49), (0x7f, 0x49), (0xff, 0x48), (0x10, 0x49)] {
        // mov rax, rcx ; mov r9, rcx ; mov rcx, 1234h ; xor r10, r10 ; or byte [r9+31h | rax+31h], constant ;
        // pushfq ; pop r10 ; mov [rdx], r10 ; mov [rdx+8], rax ; mov [rdx+16], rcx ; ret
        let mut code = vec![0x48, 0x89, 0xc8, 0x49, 0x89, 0xc9, 0x48, 0xc7, 0xc1, 0x34, 0x12, 0, 0, 0x4d, 0x31, 0xd2];
        let at = code.len();
        if with == 0x49 {
            code.extend([0x41, 0x80, 0x49, 0x31, constant]);
        } else {
            // (With a long address, for the five bytes.)
            code.extend([0x80, 0x88, 0x31, 0, 0, 0, constant]);
        }
        code.extend([0x9c, 0x41, 0x5a, 0x4c, 0x89, 0x12, 0x48, 0x89, 0x42, 0x08, 0x48, 0x89, 0x4a, 0x10, 0xc3]);
        // SAFETY: fresh memory for code, twice, one of them changed before it runs; the
        // transmuted usize addresses are the committed executable pages the code was copied
        // to, of the width of a code address, and the copied code keeps the calling convention.
        unsafe {
            let place = VirtualAlloc(std::ptr::null(), 0x10000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
            assert_ne!(place, 0);
            std::ptr::copy_nonoverlapping(code.as_ptr(), place as *mut u8, code.len());
            let second = place + 0x1000;
            std::ptr::copy_nonoverlapping(code.as_ptr(), second as *mut u8, code.len());
            let mut old = 0;
            VirtualProtect(second as *const _, 0x1000, PAGE_EXECUTE_READ, &mut old);
            let list = format!("other.dll {:x}\nT.dll 0x{at:x}\nt.dll {at:x}\nt.dll 5\nt.dll\n", at);
            assert_eq!(apply("t.dll", second, 0x1000, &list), 1);
            assert_eq!(std::ptr::read((second + at) as *const u8), 0xe9);
            let (plain, changed) = (std::mem::transmute::<usize, F>(place), std::mem::transmute::<usize, F>(second));
            for was in 0..=255u8 {
                let mut bytes = [[0u8; 0x40]; 2];
                bytes[0][0x31] = was;
                bytes[1][0x31] = was;
                let mut out = [[0u64; 3]; 2];
                plain(bytes[0].as_mut_ptr(), &mut out[0]);
                changed(bytes[1].as_mut_ptr(), &mut out[1]);
                assert_eq!(bytes[0], bytes[1], "{was:x} | {constant:x}");
                out[0][1] = out[0][1].wrapping_sub(bytes[0].as_ptr() as u64);
                out[1][1] = out[1][1].wrapping_sub(bytes[1].as_ptr() as u64);
                // (AF is left as it likes.)
                out[0][0] &= 0x8c5;
                out[1][0] &= 0x8c5;
                assert_eq!(out[0], out[1], "{was:x} | {constant:x}");
            }
        }
    }
}

/// Memory a vector store may ask to lie on its boundary.
#[repr(C, align(64))]
#[derive(Clone, Copy)]
struct Memory([u8; 0x80]);

/// Moves of registers and constants, and vector stores, in code of a test's: changed, they
/// store what they did, leave registers and flags, and write nothing that is there already.
#[test]
#[allow(clippy::missing_transmute_annotations)] // the function type is named on the binding
fn changed_moves_and_vector_stores_do_what_they_did() {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, PAGE_READONLY, PAGE_READWRITE, VirtualAlloc, VirtualProtect,
    };
    // Each stores at r9+40h (r10 is 0): rdx, r13 or a vector register 0, 1, 9.
    let stores: &[(&[u8], usize)] = &[
        (&[0x49, 0x89, 0x51, 0x40], 0),                         // (four bytes: left alone)
        (&[0x4b, 0x89, 0x54, 0xd1, 0x40], 8),                   // mov [r9+r10*8+40h], rdx
        (&[0x43, 0x89, 0x54, 0xd1, 0x40], 4),                   // mov [r9+r10*8+40h], edx
        (&[0x4d, 0x89, 0xa9, 0x40, 0, 0, 0], 8),                // mov [r9+40h], r13
        (&[0x45, 0x89, 0xa9, 0x40, 0, 0, 0], 4),                // mov [r9+40h], r13d
        (&[0x41, 0xc7, 0x41, 0x40, 0x78, 0x56, 0x34, 0x92], 4), // mov dword [r9+40h], 92345678h
        (&[0x49, 0xc7, 0x41, 0x40, 0x78, 0x56, 0x34, 0x92], 8), // mov qword [r9+40h], the same
        (&[0xc4, 0xc1, 0x7a, 0x7f, 0x41, 0x40], 16),            // vmovdqu [r9+40h], xmm0
        (&[0xc4, 0xc1, 0x7a, 0x7f, 0x49, 0x40], 16),            // vmovdqu [r9+40h], xmm1
        (&[0xc4, 0x41, 0x78, 0x29, 0x49, 0x40], 16),            // vmovaps [r9+40h], xmm9
        (&[0xc4, 0x81, 0x78, 0x11, 0x44, 0xd1, 0x40], 16),      // vmovups [r9+r10*8+40h], xmm0
        (&[0xc4, 0xc1, 0x7c, 0x11, 0x41, 0x40], 32),            // vmovups [r9+40h], ymm0
        (&[0xc4, 0xc1, 0x7e, 0x7f, 0x49, 0x40], 32),            // vmovdqu [r9+40h], ymm1
    ];
    type F = unsafe extern "system" fn(*mut u8, u64, *mut u8);
    for &(store, size) in stores {
        let mut code = vec![0x41, 0x55, 0x49, 0x89, 0xc9, 0x4d, 0x31, 0xd2, 0x49, 0x89, 0xd5]; // push r13 ; r9 = rcx ; r10 = 0 ; r13 = rdx
        code.extend([0x48, 0xc7, 0xc1, 0x34, 0x12, 0, 0]); // mov rcx, 1234h
        code.extend([0x48, 0x83, 0xec, 0x40, 0xc5, 0x7a, 0x7f, 0x0c, 0x24]); // sub rsp, 40h ; xmm9 kept
        code.extend([0xc4, 0xc1, 0x7e, 0x6f, 0x00]); // vmovdqu ymm0, [r8]
        code.extend([0xc4, 0xc1, 0x7e, 0x6f, 0x48, 0x20]); // vmovdqu ymm1, [r8+32]
        code.extend([0xc4, 0x41, 0x7a, 0x6f, 0x48, 0x10]); // vmovdqu xmm9, [r8+16]
        code.extend([0x48, 0x39, 0xc0]); // cmp rax, rax
        let at = code.len();
        code.extend(store);
        code.extend([0x9c, 0x41, 0x5b]); // pushfq ; pop r11
        code.extend([0xc5, 0xfe, 0x7f, 0x4c, 0x24, 0x10]); // vmovdqu [rsp+10h], ymm1
        code.extend([0x48, 0x8b, 0x44, 0x24, 0x18, 0x48, 0x03, 0x44, 0x24, 0x28]); // rax = two of its parts
        code.extend([0xc5, 0x7a, 0x6f, 0x0c, 0x24, 0x48, 0x83, 0xc4, 0x40, 0x41, 0x5d]); // xmm9 back ; rsp ; pop r13
        // Flags, rcx and rax behind the source ; vzeroupper ; ret
        code.extend([0x4d, 0x89, 0x58, 0x40, 0x49, 0x89, 0x48, 0x48, 0x49, 0x89, 0x40, 0x50, 0xc5, 0xf8, 0x77, 0xc3]);
        // SAFETY: fresh memory for code, twice, one of them changed before it runs; data of
        // ours. The transmuted usize addresses are the committed executable pages the code
        // was copied to, of the width of a code address, and the copied code keeps the
        // calling convention.
        unsafe {
            let place = VirtualAlloc(std::ptr::null(), 0x10000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
            assert_ne!(place, 0);
            let second = place + 0x2000;
            std::ptr::copy_nonoverlapping(code.as_ptr(), place as *mut u8, code.len());
            std::ptr::copy_nonoverlapping(code.as_ptr(), second as *mut u8, code.len());
            assert_eq!(apply("t.dll", second, 0x2000, &format!("t.dll {at:x}")), usize::from(size != 0), "{store:x?}");
            if size == 0 {
                continue;
            }
            let (plain, changed) = (std::mem::transmute::<usize, F>(place), std::mem::transmute::<usize, F>(second));
            let data = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) as *mut u8;
            for seed in 0..200u64 {
                let value = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
                let mut source = [[0u8; 0x60]; 2];
                for (k, byte) in source[0][..0x40].iter_mut().enumerate() {
                    *byte = (value >> (k % 8 * 8)) as u8 ^ k as u8;
                }
                source[1] = source[0];
                let was = Memory(std::array::from_fn(|k| (seed as usize * 7 + k) as u8));
                let mut memory = [was; 2];
                plain(memory[0].0.as_mut_ptr(), value, source[0].as_mut_ptr());
                changed(memory[1].0.as_mut_ptr(), value, source[1].as_mut_ptr());
                assert!(memory[0].0 == memory[1].0, "{store:x?}");
                assert!(memory[0].0[..0x40] == was.0[..0x40] && memory[0].0[0x40 + size..] == was.0[0x40 + size..]);
                assert_eq!(source[0], source[1], "{store:x?}: registers and flags");
                // One bit different; and nothing different, in read-only memory.
                let mut off = memory[0];
                off.0[0x40 + seed as usize % size] ^= 1 << (seed % 8);
                changed(off.0.as_mut_ptr(), value, source[1].as_mut_ptr());
                assert!(off.0 == memory[0].0, "{store:x?}");
                std::ptr::copy_nonoverlapping(memory[0].0.as_ptr(), data, 0x80);
                let mut old = 0;
                VirtualProtect(data.cast(), 4096, PAGE_READONLY, &mut old);
                changed(data, value, source[1].as_mut_ptr());
                assert_eq!(source[0], source[1], "{store:x?}: registers and flags, nothing written");
                VirtualProtect(data.cast(), 4096, PAGE_READWRITE, &mut old);
            }
        }
    }
}

/// A byte that would not change is not written.
#[test]
fn a_byte_that_stays_is_not_written() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, PAGE_READONLY, VirtualAlloc, VirtualProtect};
    // mov r9, rcx ; or byte [r9+31h], 80h ; ret
    let code = [0x49, 0x89, 0xc9, 0x41, 0x80, 0x49, 0x31, 0x80, 0xc3];
    // SAFETY: fresh memory for code and for a byte, which is read-only when the code runs.
    unsafe {
        let place = VirtualAlloc(std::ptr::null(), 0x10000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
        std::ptr::copy_nonoverlapping(code.as_ptr(), place as *mut u8, code.len());
        assert_eq!(apply("t.dll", place, 0x10000, "t.dll 3"), 1);
        let data = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as *mut u8;
        data.add(0x31).write(0x83);
        let mut old = 0;
        VirtualProtect(data.cast(), 4096, PAGE_READONLY, &mut old);
        let f: unsafe extern "system" fn(*mut u8) = std::mem::transmute(place);
        f(data);
        assert_eq!(data.add(0x31).read(), 0x83);
    }
}
