use super::*;
use std::sync::Mutex;

static SEEN: Mutex<Vec<Regs>> = Mutex::new(Vec::new());
static ENTRY_SEEN: Mutex<Vec<Regs>> = Mutex::new(Vec::new());
static RETURNED: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());
static STUB: AtomicUsize = AtomicUsize::new(0);

extern "C" fn target(a: u64, b: u64, c: u64, d: u64) -> u64 {
    a * 1000 + b * 100 + c * 10 + d
}

unsafe extern "C" fn record(regs: *mut Regs) {
    // SAFETY: the thunk's saved registers.
    let r = unsafe { *regs };
    SEEN.lock().unwrap().push(r);
}

thread_local! {
    static RETURNS: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
}

unsafe extern "C" fn take_return(regs: *mut Regs) {
    // SAFETY: the thunk's saved registers.
    let r = unsafe { &mut *regs };
    ENTRY_SEEN.lock().unwrap().push(*r);
    RETURNS.with(|s| s.borrow_mut().push(r.ret));
    r.ret = STUB.load(Ordering::Relaxed) as u64;
}

unsafe extern "C" fn returned(rax: u64, slot: *mut u64) {
    let ret = RETURNS.with(|s| s.borrow_mut().pop()).expect("a taken return");
    RETURNED.lock().unwrap().push((rax, ret));
    // SAFETY: the stub's slot.
    unsafe { *slot = ret };
}

/// Writable code of ours near `to`: `bytes` at its start.
fn code_page(to: usize, bytes: &[u8]) -> usize {
    let page = crate::tls::near(to, 0).unwrap();
    // SAFETY: our fresh page.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), page, bytes.len()) };
    let mut old = 0;
    // SAFETY: our page.
    unsafe { VirtualProtect(page as _, 4096, PAGE_EXECUTE_READ, &mut old) };
    page as usize
}

#[test]
fn a_call_is_recognised_by_its_bytes() {
    let site = 0x1_4000_1000usize;
    let target = 0x1_4000_1040usize;
    let mut code = vec![0xE8];
    code.extend(((target - site - 5) as i32).to_le_bytes());
    assert!(is_call_to(&code, site, target));
    assert!(!is_call_to(&code, site, target + 1));
    code[0] = 0xE9;
    assert!(!is_call_to(&code, site, target));
    assert!(!is_call_to(&code[..4], site, target));
}

#[test]
fn a_redirected_call_runs_the_routine_then_the_target_with_the_same_registers() {
    let t = target as *const () as usize;
    // sub rsp,0x28; call target; add rsp,0x28; ret
    let mut code = vec![0x48, 0x83, 0xEC, 0x28, 0xE8, 0, 0, 0, 0, 0x48, 0x83, 0xC4, 0x28, 0xC3];
    let probe = crate::tls::near(t, 0).unwrap() as usize;
    code[5..9].copy_from_slice(&rel32(probe + 9, t).unwrap());
    // SAFETY: our fresh page.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), probe as *mut u8, code.len()) };
    let mut old = 0;
    // SAFETY: our page.
    unsafe { VirtualProtect(probe as _, 4096, PAGE_EXECUTE_READ, &mut old) };
    let site = probe + 4;
    let f: extern "C" fn(u64, u64, u64, u64) -> u64 = unsafe { std::mem::transmute(probe) };
    // Wrong target: refused, nothing changed.
    // SAFETY: our page, not running.
    assert!(unsafe { redirect_call(site, t + 1, record) }.is_err());
    // SAFETY: our page, not running.
    unsafe { redirect_call(site, t, record) }.unwrap();
    SEEN.lock().unwrap().clear();
    assert_eq!(f(1, 2, 3, 4), 1234);
    assert_eq!(f(5, 6, 7, 8), 5678);
    let seen = SEEN.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!((seen[0].rcx, seen[0].rdx, seen[0].r8, seen[0].r9), (1, 2, 3, 4));
    assert_eq!(seen[0].ret as usize, site + 5);
    assert_eq!((seen[1].rcx, seen[1].r9), (5, 8));
}

#[test]
fn an_entry_hook_sees_the_arguments_and_the_return() {
    // push rsi; push rdi; push rbx; sub rsp,0x20 | lea rax,[rcx+rdx] |
    // add rsp,0x20; pop rbx; pop rdi; pop rsi; ret
    let prologue = [0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20];
    let mut code = prologue.to_vec();
    code.extend([0x48, 0x8D, 0x04, 0x11, 0x48, 0x83, 0xC4, 0x20, 0x5B, 0x5F, 0x5E, 0xC3]);
    let entry = code_page(record as *const () as usize, &code);
    STUB.store(after_stub(returned).unwrap(), Ordering::Relaxed);
    // SAFETY: our page, not running.
    assert!(unsafe { hook_entry(entry, &[0x55, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20], take_return) }.is_err());
    // SAFETY: as above: refused, so the bytes are as they were.
    assert_eq!(unsafe { std::slice::from_raw_parts(entry as *const u8, 7) }, &prologue);
    // SAFETY: our page, not running.
    unsafe { hook_entry(entry, &prologue, take_return) }.unwrap();
    let f: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(entry) };
    ENTRY_SEEN.lock().unwrap().clear();
    RETURNED.lock().unwrap().clear();
    assert_eq!(f(40, 2), 42);
    assert_eq!(f(7, 8), 15);
    let seen = ENTRY_SEEN.lock().unwrap().clone();
    assert_eq!((seen[0].rcx, seen[0].rdx), (40, 2));
    let back = RETURNED.lock().unwrap().clone();
    assert_eq!(back.iter().map(|b| b.0).collect::<Vec<_>>(), [42, 15]);
    assert_eq!(back[0].1, seen[0].ret);
}
