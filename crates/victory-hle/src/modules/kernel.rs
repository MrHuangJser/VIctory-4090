//! Overrides of shared Windows APIs whose console meaning differs.
//!
//! Only the differences live here; everything else passes through to the
//! host (see `HostPolicy`).
#![allow(non_snake_case)]
// Title code calls these through its import table, passing pointers the real
// API would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{CStr, c_char, c_void};

use crate::{HleModule, HostPolicy, hle_export, registry, runtime};

/// `GetModuleHandleW(NULL)` must return the title's image, not our exe;
/// title images and our console modules are found by name.
pub extern "system" fn GetModuleHandleW(name: *const u16) -> *mut c_void {
    if name.is_null() {
        return runtime::main_image().unwrap_or(0) as *mut c_void;
    }
    match find_module(&wide(name), Ask::Probe) {
        ModuleLookup::Resolved(handle) => handle,
        ModuleLookup::Host(dll) => host::get_system_module_handle(&dll),
    }
}

/// See [`GetModuleHandleW`].
pub extern "system" fn GetModuleHandleA(name: *const u8) -> *mut c_void {
    if name.is_null() {
        return runtime::main_image().unwrap_or(0) as *mut c_void;
    }
    match find_module(&narrow(name), Ask::Probe) {
        ModuleLookup::Resolved(handle) => handle,
        ModuleLookup::Host(dll) => host::get_system_module_handle(&dll),
    }
}

/// `GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS`: the name is an address in the
/// module.
const FROM_ADDRESS: u32 = 4;

/// What [`GetModuleHandleW`] answers, plus a module found by an address in
/// it; `None` leaves it to the host.
fn title_module(flags: u32, name: Option<String>, address: usize) -> Option<*mut c_void> {
    if flags & FROM_ADDRESS != 0 {
        return runtime::image_containing(address).map(|base| base as *mut c_void);
    }
    match name {
        None => runtime::main_image().map(|base| base as *mut c_void),
        Some(name) => match find_module(&name, Ask::Probe) {
            ModuleLookup::Resolved(handle) => Some(handle),
            ModuleLookup::Host(dll) => Some(host::get_system_module_handle(&dll)),
        },
    }
}

fn give_module(out: *mut *mut c_void, module: *mut c_void) -> i32 {
    const ERROR_INVALID_PARAMETER: u32 = 87;
    if out.is_null() {
        host::set_last_error(ERROR_INVALID_PARAMETER);
        return 0;
    }
    // SAFETY: checked non-null; the title passes room for a handle.
    unsafe { out.write(module) };
    1
}

/// See [`GetModuleHandleW`]; title images and our console modules are not
/// counted references (the pin and unchanged-count flags change nothing).
pub extern "system" fn GetModuleHandleExW(
    flags: u32,
    name: *const u16,
    out: *mut *mut c_void,
) -> i32 {
    let text = (flags & FROM_ADDRESS == 0 && !name.is_null()).then(|| wide(name));
    match title_module(flags, text, name as usize) {
        Some(module) => give_module(out, module),
        None => host::get_module_handle_ex_w(flags, name, out),
    }
}

/// See [`GetModuleHandleExW`].
pub extern "system" fn GetModuleHandleExA(
    flags: u32,
    name: *const u8,
    out: *mut *mut c_void,
) -> i32 {
    let text = (flags & FROM_ADDRESS == 0 && !name.is_null()).then(|| narrow(name));
    match title_module(flags, text, name as usize) {
        Some(module) => give_module(out, module),
        None => host::get_module_handle_ex_a(flags, name, out),
    }
}

/// A NUL-terminated string from the title.
fn narrow(text: *const u8) -> String {
    // SAFETY: the title passes a NUL-terminated string.
    unsafe { CStr::from_ptr(text.cast()) }
        .to_string_lossy()
        .into_owned()
}

/// See [`narrow`].
fn wide(text: *const u16) -> String {
    // SAFETY: the title passes a NUL-terminated string.
    unsafe {
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
    }
}

/// A title image's path is its original file, not our cache copy;
/// `NULL` means the title's exe.
pub extern "system" fn GetModuleFileNameW(module: *mut c_void, out: *mut u16, size: u32) -> u32 {
    let Some(path) = title_path(module) else {
        return host::get_module_file_name_w(module, out, size);
    };
    let wide: Vec<u16> = path.encode_utf16().collect();
    copy_truncated(&wide, title_buffer(out, size))
}

/// See [`GetModuleFileNameW`].
pub extern "system" fn GetModuleFileNameA(module: *mut c_void, out: *mut u8, size: u32) -> u32 {
    let Some(path) = title_path(module) else {
        return host::get_module_file_name_a(module, out, size);
    };
    copy_truncated(path.as_bytes(), title_buffer(out, size))
}

/// The title's buffer of `size` elements; none for a null pointer (a slice
/// may not start at null, even an empty one, so `(NULL, 0)` would be
/// undefined behaviour).
fn title_buffer<'a, T>(out: *mut T, size: u32) -> &'a mut [T] {
    if out.is_null() {
        return &mut [];
    }
    // SAFETY: the title passes a buffer of `size` elements.
    unsafe { std::slice::from_raw_parts_mut(out, size as usize) }
}

fn title_path(module: *mut c_void) -> Option<String> {
    let base = if module.is_null() {
        runtime::main_image()?
    } else {
        module as usize
    };
    Some(runtime::image_path(base)?.to_string_lossy().into_owned())
}

/// `GetModuleFileName`'s contract: copy with a NUL; if it does not fit,
/// truncate to the buffer, report `ERROR_INSUFFICIENT_BUFFER` and return
/// the buffer size. A name that fits clears the last error, as the host
/// does: titles tell a truncated name from a whole one by it.
fn copy_truncated<T: Copy + Default>(text: &[T], out: &mut [T]) -> u32 {
    let Some(room) = out.len().checked_sub(1) else {
        host::set_last_error(ERROR_INSUFFICIENT_BUFFER);
        return 0;
    };
    let n = text.len().min(room);
    out[..n].copy_from_slice(&text[..n]);
    out[n] = T::default();
    if n < text.len() {
        host::set_last_error(ERROR_INSUFFICIENT_BUFFER);
        return out.len() as u32;
    }
    host::set_last_error(ERROR_SUCCESS);
    n as u32
}

const ERROR_SUCCESS: u32 = 0;

const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

/// Console-only DLLs we implement load as a pseudo handle (titles load
/// `xgameruntime.dll` this way), the title's DLLs as the images we map
/// (on first use if nothing imports them); allow-listed host DLLs load from
/// System32 only, never from the current folder or an arbitrary path.
pub extern "system" fn LoadLibraryExA(
    name: *const u8,
    file: *mut c_void,
    flags: u32,
) -> *mut c_void {
    if name.is_null() {
        return host::load_null_library(file, flags);
    }
    match find_module(&narrow(name), Ask::library(flags)) {
        ModuleLookup::Resolved(handle) => handle,
        ModuleLookup::Host(dll) => host::load_system_library(&dll, file, flags),
    }
}

/// See [`LoadLibraryExA`].
pub extern "system" fn LoadLibraryExW(
    name: *const u16,
    file: *mut c_void,
    flags: u32,
) -> *mut c_void {
    if name.is_null() {
        return host::load_null_library(file, flags);
    }
    match find_module(&wide(name), Ask::library(flags)) {
        ModuleLookup::Resolved(handle) => handle,
        ModuleLookup::Host(dll) => host::load_system_library(&dll, file, flags),
    }
}

/// How a module is asked for by name.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Ask {
    /// `GetModuleHandle`: only what is loaded.
    Probe,
    /// A load that runs the module's code.
    Load,
    /// A load as data or resources, with the title's `LoadLibraryEx` flags.
    Data(u32),
}

impl Ask {
    /// Loads as data or resources (`DONT_RESOLVE_DLL_REFERENCES`,
    /// `LOAD_LIBRARY_AS_DATAFILE(_EXCLUSIVE)`, `AS_IMAGE_RESOURCE`) run no
    /// code, so a title DLL we have not mapped can go to the host.
    fn library(flags: u32) -> Ask {
        if flags & (0x1 | 0x2 | 0x20 | 0x40) == 0 {
            Ask::Load
        } else {
            Ask::Data(flags)
        }
    }
}

pub extern "system" fn LoadLibraryA(name: *const u8) -> *mut c_void {
    LoadLibraryExA(name, std::ptr::null_mut(), 0)
}

pub extern "system" fn LoadLibraryW(name: *const u16) -> *mut c_void {
    LoadLibraryExW(name, std::ptr::null_mut(), 0)
}

/// Looks up our implementations behind a pseudo handle; real modules go to
/// the host.
pub extern "system" fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void {
    // `NULL` is the process's exe, which for the title is its own image.
    let module = if module.is_null() {
        runtime::main_image().unwrap_or(0) as *mut c_void
    } else {
        module
    };
    let Some(m) = registry().iter().find(|m| handle(m) == module) else {
        if let Some(ours) = host_override(module, name) {
            return ours;
        }
        return title_export(module, name, host::get_proc_address(module, name));
    };
    // Values below 0x10000 are ordinals; we export by name only.
    if (name as usize) < 0x1_0000 {
        tracing::warn!(
            module = m.name,
            ordinal = name as usize,
            "GetProcAddress by ordinal"
        );
        return std::ptr::null_mut();
    }
    // SAFETY: not an ordinal, so the title passes a NUL-terminated name.
    let name = unsafe { CStr::from_ptr(name.cast()) }.to_string_lossy();
    match m.exports.iter().find(|e| e.name == name) {
        Some(e) => e.address as *mut c_void,
        None => {
            tracing::warn!(module = m.name, %name, "GetProcAddress: not implemented");
            std::ptr::null_mut()
        }
    }
}

/// An export of one of the title's own DLLs, looked up by name, as the
/// loader binds an import of it: the Bink wrappers (`VICTORY_SKIP_BINK`)
/// and the FidelityFX interposer (DLSS) see it too, not only imports.
fn title_export(module: *mut c_void, name: *const u8, found: *mut c_void) -> *mut c_void {
    if found.is_null() || (name as usize) < 0x1_0000 {
        return found;
    }
    let Some(dll) = runtime::image_path(module as usize)
        .and_then(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()))
    else {
        return found;
    };
    let symbol = narrow(name);
    let address = super::bink::wrap(&dll, &symbol, found as usize);
    #[cfg(windows)]
    let address = super::fidelityfx::wrap(&dll, &symbol, address);
    address as *mut c_void
}

/// What a host module's `name` (or ordinal) is bound to at import binding
/// when we override it: a title that looks a function up by name must not
/// get past our overrides (the network guard, path rewriting).
fn host_override(module: *mut c_void, name: *const u8) -> Option<*mut c_void> {
    if module.is_null() || runtime::image_path(module as usize).is_some() {
        return None;
    }
    let symbol = if (name as usize) < 0x1_0000 {
        format!("#{}", name as usize)
    } else {
        narrow(name)
    };
    let mut path = [0u16; 260];
    let len = host::get_module_file_name_w(module, path.as_mut_ptr(), path.len() as u32) as usize;
    let path = String::from_utf16_lossy(&path[..len.min(path.len())]);
    let file = path.rsplit('\\').next()?;
    let api_sets = HOST_API_SETS
        .iter()
        .filter(|(host, _)| host.eq_ignore_ascii_case(file))
        .flat_map(|(_, sets)| sets.iter().copied());
    std::iter::once(file)
        .chain(api_sets)
        .find_map(|dll| crate::registry::lookup(dll, &symbol))
        .map(|address| address as *mut c_void)
}

/// API sets the host implements in a DLL whose own name we do not serve,
/// for [`host_override`]: a title that loads the API set by name gets the
/// host DLL's handle. `user32.dll` is not in our modules' lists, since that
/// would also make it a pseudo module the title could load, where it is
/// refused now (the console has no `user32.dll`).
const HOST_API_SETS: &[(&str, &[&str])] = &[(
    "user32.dll",
    &["ext-ms-win-rtcore-ntuser-window-l1-1-0.dll"],
)];

/// Our pseudo modules and the title's images stay loaded: `LoadLibrary`
/// took no reference on them, so the host's count must not drop.
pub extern "system" fn FreeLibrary(module: *mut c_void) -> i32 {
    if registry().iter().any(|m| handle(m) == module)
        || runtime::image_path(module as usize).is_some()
    {
        return 1;
    }
    host::free_library(module)
}

/// Title images hear of thread starts and ends from us, not from the
/// Windows loader (`victory_loader::disable_thread_calls`).
pub extern "system" fn DisableThreadLibraryCalls(module: *mut c_void) -> i32 {
    host::disable_thread_library_calls(module)
}

/// Title debug output goes to our log (no debugger needs to be attached).
pub extern "system" fn OutputDebugStringA(text: *const u8) {
    if !text.is_null() {
        let text = narrow(text);
        host::note_title_output(text.trim());
        tracing::info!(target: "title", "{}", text.trim_end());
    }
}

/// See [`OutputDebugStringA`].
pub extern "system" fn OutputDebugStringW(text: *const u16) {
    if !text.is_null() {
        let text = wide(text);
        host::note_title_output(text.trim());
        tracing::info!(target: "title", "{}", text.trim_end());
    }
}

/// The CRT's `exit`, through which the title's entry point returns: logs
/// the code and the caller, then exits on the host.
pub extern "C" fn exit(code: i32) -> ! {
    tracing::warn!(code, from = %host::callers(), "title exits");
    host::exit(code)
}

/// The title's `ExitProcess`: Windows tells every loaded DLL the process is
/// ending before it goes; title images are mapped by us (prepared copies
/// with no entry point and no TLS callbacks), so the OS loader tells them
/// nothing and only our notices can. The CRT's atexit functions do not run,
/// as Windows does not run them for `ExitProcess`.
pub extern "system" fn ExitProcess(code: u32) -> ! {
    tracing::warn!(code, from = %host::callers(), "title calls ExitProcess");
    #[cfg(windows)]
    victory_loader::exit_notices();
    host::exit_process(code)
}

/// The CRT's `abort` (also reached from `terminate`): logged like [`exit`].
pub extern "C" fn abort() -> ! {
    tracing::error!(from = %host::callers(), "title aborts");
    host::abort()
}

/// The CRT's `terminate` and the STL's invalid-argument exit: logged, then
/// the host's `abort`.
pub extern "C" fn terminate() -> ! {
    tracing::error!(from = %host::callers(), "title calls terminate");
    host::abort()
}

/// See [`terminate`].
pub extern "C" fn _invalid_parameter_noinfo_noreturn() -> ! {
    tracing::error!(from = %host::callers(), "title passed an invalid parameter");
    host::abort()
}

/// The title's unhandled-exception filter. Ours stands in front of it and
/// reports the crash first; the title still gets its own back.
static TITLE_FILTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub extern "system" fn SetUnhandledExceptionFilter(filter: usize) -> usize {
    host::set_unhandled_exception_filter(report_unhandled);
    TITLE_FILTER.swap(filter, std::sync::atomic::Ordering::AcqRel)
}

extern "system" fn report_unhandled(info: *const c_void) -> i32 {
    host::report_unhandled(info);
    match TITLE_FILTER.load(std::sync::atomic::Ordering::Acquire) {
        0 => 0, // EXCEPTION_CONTINUE_SEARCH
        filter => {
            type Filter = extern "system" fn(*const c_void) -> i32;
            // SAFETY: the title registered this filter.
            let filter: Filter = unsafe { std::mem::transmute(filter) };
            filter(info)
        }
    }
}

/// See [`exit`]; only the current process is logged.
pub extern "system" fn TerminateProcess(process: *mut c_void, code: u32) -> i32 {
    if process as isize == -1 {
        tracing::warn!(code, from = %host::callers(), "title terminates the process");
    }
    host::terminate_process(process, code)
}

/// The pseudo handle of one of our modules: its address, never a real image.
fn handle(m: &HleModule) -> *mut c_void {
    m as *const HleModule as *mut c_void
}

enum ModuleLookup {
    /// Handled directly: a title image, a pseudo module, or a refused lookup (`NULL`).
    Resolved(*mut c_void),
    /// An allow-listed host System32 DLL, validated as a bare file name.
    Host(String),
}

/// The host's `System32` directory (lower-case, without trailing `\`), taken
/// from `kernel32.dll`'s own loaded path.
fn system32_dir() -> Option<String> {
    static DIR: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let name: Vec<u16> = "kernel32.dll".encode_utf16().chain([0]).collect();
        let module = host::get_module_handle_w(name.as_ptr());
        if module.is_null() {
            return None;
        }
        let mut buf = [0u16; 512];
        let len = host::get_module_file_name_w(module, buf.as_mut_ptr(), buf.len() as u32) as usize;
        if len == 0 || len >= buf.len() {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len]);
        let full = full.strip_prefix(r"\\?\").unwrap_or(&full);
        let (dir, _) = full.rsplit_once('\\')?;
        Some(dir.trim_end_matches('\\').to_ascii_lowercase())
    })
    .clone()
}

/// True if `path` names a host DLL without escaping `System32`: either a bare
/// file name (`kernel32`, `dbghelp.dll`), or a direct child of the host's
/// `System32` directory (optionally prefixed with `\\?\`) with no traversal.
fn is_allowed_host_path(path: &str) -> bool {
    if crate::host::is_bare_dll_name(path) {
        return true;
    }
    let trimmed = path.strip_prefix(r"\\?\").unwrap_or(path);
    if trimmed.starts_with(['\\', '/']) {
        return false;
    }
    let Some((dir, name)) = trimmed.rsplit_once(['\\', '/']) else {
        return false;
    };
    if !crate::host::is_bare_dll_name(name) {
        return false;
    }
    let normalized_dir = dir.replace('/', "\\");
    let normalized_dir = normalized_dir.trim_end_matches('\\');
    if normalized_dir
        .split('\\')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return false;
    }
    system32_dir().is_some_and(|sys32| normalized_dir.eq_ignore_ascii_case(&sys32))
}

/// The title's images and our console modules by name; allow-listed host DLLs
/// return [`ModuleLookup::Host`] with their bare name so callers load them
/// from System32 only (as at import binding); others fail. A load maps a
/// title DLL not mapped yet; a load as data hands it to the host from the
/// title's folder.
fn find_module(path: &str, ask: Ask) -> ModuleLookup {
    let file = dll_file(path);
    match resolve(&file, ask, runtime::title_dir().as_deref()) {
        // An allow-listed name pointed outside System32 is beyond what we guard.
        Found::Host if !is_allowed_host_path(path) => answer(path, Found::Refused),
        found => answer(&file, found),
    }
}

/// The file name a module name means: its last component, and, as the
/// Windows loader reads it, a name without extension is a DLL.
fn dll_file(path: &str) -> String {
    let file = path.rsplit(['\\', '/']).next().unwrap_or(path);
    if file.contains('.') {
        file.to_owned()
    } else {
        format!("{file}.dll")
    }
}

/// What [`resolve`] made of a module name.
#[derive(Debug, PartialEq)]
enum Found {
    /// A title image or one of our pseudo modules (null: mapping failed).
    Module(*mut c_void),
    /// A DLL the host policy passes through: the host's to answer.
    Host,
    /// One of the title's DLLs, in its folder, not mapped (yet): asked
    /// without loading it, as `GetModuleHandle` does.
    NotLoaded,
    /// One of the title's DLLs, not mapped, loaded as data with these
    /// flags: the host maps its file, which runs no code.
    DataFile(std::path::PathBuf, u32),
    /// A host DLL outside the host policy.
    Refused,
}

/// [`find_module`] for the file name `file`, with the title's DLLs in
/// `title_dir`.
fn resolve(file: &str, ask: Ask, title_dir: Option<&std::path::Path>) -> Found {
    let load = ask == Ask::Load;
    // Loads go through the title DLL loader first: it waits for a DLL that
    // another thread is still initialising, as the Windows loader lock does.
    if load {
        match runtime::load_title_dll(file) {
            Ok(Some(base)) => return Found::Module(base as *mut c_void),
            Ok(None) => {}
            // Not the host: it would load the unpatched DLL from the title's folder.
            Err(error) => {
                tracing::error!(dll = file, %error, "mapping a title DLL failed");
                host::set_last_error(ERROR_MOD_NOT_FOUND);
                return Found::Module(std::ptr::null_mut());
            }
        }
    }
    if let Some(base) = runtime::image_named(file) {
        return Found::Module(base as *mut c_void);
    }
    // DLLs the host has too are real host modules, whatever `--strict` says.
    let host_dll = HostPolicy::default().allows(file);
    if !host_dll && let Some(m) = registry().iter().find(|m| m.serves(file)) {
        if load {
            tracing::info!(dll = file, "loaded as a pseudo module");
        }
        return Found::Module(handle(m));
    }
    if host_dll {
        return Found::Host;
    }
    let title_file = title_dir
        .map(|dir| dir.join(file))
        .filter(|path| path.is_file());
    match (ask, title_file) {
        (Ask::Probe, Some(_)) => return Found::NotLoaded,
        (Ask::Data(flags), Some(path)) => return Found::DataFile(path, flags),
        _ => {}
    }
    // Any other host DLL (wininet, urlmon, ...) is beyond what we guard, and
    // the console does not have it. (A host DLL named by a path outside
    // System32 is refused by [`find_module`].)
    Found::Refused
}

/// What the title is given for `found`: [`ModuleLookup::Host`] (the bare
/// name) asks the host's System32; a title DLL loaded as data is the host's
/// load of its file; a title DLL not loaded yet and a refused one are `NULL`
/// with `ERROR_MOD_NOT_FOUND`, as the host answers for a module it does not
/// have.
fn answer(file: &str, found: Found) -> ModuleLookup {
    match found {
        Found::Module(module) => return ModuleLookup::Resolved(module),
        Found::Host => return ModuleLookup::Host(file.to_owned()),
        Found::DataFile(path, flags) => {
            tracing::debug!(dll = file, flags, "a title DLL loaded as data by the host");
            let (path, none) = (wide_path(&path), std::ptr::null_mut());
            return ModuleLookup::Resolved(host::load_library_ex_w(path.as_ptr(), none, flags));
        }
        Found::NotLoaded => tracing::debug!(dll = file, "a title DLL not loaded yet"),
        Found::Refused => refuse(file),
    }
    host::set_last_error(ERROR_MOD_NOT_FOUND);
    ModuleLookup::Resolved(std::ptr::null_mut())
}

/// A NUL-terminated wide path, for the host.
fn wide_path(path: &std::path::Path) -> Vec<u16> {
    path.to_string_lossy()
        .encode_utf16()
        .chain(Some(0))
        .collect()
}

/// DLL names the title was refused, each logged once.
static REFUSED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Logs a DLL name the title is refused, once.
fn refuse(file: &str) {
    let file = file.to_ascii_lowercase();
    let mut refused = REFUSED.lock().unwrap_or_else(|e| e.into_inner());
    if !refused.contains(&file) {
        tracing::info!(dll = file, "a host DLL outside the host policy: refused");
        refused.push(file);
    }
}

const ERROR_MOD_NOT_FOUND: u32 = 126;

/// The title's argument list: the program, then what was given after `--`.
/// The host's own would be ours (`victory run <exe> ...`), and the title
/// looks at fixed places in it (`-skipToIIS` only as the first argument).
struct TitleArgv {
    count: std::cell::UnsafeCell<i32>,
    list: std::cell::UnsafeCell<*mut *mut c_char>,
}

// SAFETY: never written here after it was made; the title's C runtime start
// reads it once, on one thread.
unsafe impl Send for TitleArgv {}
// SAFETY: as above.
unsafe impl Sync for TitleArgv {}

/// Kept for the whole run: the title holds on to the pointers.
fn title_argv(program: &str, args: &[String]) -> TitleArgv {
    let list: Vec<*mut c_char> = std::iter::once(program)
        .chain(args.iter().map(String::as_str))
        .filter_map(|a| std::ffi::CString::new(a).ok())
        .map(std::ffi::CString::into_raw)
        .collect();
    let count = list.len() as i32;
    // `argv[argc]` is null.
    let list: Box<[*mut c_char]> = list.into_iter().chain(Some(std::ptr::null_mut())).collect();
    TitleArgv {
        count: count.into(),
        list: Box::leak(list).as_mut_ptr().into(),
    }
}

fn argv() -> &'static TitleArgv {
    static ARGV: std::sync::OnceLock<TitleArgv> = std::sync::OnceLock::new();
    ARGV.get_or_init(|| {
        // The program's name stays what the host says (as it was before).
        let program = std::env::args_os().next().unwrap_or_default();
        let args = runtime::title_args();
        tracing::info!(?args, "the title's arguments");
        title_argv(&program.to_string_lossy(), args)
    })
}

/// See [`TitleArgv`].
pub extern "C" fn __p___argc() -> *mut i32 {
    argv().count.get()
}

/// See [`TitleArgv`].
pub extern "C" fn __p___argv() -> *mut *mut *mut c_char {
    argv().list.get()
}

/// One argument as `CommandLineToArgvW` and the C runtime read it back:
/// quoted when empty or holding a blank or quote, a quote escaped, and the
/// backslashes before a quote (or the closing one) doubled.
fn quote_arg(arg: &str, line: &mut String) {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\x0b', '"']) {
        line.push_str(arg);
        return;
    }
    line.push('"');
    let mut slashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                line.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
                slashes = 0;
            }
            _ => {
                line.extend(std::iter::repeat_n('\\', slashes));
                slashes = 0;
            }
        }
        if c != '\\' {
            line.push(c);
        }
    }
    line.extend(std::iter::repeat_n('\\', slashes * 2));
    line.push('"');
}

/// The program and the title's arguments as one command line. The program
/// is read without escapes (up to the first blank, or between quotes), so
/// it is only quoted, which a path without quotes survives.
fn command_line(program: &str, args: &[String]) -> String {
    let mut line = if program.contains([' ', '\t']) {
        format!("\"{program}\"")
    } else {
        program.to_owned()
    };
    for arg in args {
        line.push(' ');
        quote_arg(arg, &mut line);
    }
    line
}

/// The title's command line, both widths, kept for the whole run: the
/// title may hold on to the pointer.
fn title_command_line() -> &'static (std::ffi::CString, Vec<u16>) {
    static LINE: std::sync::OnceLock<(std::ffi::CString, Vec<u16>)> = std::sync::OnceLock::new();
    LINE.get_or_init(|| {
        let program = std::env::args_os().next().unwrap_or_default();
        let line = command_line(&program.to_string_lossy(), runtime::title_args());
        tracing::info!(%line, "the title's command line");
        let wide: Vec<u16> = line.encode_utf16().chain(Some(0)).collect();
        (host::ansi(&wide), wide)
    })
}

/// The command line that matches [`__p___argv`]: the host's is ours
/// (`victory play <exe> --res ...`), options the title must not see. The
/// narrow line is the wide one in the ANSI code page, as Windows gives it
/// (a character the code page lacks becomes its default character); a NUL
/// inside an argument ends it there, as in [`title_argv`].
pub extern "system" fn GetCommandLineA() -> *const c_char {
    title_command_line().0.as_ptr()
}

/// See [`GetCommandLineA`].
pub extern "system" fn GetCommandLineW() -> *const u16 {
    title_command_line().1.as_ptr()
}

/// The title's thread priorities, but for the lowest two, which become
/// "below normal". Six of the title's threads run at "idle", the streaming
/// pager's among them; on the console they have what the rest of the title
/// leaves of its cores. A PC's processors are also wanted by other programs
/// and by our own workers (sixteen when pipelines are made): with every
/// one of them busy such a thread ran once in four seconds or so, when the
/// host's scheduler took pity, and the loading that waits for it with it
/// (run stream-3: loads seen to be done 1.1 s late on average, 4.8 s at
/// worst). `VICTORY_TITLE_PRIORITIES=0`: as the title sets them.
///
/// `VICTORY_STARTUP_PRIORITIES=<seconds>` (off by default) raises them for
/// the first seconds of the run only, while the title loads beside the
/// pipeline library's loads, and gives them back what they asked for after
/// (with `VICTORY_TITLE_PRIORITIES=0`; without it they stay raised). It
/// also holds every title thread at normal at most, for the whole run: the
/// process runs above normal, and a title thread at "highest" or "time
/// critical" would be level with or above the normal threads of another program
/// in the high class that must not wait for us.
fn title_priority(asked: i32, raise: bool, cap: bool) -> i32 {
    const IDLE: i32 = -15;
    const LOWEST: i32 = -2;
    const BELOW_NORMAL: i32 = -1;
    const NORMAL: i32 = 0;
    const TIME_CRITICAL: i32 = 15;
    match asked {
        IDLE..=LOWEST if raise => BELOW_NORMAL,
        1..=TIME_CRITICAL if cap => NORMAL,
        other => other,
    }
}

/// Whether idle and lowest asks are raised, and asks above normal held at
/// normal, `elapsed` into the run: see [`title_priority`].
fn priority_rules(
    as_set: bool,
    startup: Option<std::time::Duration>,
    elapsed: std::time::Duration,
) -> (bool, bool) {
    match startup {
        None => (!as_set, false),
        Some(window) => (!as_set || elapsed < window, true),
    }
}

/// `VICTORY_STARTUP_PRIORITIES`, in seconds.
fn startup_window() -> Option<std::time::Duration> {
    static WINDOW: std::sync::OnceLock<Option<std::time::Duration>> = std::sync::OnceLock::new();
    *WINDOW.get_or_init(|| {
        let window = std::env::var("VICTORY_STARTUP_PRIORITIES")
            .ok()?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|s| s.is_finite() && *s > 0.0)
            .map(std::time::Duration::from_secs_f64)?;
        tracing::info!(
            seconds = window.as_secs_f64(),
            "title threads raised at startup, and held at normal at most"
        );
        std::thread::Builder::new()
            .name("startup-priorities".into())
            .spawn(move || {
                std::thread::sleep(window.saturating_sub(run_time()));
                give_back_startup_raises();
            })
            .ok();
        Some(window)
    })
}

/// How long the process has run.
fn run_time() -> std::time::Duration {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let [mut created, mut exited, mut kernel, mut user, mut now] = [zero; 5];
    // SAFETY: plain calls on our own process, into locals.
    let ok = unsafe {
        GetSystemTimeAsFileTime(&mut now);
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    } != 0;
    if !ok {
        return std::time::Duration::ZERO;
    }
    std::time::Duration::from_nanos(ticks(now).saturating_sub(ticks(created)) * 100)
}

/// Title threads raised only by `VICTORY_STARTUP_PRIORITIES`, each with the
/// priority it asked for; `None` once they were given it back.
static STARTUP_RAISED: std::sync::Mutex<Option<Vec<(usize, i32)>>> =
    std::sync::Mutex::new(Some(Vec::new()));

/// Ends the startup raise: each thread it raised gets what it asked for.
fn give_back_startup_raises() {
    use windows_sys::Win32::Foundation::CloseHandle;
    let Some(raised) = STARTUP_RAISED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    else {
        return;
    };
    let threads = raised.len();
    for (thread, asked) in raised {
        // SAFETY: our own duplicate of the thread's handle, closed once.
        unsafe {
            windows_sys::Win32::System::Threading::SetThreadPriority(thread as _, asked);
            CloseHandle(thread as _);
        }
    }
    tracing::info!(
        threads,
        at = run_time().as_secs_f64(),
        "startup raise of title threads ended"
    );
}

/// [`title_priority`]. Each value the title asks for is logged once.
pub extern "system" fn SetThreadPriority(thread: *mut c_void, priority: i32) -> i32 {
    use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    static AS_SET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static ASKED: std::sync::Mutex<Vec<i32>> = std::sync::Mutex::new(Vec::new());
    let as_set = *AS_SET
        .get_or_init(|| std::env::var_os("VICTORY_TITLE_PRIORITIES").is_some_and(|v| v == "0"));
    let startup = startup_window();
    let (mut raise, cap) = priority_rules(as_set, startup, run_time());
    if raise
        && as_set
        && title_priority(priority, true, cap) != title_priority(priority, false, cap)
    {
        // Raised for startup only: kept to be given back, unless that was
        // done already.
        let mut raised = STARTUP_RAISED.lock().unwrap_or_else(|e| e.into_inner());
        let mut kept = std::ptr::null_mut();
        // SAFETY: a duplicate of the title's handle (a real one also for
        // the current thread's pseudo handle), closed when given back.
        raise = raised.is_some()
            && unsafe {
                DuplicateHandle(
                    GetCurrentProcess(),
                    thread,
                    GetCurrentProcess(),
                    &mut kept,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            } != 0;
        if let Some(raised) = raised.as_mut().filter(|_| raise) {
            raised.push((kept as usize, priority));
        }
    }
    let given = title_priority(priority, raise, cap);
    let mut asked = ASKED.lock().unwrap_or_else(|e| e.into_inner());
    if !asked.contains(&priority) {
        asked.push(priority);
        tracing::info!(
            asked = priority,
            given,
            "a title thread asks for this priority (logged once per value)"
        );
    }
    drop(asked);
    // SAFETY: the title passes a thread handle.
    unsafe { windows_sys::Win32::System::Threading::SetThreadPriority(thread, given) }
}

/// How the title's thread affinities are applied (`VICTORY_TITLE_AFFINITY`):
/// on dual-CCD CPUs (detected via L3 cache topology, e.g. Ryzen 7900X3D /
/// 7950X3D / 9950X3D) the default (`1ccd`, also used when unset) pins all
/// title threads onto the largest-L3 CCD in physical-core-first order while
/// carving out the last physical core reserved for `victory-submit` (e.g.
/// `0x3ff` on 7900X3D, `0x3fff` on 7950X3D/9950X3D). On single-CCD CPUs the
/// default is `fast` (maps the title's processor numbers onto the host's
/// fastest processors first). Explicit overrides: `fast`, `free`, `keep`,
/// `1ccd`, and `mask:<hex>`.
///
/// The title pins its threads by processor number, as on the console's eight
/// cores that are all alike: its busiest workers (at "highest") to 0-7, one
/// thread at "time critical" to 13 alone. On a processor with two kinds of
/// core those numbers are a mix: on an Intel Core Ultra 7 265K the fast
/// cores are 0, 1, 6-9, 18 and 19, so 0-7 held four slow ones and 13 is a
/// slow one (thread dump in the prison cell, 2026-11-27). On a dual-CCD
/// Ryzen 7900X3D (12C/24T, 6 cores/12 threads per CCD), `fast` leaves 0-7 on
/// 4 physical cores (SMT fighting) and puts the "time critical" thread on CPU
/// 13 (CCD1, cross-CCD cache-line thrashing against `victory-list-*`). `b166`
/// confirmed `mask:0x3ff` cut GPU idle time in half (`12.6 -> 4.6-5.9 ms`),
/// lifted GPU utilization `66% -> 81-86%`, and gained `+2.5 to +4.5 FPS`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TitleAffinity {
    Fast,
    Free,
    Keep,
    Mask(usize),
}

#[cfg(windows)]
fn largest_l3_ccd_mask() -> Option<usize> {
    use windows_sys::Win32::System::SystemInformation::{
        CACHE_RELATIONSHIP, GetLogicalProcessorInformationEx, RelationCache,
        SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
    };
    let mut bytes = 0u32;
    // SAFETY: a size query, then the call into a buffer of that size.
    unsafe { GetLogicalProcessorInformationEx(RelationCache, std::ptr::null_mut(), &mut bytes) };
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
    // SAFETY: as above; the buffer holds `bytes` bytes, aligned for the records.
    let ok = unsafe {
        GetLogicalProcessorInformationEx(RelationCache, buffer.as_mut_ptr().cast(), &mut bytes)
    };
    if ok == 0 {
        return None;
    }
    let (start, bytes) = (buffer.as_ptr().cast::<u8>(), bytes as usize);
    let body = std::mem::offset_of!(SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX, Anonymous);
    let mut caches: Vec<(u8, usize, u32)> = Vec::new();
    let mut at = 0usize;
    while at + body <= bytes {
        // SAFETY: a record's relationship and size, inside the buffer.
        let (relationship, size) = unsafe {
            (
                start.add(at).cast::<i32>().read_unaligned(),
                start.add(at + 4).cast::<u32>().read_unaligned() as usize,
            )
        };
        if size == 0 || at + size > bytes {
            break;
        }
        if relationship == RelationCache && size >= body + size_of::<CACHE_RELATIONSHIP>() {
            // SAFETY: a cache's record, whole inside the buffer; its first mask.
            let (cache, mask) = unsafe {
                let cache = start
                    .add(at + body)
                    .cast::<CACHE_RELATIONSHIP>()
                    .read_unaligned();
                (cache, cache.Anonymous.GroupMask)
            };
            if mask.Group == 0 && mask.Mask != 0 {
                caches.push((cache.Level, mask.Mask, cache.CacheSize));
            }
        }
        at += size;
    }
    let last_level = caches.iter().map(|c| c.0).max()?;
    let last_caches: Vec<(usize, u32)> = caches
        .into_iter()
        .filter(|c| c.0 == last_level)
        .map(|c| (c.1, c.2))
        .collect();
    if last_caches.len() < 2 {
        return None;
    }
    // Prefer the largest L3 CCD (3D V-Cache); if equal (symmetric dual-CCD),
    // pick the first CCD (`min_by_key` on mask lowest bit).
    let best = last_caches
        .iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.trailing_zeros().cmp(&a.0.trailing_zeros())))?;
    Some(best.0)
}

/// Clears the highest physical core (all SMT siblings) from `ccd_mask` to
/// leave `victory-submit`'s carved V-Cache core (`cores::carve_last_core`)
/// strictly free of title threads. Returns `ccd_mask` unchanged if fewer than
/// 2 physical cores exist in `ccd_mask`.
fn carve_last_core_from_mask(procs: &[(u8, u8, u8)], ccd_mask: usize) -> usize {
    let Some(last_core) = procs
        .iter()
        .filter(|&&(lp, _, _)| u32::from(lp) < usize::BITS && (ccd_mask & (1usize << lp)) != 0)
        .map(|&(_, _, core)| core)
        .max()
    else {
        return ccd_mask;
    };
    let mut carved = ccd_mask;
    for &(lp, _, core) in procs {
        if core == last_core && u32::from(lp) < usize::BITS {
            carved &= !(1usize << lp);
        }
    }
    if carved != 0 { carved } else { ccd_mask }
}

/// Whether `victory_gpu::cores` carves the last physical core of the V-Cache
/// CCD for `victory-submit` (`VcacheAll` / `VcacheSubmit` + submit core alone).
#[cfg(windows)]
fn submit_carves_vcache_core() -> bool {
    let alone = std::env::var_os("VICTORY_SUBMIT_CORE_ALONE").is_none_or(|v| v != "0");
    if !alone {
        return false;
    }
    !matches!(
        std::env::var("VICTORY_OFF_TITLE_CCD").ok().as_deref().map(str::trim),
        Some("0" | "off" | "worker" | "ccd1")
    )
}

#[cfg(windows)]
fn default_title_ccd_mask() -> Option<usize> {
    let ccd = largest_l3_ccd_mask()?;
    if submit_carves_vcache_core()
        && let Some(procs) = group0_processors()
    {
        return Some(carve_last_core_from_mask(&procs, ccd));
    }
    Some(ccd)
}

fn parse_title_affinity(spec: Option<&str>, auto_1ccd: Option<usize>) -> TitleAffinity {
    match spec.map(str::trim) {
        Some("fast") => TitleAffinity::Fast,
        Some("free") => TitleAffinity::Free,
        Some("keep") => TitleAffinity::Keep,
        Some("1ccd") => match auto_1ccd {
            Some(mask) if mask != 0 => TitleAffinity::Mask(mask),
            _ => TitleAffinity::Fast,
        },
        Some(s) if s.starts_with("mask:") => {
            let hex = s.trim_start_matches("mask:").trim_start_matches("0x").trim_start_matches("0X");
            match usize::from_str_radix(hex, 16) {
                Ok(mask) if mask != 0 => TitleAffinity::Mask(mask),
                _ => TitleAffinity::Fast,
            }
        }
        None | Some("") => match auto_1ccd {
            Some(mask) if mask != 0 => TitleAffinity::Mask(mask),
            _ => TitleAffinity::Fast,
        },
        _ => TitleAffinity::Fast,
    }
}

fn title_affinity() -> TitleAffinity {
    static MODE: std::sync::OnceLock<TitleAffinity> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        let env = std::env::var("VICTORY_TITLE_AFFINITY").ok();
        #[cfg(windows)]
        let auto_1ccd = match env.as_deref().map(str::trim) {
            None | Some("") | Some("1ccd") => default_title_ccd_mask(),
            _ => None,
        };
        #[cfg(not(windows))]
        let auto_1ccd = None;
        let mode = parse_title_affinity(env.as_deref(), auto_1ccd);
        if let TitleAffinity::Mask(mask) = mode {
            tracing::info!(
                mask = %format!("{mask:#x}"),
                "title threads pinned to single CCD mask (VICTORY_TITLE_AFFINITY)"
            );
        }
        mode
    })
}

/// Logical processors in group 0: `(logical_processor, efficiency_class, core_index)`.
#[cfg(windows)]
fn group0_processors() -> Option<Vec<(u8, u8, u8)>> {
    static PROCS: std::sync::OnceLock<Option<Vec<(u8, u8, u8)>>> = std::sync::OnceLock::new();
    PROCS
        .get_or_init(|| {
            use windows_sys::Win32::System::SystemInformation::{
                GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION,
            };
            use windows_sys::Win32::System::Threading::GetCurrentProcess;
            let mut bytes = 0u32;
            // SAFETY: a size query, then the call into a buffer of that size.
            unsafe {
                GetSystemCpuSetInformation(
                    std::ptr::null_mut(),
                    0,
                    &mut bytes,
                    GetCurrentProcess(),
                    0,
                )
            };
            let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
            // SAFETY: as above; the buffer holds `bytes` bytes, aligned for the records.
            let ok = unsafe {
                GetSystemCpuSetInformation(
                    buffer.as_mut_ptr().cast(),
                    bytes,
                    &mut bytes,
                    GetCurrentProcess(),
                    0,
                )
            };
            if ok == 0 {
                return None;
            }
            let mut cores = Vec::new();
            let mut at = 0usize;
            while at + size_of::<SYSTEM_CPU_SET_INFORMATION>() <= bytes as usize {
                // SAFETY: a record inside the buffer; each says its own size.
                let info = unsafe {
                    &*(buffer
                        .as_ptr()
                        .cast::<u8>()
                        .add(at)
                        .cast::<SYSTEM_CPU_SET_INFORMATION>())
                };
                if info.Size == 0 {
                    break;
                }
                // SAFETY: the record's type is CpuSet (the only one there is).
                let set = unsafe { &info.Anonymous.CpuSet };
                if set.Group == 0 {
                    cores.push((
                        set.LogicalProcessorIndex,
                        set.EfficiencyClass,
                        set.CoreIndex,
                    ));
                }
                at += info.Size as usize;
            }
            Some(cores)
        })
        .clone()
}

/// The host's logical processors of group 0, fastest first: by efficiency
/// class (higher is faster), then by number. `None` if they could not be
/// read.
#[cfg(windows)]
fn fast_first() -> Option<&'static [u8]> {
    static ORDER: std::sync::OnceLock<Option<Vec<u8>>> = std::sync::OnceLock::new();
    ORDER
        .get_or_init(|| {
            let procs = group0_processors()?;
            let pairs: Vec<(u8, u8)> = procs.into_iter().map(|(lp, eff, _)| (lp, eff)).collect();
            Some(order_fast_first(&pairs))
        })
        .as_deref()
}

/// Logical processors within `mask`, ordered primary physical core first and
/// SMT siblings second (so console threads 0..N spread across distinct physical
/// cores before sharing SMT siblings).
fn order_mask_physical_first(procs: &[(u8, u8, u8)], mask: usize) -> Vec<u8> {
    let mut in_mask: Vec<(u8, u8)> = procs
        .iter()
        .filter(|&&(lp, _, _)| (lp as u32) < usize::BITS && (mask & (1usize << lp)) != 0)
        .map(|&(lp, _, core)| (lp, core))
        .collect();
    in_mask.sort_by_key(|&(lp, _)| lp);
    let mut primary = Vec::with_capacity(in_mask.len());
    let mut siblings = Vec::new();
    let mut seen_cores = Vec::new();
    for (lp, core) in in_mask {
        if seen_cores.contains(&core) {
            siblings.push(lp);
        } else {
            seen_cores.push(core);
            primary.push(lp);
        }
    }
    primary.extend(siblings);
    primary
}

#[cfg(windows)]
fn mask_order(mask: usize) -> Vec<u8> {
    static CACHED: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    CACHED
        .get_or_init(|| {
            if let Some(procs) = group0_processors() {
                let ordered = order_mask_physical_first(&procs, mask);
                if !ordered.is_empty() {
                    return ordered;
                }
            }
            (0..usize::BITS as u8)
                .filter(|&i| (mask & (1usize << i)) != 0)
                .collect()
        })
        .clone()
}

/// Remaps `mask` strictly inside `order` (wrapping processor index modulo
/// `order.len()` so high console CPU indices like 13 stay on the target CCD).
fn remap_mask_wrapped(mask: usize, order: &[u8]) -> usize {
    if order.is_empty() {
        return mask;
    }
    let mut out = 0usize;
    for i in 0..usize::BITS as usize {
        if mask & (1 << i) == 0 {
            continue;
        }
        let to = order[i % order.len()] as usize;
        if to < usize::BITS as usize {
            out |= 1 << to;
        }
    }
    out
}

/// Logical processor numbers ordered fastest first (stable by number), from
/// `(number, efficiency class)` pairs.
fn order_fast_first(cores: &[(u8, u8)]) -> Vec<u8> {
    let mut cores = cores.to_vec();
    cores.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    cores.into_iter().map(|c| c.0).collect()
}

/// The title's processor mask with its processor `i` taken as the `i`-th of
/// `order`; bits past `order` stay as they are.
fn remap_mask(mask: usize, order: &[u8]) -> usize {
    let mut out = 0usize;
    for i in 0..usize::BITS as usize {
        if mask & (1 << i) == 0 {
            continue;
        }
        let to = order.get(i).map_or(i, |&p| p as usize);
        if to < usize::BITS as usize {
            out |= 1 << to;
        }
    }
    out
}

/// [`title_affinity`].
#[cfg(windows)]
pub extern "system" fn SetThreadGroupAffinity(
    thread: *mut c_void,
    affinity: *const windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY,
    previous: *mut windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY,
) -> i32 {
    use windows_sys::Win32::System::Threading::{
        GetThreadGroupAffinity, SetThreadGroupAffinity as host_set,
    };
    let mode = title_affinity();
    if affinity.is_null() || mode == TitleAffinity::Keep {
        // SAFETY: the title's arguments, as given.
        return unsafe { host_set(thread, affinity, previous) };
    }
    if mode == TitleAffinity::Free {
        // As if it were done: the thread keeps what it has, and the title is
        // told that as before.
        if !previous.is_null() {
            // SAFETY: the title's thread handle and its out pointer.
            return unsafe { GetThreadGroupAffinity(thread, previous) };
        }
        return 1;
    }
    // SAFETY: the title passes a valid affinity to read.
    let mut asked = unsafe { *affinity };
    if asked.Group == 0 {
        match mode {
            TitleAffinity::Mask(ccd_mask) => {
                let order = mask_order(ccd_mask);
                let mapped = remap_mask_wrapped(asked.Mask, &order);
                if mapped != 0 {
                    asked.Mask = mapped;
                }
            }
            TitleAffinity::Fast => {
                if let Some(order) = fast_first() {
                    let mapped = remap_mask(asked.Mask, order);
                    if mapped != 0 {
                        asked.Mask = mapped;
                    }
                }
            }
            TitleAffinity::Free | TitleAffinity::Keep => {}
        }
    }
    // SAFETY: the title's thread handle and out pointer, our copy of its affinity.
    unsafe { host_set(thread, &asked, previous) }
}

/// [`title_affinity`] for callers using `SetThreadAffinityMask`.
#[cfg(windows)]
pub extern "system" fn SetThreadAffinityMask(thread: *mut c_void, mask: usize) -> usize {
    use windows_sys::Win32::System::Threading::{
        GetThreadGroupAffinity, SetThreadAffinityMask as host_set,
    };
    let mode = title_affinity();
    if mask == 0 || mode == TitleAffinity::Keep {
        // SAFETY: the title's arguments, as given.
        return unsafe { host_set(thread, mask) };
    }
    if mode == TitleAffinity::Free {
        let mut prev = windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY::default();
        // SAFETY: the title's thread handle and our stack struct.
        if unsafe { GetThreadGroupAffinity(thread, &mut prev) } != 0 && prev.Mask != 0 {
            return prev.Mask;
        }
        return mask;
    }
    let mapped = match mode {
        TitleAffinity::Mask(ccd_mask) => {
            let order = mask_order(ccd_mask);
            remap_mask_wrapped(mask, &order)
        }
        TitleAffinity::Fast => fast_first().map_or(mask, |order| remap_mask(mask, order)),
        TitleAffinity::Free | TitleAffinity::Keep => mask,
    };
    let effective = if mapped != 0 { mapped } else { mask };
    // SAFETY: the title's thread handle and our remapped affinity mask.
    unsafe { host_set(thread, effective) }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "kernel",
        dlls: &[
            "kernel32.dll",
            "kernelbase.dll",
            "api-ms-win-core-libraryloader-*",
            "api-ms-win-core-processthreads-*",
            "api-ms-win-core-processtopology-*",
            "api-ms-win-core-debug-*",
            "api-ms-win-core-errorhandling-*",
            "api-ms-win-core-processenvironment-*",
            "api-ms-win-crt-runtime-*",
        ],
        exports: vec![
            hle_export!(__p___argc),
            hle_export!(__p___argv),
            hle_export!(GetCommandLineA),
            hle_export!(GetCommandLineW),
            hle_export!(GetModuleHandleW),
            hle_export!(GetModuleHandleA),
            hle_export!(GetModuleHandleExW),
            hle_export!(GetModuleHandleExA),
            hle_export!(GetModuleFileNameW),
            hle_export!(GetModuleFileNameA),
            hle_export!(LoadLibraryExA),
            hle_export!(LoadLibraryExW),
            hle_export!(LoadLibraryA),
            hle_export!(LoadLibraryW),
            hle_export!(GetProcAddress),
            hle_export!(FreeLibrary),
            hle_export!(DisableThreadLibraryCalls),
            hle_export!(OutputDebugStringA),
            hle_export!(OutputDebugStringW),
            hle_export!(exit),
            hle_export!(ExitProcess),
            hle_export!(abort),
            hle_export!(terminate),
            hle_export!(_invalid_parameter_noinfo_noreturn),
            hle_export!(TerminateProcess),
            hle_export!(SetUnhandledExceptionFilter),
            hle_export!(SetThreadPriority),
            #[cfg(windows)]
            hle_export!(SetThreadGroupAffinity),
            #[cfg(windows)]
            hle_export!(SetThreadAffinityMask),
        ],
    }
}

/// The return addresses above the caller, as `module+rva`, for logs.
#[cfg(feature = "diagnostics")]
pub(crate) fn callers() -> String {
    host::callers()
}

#[cfg(windows)]
mod host {
    use std::ffi::c_void;

    use windows_sys::Win32::Foundation::{FreeLibrary, SetLastError};
    use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
    use windows_sys::Win32::System::LibraryLoader::{
        DisableThreadLibraryCalls, GetModuleFileNameA, GetModuleFileNameW, GetModuleHandleW,
        GetProcAddress, LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
        LOAD_LIBRARY_SEARCH_USER_DIRS, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
        GetModuleHandleExA, GetModuleHandleExW,
    };
    use windows_sys::Win32::System::Threading::{ExitProcess, TerminateProcess};

    /// Search-path flags that widen resolution beyond `System32` or conflict
    /// with `LOAD_LIBRARY_SEARCH_SYSTEM32`.
    const UNSAFE_SEARCH_FLAGS: u32 = LOAD_WITH_ALTERED_SEARCH_PATH
        | LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR
        | LOAD_LIBRARY_SEARCH_APPLICATION_DIR
        | LOAD_LIBRARY_SEARCH_USER_DIRS
        | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS;

    unsafe extern "C" {
        #[link_name = "exit"]
        fn crt_exit(code: i32) -> !;
        #[link_name = "abort"]
        fn crt_abort() -> !;
    }

    // SAFETY (every function): forwarding the title's own arguments to the
    // host API of the same name.

    pub(super) fn get_module_handle_w(name: *const u16) -> *mut c_void {
        // SAFETY: see above.
        unsafe { GetModuleHandleW(name) }
    }

    pub(super) fn get_system_module_handle(dll: &str) -> *mut c_void {
        if !crate::host::is_bare_dll_name(dll) {
            set_last_error(super::ERROR_MOD_NOT_FOUND);
            return std::ptr::null_mut();
        }
        let wide: Vec<u16> = dll.encode_utf16().chain([0]).collect();
        // SAFETY: NUL-terminated bare DLL name.
        unsafe { GetModuleHandleW(wide.as_ptr()) }
    }

    pub(super) fn get_module_handle_ex_w(flags: u32, name: *const u16, out: *mut *mut c_void) -> i32 {
        // SAFETY: see above.
        unsafe { GetModuleHandleExW(flags, name, out.cast()) }
    }

    pub(super) fn get_module_handle_ex_a(flags: u32, name: *const u8, out: *mut *mut c_void) -> i32 {
        // SAFETY: see above.
        unsafe { GetModuleHandleExA(flags, name, out.cast()) }
    }

    pub(super) fn get_module_file_name_w(module: *mut c_void, out: *mut u16, size: u32) -> u32 {
        // SAFETY: see above.
        unsafe { GetModuleFileNameW(module, out, size) }
    }

    pub(super) fn load_library_ex_w(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void {
        // SAFETY: the caller's path, NUL-terminated.
        unsafe { windows_sys::Win32::System::LibraryLoader::LoadLibraryExW(name, file, flags) }
    }

    pub(super) fn get_module_file_name_a(module: *mut c_void, out: *mut u8, size: u32) -> u32 {
        // SAFETY: see above.
        unsafe { GetModuleFileNameA(module, out, size) }
    }

    pub(super) fn set_last_error(code: u32) {
        // SAFETY: see above.
        unsafe { SetLastError(code) }
    }

    pub(super) fn load_null_library(file: *mut c_void, flags: u32) -> *mut c_void {
        // SAFETY: forwarding a null library name preserves the host's error code.
        unsafe { LoadLibraryExW(std::ptr::null(), file, flags) }
    }

    pub(super) fn load_system_library(dll: &str, file: *mut c_void, flags: u32) -> *mut c_void {
        if !crate::host::is_bare_dll_name(dll) {
            set_last_error(super::ERROR_MOD_NOT_FOUND);
            return std::ptr::null_mut();
        }
        let wide: Vec<u16> = dll.encode_utf16().chain([0]).collect();
        let flags = (flags & !UNSAFE_SEARCH_FLAGS) | LOAD_LIBRARY_SEARCH_SYSTEM32;
        // SAFETY: NUL-terminated bare DLL name; System32 only, never the current folder or PATH.
        unsafe { LoadLibraryExW(wide.as_ptr(), file, flags) }
    }

    pub(super) fn get_proc_address(module: *mut c_void, name: *const u8) -> *mut c_void {
        // SAFETY: see above.
        unsafe { GetProcAddress(module, name) }.map_or(std::ptr::null_mut(), |f| f as *mut c_void)
    }

    pub(super) fn free_library(module: *mut c_void) -> i32 {
        // SAFETY: see above.
        unsafe { FreeLibrary(module) }
    }

    pub(super) fn disable_thread_library_calls(module: *mut c_void) -> i32 {
        match victory_loader::disable_thread_calls(module as usize) {
            Some(done) => i32::from(done),
            // SAFETY: see above.
            None => unsafe { DisableThreadLibraryCalls(module) },
        }
    }

    pub(super) fn exit(code: i32) -> ! {
        // SAFETY: see above.
        unsafe { crt_exit(code) }
    }

    pub(super) fn exit_process(code: u32) -> ! {
        // SAFETY: see above; ends this process.
        unsafe { ExitProcess(code) }
    }

    pub(super) fn abort() -> ! {
        // SAFETY: see above.
        unsafe { crt_abort() }
    }

    pub(super) fn terminate_process(process: *mut c_void, code: u32) -> i32 {
        // SAFETY: see above.
        unsafe { TerminateProcess(process, code) }
    }

    pub(super) fn set_unhandled_exception_filter(filter: extern "system" fn(*const c_void) -> i32) {
        // SAFETY: our filter takes the exception pointers as an opaque pointer.
        unsafe {
            windows_sys::Win32::System::Diagnostics::Debug::SetUnhandledExceptionFilter(
                std::mem::transmute::<
                    extern "system" fn(*const c_void) -> i32,
                    windows_sys::Win32::System::Diagnostics::Debug::LPTOP_LEVEL_EXCEPTION_FILTER,
                >(filter),
            )
        };
    }

    pub(super) fn report_unhandled(info: *const c_void) {
        // SAFETY: the system's exception pointers, passed to the filter.
        unsafe { victory_loader::report_unhandled(info.cast()) };
    }

    pub(super) fn note_title_output(line: &str) {
        victory_loader::note_title_output(line);
    }

    /// A NUL-terminated wide string in the ANSI code page (`CP_ACP`), up to
    /// its first NUL.
    pub(super) fn ansi(wide: &[u16]) -> std::ffi::CString {
        use windows_sys::Win32::Globalization::{CP_ACP, WideCharToMultiByte};
        let (null, no_default) = (std::ptr::null(), std::ptr::null_mut());
        // SAFETY: `wide` is NUL-terminated (-1 reads up to the NUL); the
        // first call only sizes, the second writes at most `len` bytes.
        let bytes = unsafe {
            let size_only = std::ptr::null_mut();
            let len =
                WideCharToMultiByte(CP_ACP, 0, wide.as_ptr(), -1, size_only, 0, null, no_default);
            let mut bytes = vec![0u8; len.max(1) as usize];
            let len = WideCharToMultiByte(
                CP_ACP,
                0,
                wide.as_ptr(),
                -1,
                bytes.as_mut_ptr(),
                bytes.len() as i32,
                null,
                no_default,
            );
            bytes.truncate(len.max(1) as usize - 1);
            bytes
        };
        std::ffi::CString::new(bytes).unwrap_or_default()
    }

    /// Our caller's callers, as `module+rva`.
    pub(super) fn callers() -> String {
        let mut frames = [std::ptr::null_mut(); 12];
        // SAFETY: fills at most `frames.len()` return addresses.
        let n = unsafe {
            RtlCaptureStackBackTrace(
                2,
                frames.len() as u32,
                frames.as_mut_ptr(),
                std::ptr::null_mut(),
            )
        };
        let names: Vec<_> = frames[..usize::from(n)]
            .iter()
            .map(|&f| victory_loader::locate(f as usize))
            .collect();
        names.join(" < ")
    }
}

#[cfg(not(windows))]
mod host {
    use std::ffi::c_void;

    pub(super) fn get_module_handle_w(_: *const u16) -> *mut c_void {
        std::ptr::null_mut()
    }

    pub(super) fn get_module_handle_ex_w(_: u32, _: *const u16, _: *mut *mut c_void) -> i32 {
        0
    }

    pub(super) fn get_module_handle_ex_a(_: u32, _: *const u8, _: *mut *mut c_void) -> i32 {
        0
    }

    pub(super) fn get_system_module_handle(_: &str) -> *mut c_void {
        std::ptr::null_mut()
    }

    pub(super) fn get_module_file_name_w(_: *mut c_void, _: *mut u16, _: u32) -> u32 {
        0
    }

    pub(super) fn load_library_ex_w(_: *const u16, _: *mut c_void, _: u32) -> *mut c_void {
        std::ptr::null_mut()
    }

    pub(super) fn get_module_file_name_a(_: *mut c_void, _: *mut u8, _: u32) -> u32 {
        0
    }

    pub(super) fn set_last_error(_: u32) {}

    pub(super) fn load_null_library(_: *mut c_void, _: u32) -> *mut c_void {
        std::ptr::null_mut()
    }

    pub(super) fn load_system_library(_: &str, _: *mut c_void, _: u32) -> *mut c_void {
        std::ptr::null_mut()
    }

    pub(super) fn get_proc_address(_: *mut c_void, _: *const u8) -> *mut c_void {
        std::ptr::null_mut()
    }

    pub(super) fn free_library(_: *mut c_void) -> i32 {
        0
    }

    pub(super) fn disable_thread_library_calls(_: *mut c_void) -> i32 {
        0
    }

    pub(super) fn exit(code: i32) -> ! {
        std::process::exit(code)
    }

    pub(super) fn exit_process(code: u32) -> ! {
        std::process::exit(code as i32)
    }

    pub(super) fn abort() -> ! {
        std::process::abort()
    }

    pub(super) fn terminate_process(_: *mut c_void, code: u32) -> i32 {
        std::process::exit(code as i32)
    }

    pub(super) fn set_unhandled_exception_filter(_: extern "system" fn(*const c_void) -> i32) {}

    pub(super) fn report_unhandled(_: *const c_void) {}

    pub(super) fn note_title_output(_: &str) {}

    /// UTF-8, up to the first NUL.
    pub(super) fn ansi(wide: &[u16]) -> std::ffi::CString {
        let len = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
        std::ffi::CString::new(String::from_utf16_lossy(&wide[..len])).unwrap_or_default()
    }

    pub(super) fn callers() -> String {
        String::new()
    }
}

#[cfg(test)]
#[path = "../../tests/unit/modules/kernel.rs"]
mod tests;
