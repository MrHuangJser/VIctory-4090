use super::*;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_READWRITE, VirtualAlloc, VirtualFree,
};

#[test]
fn detour_redirects_and_preserves_original_trampoline() {
    // Emit a tiny synthetic function in an executable page:
    //   56                 push rsi
    //   57                 push rdi
    //   48 83 EC 20        sub rsp, 0x20
    //   48 8D 04 11        lea rax, [rcx + rdx]
    //   48 83 C4 20        add rsp, 0x20
    //   5F                 pop rdi
    //   5E                 pop rsi
    //   C3                 ret
    const PROLOGUE: &[u8] = &[0x56, 0x57, 0x48, 0x83, 0xEC, 0x20];
    const BODY: &[u8] = &[
        0x56, 0x57, 0x48, 0x83, 0xEC, 0x20, 0x48, 0x8D, 0x04, 0x11, 0x48, 0x83, 0xC4, 0x20, 0x5F, 0x5E, 0xC3,
    ];
    static ORIG: AtomicUsize = AtomicUsize::new(0);
    static CALLS: AtomicUsize = AtomicUsize::new(0);

    extern "system" fn hook(a: u64, b: u64) -> u64 {
        CALLS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: `ORIG` holds the trampoline initialized by `detour`.
        let original: extern "system" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(ORIG.load(Ordering::Acquire)) };
        original(a, b) + 100
    }

    // SAFETY: private executable test page freed before the test returns.
    let page = unsafe { VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
    assert!(!page.is_null());
    unsafe {
        std::ptr::copy_nonoverlapping(BODY.as_ptr(), page.cast(), BODY.len());
        let mut old = 0u32;
        assert_ne!(VirtualProtect(page, 4096, PAGE_EXECUTE_READ, &mut old), 0);
    }

    let func: extern "system" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(page) };
    assert_eq!(func(3, 4), 7);

    // Mismatched bytes must fail without altering the function.
    let err = unsafe { detour(page as usize, &[0x90, 0x90, 0x90, 0x90, 0x90], &[], hook as *const () as usize, &ORIG) };
    assert!(matches!(err, Err(DetourError::OtherCode(_))));
    assert_eq!(func(3, 4), 7);

    // Matching prologue redirects through `hook` and invokes `ORIG`.
    unsafe { detour(page as usize, PROLOGUE, &[], hook as *const () as usize, &ORIG) }.expect("detour placed");
    assert_eq!(func(3, 4), 107);
    assert_eq!(CALLS.load(Ordering::Relaxed), 1);

    // SAFETY: our private test allocation.
    unsafe { VirtualFree(page, 0, MEM_RELEASE) };
}
