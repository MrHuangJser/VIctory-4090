//! Media Foundation is the host's (`mfplat.dll` and `mfreadwrite.dll` pass
//! through), except for the calls that take a path or URL. The host's
//! would fetch `http`, `rtsp` and other URLs over the network, past
//! `modules::net`, and cannot open a path on one of our virtual drives,
//! which are not host drives. Titles get a source resolver proxy, and
//! wrappers for the source reader and sink writer made from a URL, that
//! open local files only, with paths on a virtual drive rewritten to their
//! host folder; everything else goes to the host as it is. `MFCreateFile`
//! and `MFBeginCreateFile` take a file path (not a URL) and only have it
//! rewritten, as `modules::files` does for the title's own file calls.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use super::files;
use super::xasync::E_NOTIMPL;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;
const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
/// What Media Foundation answers for a URL scheme it has no handler for.
const UNSUPPORTED_SCHEME: HRESULT = 0xC00D_36C3_u32 as i32;

const IID_IUNKNOWN: [u8; 16] = guid(0x0000_0000, 0x0000, 0x0000, [0xC0, 0, 0, 0, 0, 0, 0, 0x46]);
const IID_RESOLVER: [u8; 16] = guid(
    0xFBE5_A32D,
    0xA497,
    0x4B61,
    [0xBB, 0x85, 0x97, 0xB1, 0xA8, 0x48, 0xA6, 0xE3],
);

const fn guid(a: u32, b: u16, c: u16, d: [u8; 8]) -> [u8; 16] {
    let (a, b, c) = (a.to_le_bytes(), b.to_le_bytes(), c.to_le_bytes());
    [
        a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d[0], d[1], d[2], d[3], d[4], d[5], d[6],
        d[7],
    ]
}

// The URL rule.

/// Where a resolver may read `url` from: `Ok` with the NUL-terminated
/// string to hand to the host, or `Err((scheme, host))` for anything that
/// is not a local file.
fn local(url: &[u16]) -> Result<Vec<u16>, (String, String)> {
    let text = String::from_utf16_lossy(url);
    let drive = |s: &str| {
        let b = s.as_bytes();
        b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
    };
    let host_of = |rest: &str| rest.split(['/', '\\']).next().unwrap_or("").to_string();
    // Two leading separators, of either kind: to the host, a share.
    let share = |s: &str| {
        let b = s.as_bytes();
        b.len() >= 2 && b[..2].iter().all(|c| b"/\\".contains(c))
    };
    let path = if let Some(rest) = text.strip_prefix(r"\\?\") {
        if !drive(rest) {
            return Err(("unc".into(), host_of(rest.trim_start_matches("UNC\\"))));
        }
        text.clone()
    } else if let Some(rest) = text.strip_prefix(r"\??\") {
        // The same prefix as the object manager spells it; the host's file
        // calls take it too.
        if !drive(rest) {
            return Err(("unc".into(), host_of(rest.trim_start_matches("UNC\\"))));
        }
        return Ok(with_nul(url));
    } else if share(&text) {
        return Err(("unc".into(), host_of(&text[2..])));
    } else if drive(&text) {
        text.clone()
    } else if let Some((scheme, rest)) = text.split_once(':').filter(|(s, _)| {
        s.len() > 1
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"+-.".contains(&c))
    }) {
        let scheme = scheme.to_ascii_lowercase();
        let authority = rest.strip_prefix("//");
        if scheme != "file" {
            return Err((scheme, authority.map(host_of).unwrap_or_default()));
        }
        let (path, this_machine) = match authority {
            Some(rest) => {
                let host = host_of(rest);
                if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
                    return Err((scheme, host));
                }
                (&rest[host.len()..], !host.is_empty())
            }
            None => (rest, false),
        };
        let whole = percent_decode(path);
        let path = percent_decode(path.trim_start_matches(['/', '\\'])).replace('/', "\\");
        if !drive(&path) {
            // With no host named, a path that starts with two separators
            // names one: `file:////server/share` is `\\server\share`.
            if !this_machine && share(&whole) {
                return Err((scheme, host_of(whole.trim_start_matches(['/', '\\']))));
            }
            // A local file without a drive: the host resolves it as is.
            return Ok(with_nul(url));
        }
        path
    } else {
        // A relative path.
        return Ok(with_nul(url));
    };
    let wide: Vec<u16> = path.encode_utf16().collect();
    Ok(files::translate(&wide).unwrap_or_else(|| with_nul(&wide)))
}

fn with_nul(s: &[u16]) -> Vec<u16> {
    s.iter().copied().chain([0]).collect()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        // `from_str_radix` accepts a leading sign, so `%+1` would decode as
        // a control byte. A percent escape is exactly two hex digits.
        let hex = b
            .get(i + 1..i + 3)
            .filter(|h| h.iter().all(|c| c.is_ascii_hexdigit()))
            .and_then(|h| std::str::from_utf8(h).ok());
        match (b[i], hex.and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(v)) => {
                out.push(v);
                i += 3;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The title's NUL-terminated wide string, without its NUL.
fn units<'a>(s: *const u16) -> &'a [u16] {
    // SAFETY: a non-null, NUL-terminated wide string from the title.
    let len = (0..).take_while(|&i| unsafe { s.add(i).read() } != 0).count();
    // SAFETY: as above, `len` characters before the NUL.
    unsafe { std::slice::from_raw_parts(s, len) }
}

/// The URL to give the host, or the refusal (logged once per scheme and
/// host).
fn checked(url: *const u16) -> Result<Vec<u16>, HRESULT> {
    if url.is_null() {
        return Err(E_POINTER);
    }
    local(units(url)).map_err(|(scheme, host)| {
        static REFUSED: Mutex<Option<HashSet<(String, String)>>> = Mutex::new(None);
        let mut refused = REFUSED.lock().unwrap_or_else(|e| e.into_inner());
        if refused
            .get_or_insert_with(HashSet::new)
            .insert((scheme.clone(), host.clone()))
        {
            tracing::warn!(
                scheme,
                host,
                "media: refused a URL that is not a local file"
            );
        }
        UNSUPPORTED_SCHEME
    })
}

/// A rewritten string the host may still read after the call that took it
/// returns (an asynchronous call's path or URL), kept for the process's
/// life. Each distinct string is kept once.
fn kept(s: Vec<u16>) -> *const u16 {
    static KEPT: Mutex<Option<HashSet<Box<[u16]>>>> = Mutex::new(None);
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    let kept = kept.get_or_insert_with(HashSet::new);
    if let Some(s) = kept.get(&s[..]) {
        return s.as_ptr();
    }
    let s = s.into_boxed_slice();
    // A boxed slice's characters stay where they are when the set grows.
    let ptr = s.as_ptr();
    kept.insert(s);
    ptr
}

/// The host path for a title's file path: rewritten when it is on a
/// virtual drive, else `None` (the title's own string is used).
fn file_path(path: *const u16) -> Option<Vec<u16>> {
    if path.is_null() {
        return None;
    }
    files::translate(units(path))
}

/// What a wrapper answers when the host lacks the function it forwards to
/// (Windows N editions without the Media Feature Pack).
const PROC_NOT_FOUND: HRESULT = 0x8007_007F_u32 as i32;

/// The host's own function, or a `PROC_NOT_FOUND` return from the caller.
macro_rules! host_or_return {
    ($dll:literal, $name:literal: $ty:ty) => {{
        static ADDRESS: OnceLock<Option<usize>> = OnceLock::new();
        match *ADDRESS.get_or_init(|| crate::host::function($dll, $name)) {
            // SAFETY: the host exports this function with this signature.
            Some(address) => unsafe { std::mem::transmute::<usize, $ty>(address) },
            None => return PROC_NOT_FOUND,
        }
    }};
}

/// Clears a title's out parameter, as a refusing call must.
fn clear(out: *mut Unknown) {
    if !out.is_null() {
        // SAFETY: the title's out parameter.
        unsafe { out.write(std::ptr::null_mut()) };
    }
}

// The proxy resolver.

/// The host's resolver, called through its method table.
#[repr(C)]
struct Host {
    vtable: *const usize,
}

impl Host {
    /// Method `n` of the host object, typed by the caller.
    unsafe fn method<F: Copy>(this: *mut Host, n: usize) -> F {
        // SAFETY: the caller names the slot's real signature; `this` is the
        // host's live resolver.
        unsafe { std::mem::transmute_copy(&*(*this).vtable.add(n)) }
    }
}

#[repr(C)]
pub struct Resolver {
    vtable: &'static Methods,
    host: *mut Host,
    refs: AtomicU32,
}

type Unknown = *mut c_void;

/// Past the methods we know: a newer title's.
extern "system" fn beyond<const SLOT: usize>(_: *mut Resolver) -> HRESULT {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "source resolver method not implemented"
    );
    E_NOTIMPL
}

#[repr(C)]
struct Methods {
    query_interface:
        extern "system" fn(*mut Resolver, *const [u8; 16], *mut *mut c_void) -> HRESULT,
    add_ref: extern "system" fn(*mut Resolver) -> u32,
    release: extern "system" fn(*mut Resolver) -> u32,
    create_from_url: extern "system" fn(
        *mut Resolver,
        *const u16,
        u32,
        Unknown,
        *mut u32,
        *mut Unknown,
    ) -> HRESULT,
    create_from_stream: extern "system" fn(
        *mut Resolver,
        Unknown,
        *const u16,
        u32,
        Unknown,
        *mut u32,
        *mut Unknown,
    ) -> HRESULT,
    begin_from_url: extern "system" fn(
        *mut Resolver,
        *const u16,
        u32,
        Unknown,
        *mut Unknown,
        Unknown,
        Unknown,
    ) -> HRESULT,
    end_from_url: extern "system" fn(*mut Resolver, Unknown, *mut u32, *mut Unknown) -> HRESULT,
    begin_from_stream: extern "system" fn(
        *mut Resolver,
        Unknown,
        *const u16,
        u32,
        Unknown,
        *mut Unknown,
        Unknown,
        Unknown,
    ) -> HRESULT,
    end_from_stream: extern "system" fn(*mut Resolver, Unknown, *mut u32, *mut Unknown) -> HRESULT,
    cancel: extern "system" fn(*mut Resolver, Unknown) -> HRESULT,
    /// So that a method a newer title adds logs instead of jumping into
    /// whatever follows the table.
    spare: [extern "system" fn(*mut Resolver) -> HRESULT; 8],
}

static METHODS: Methods = Methods {
    query_interface,
    add_ref,
    release,
    create_from_url,
    create_from_stream,
    begin_from_url,
    end_from_url,
    begin_from_stream,
    end_from_stream,
    cancel,
    spare: [
        beyond::<0x50>,
        beyond::<0x58>,
        beyond::<0x60>,
        beyond::<0x68>,
        beyond::<0x70>,
        beyond::<0x78>,
        beyond::<0x80>,
        beyond::<0x88>,
    ],
};

fn host(this: *mut Resolver) -> *mut Host {
    // SAFETY: title code calls methods on a proxy we made, alive until its
    // last release.
    unsafe { (*this).host }
}

/// Only the resolver's own interfaces: anything else could hand out the
/// host object unguarded.
extern "system" fn query_interface(
    this: *mut Resolver,
    iid: *const [u8; 16],
    out: *mut *mut c_void,
) -> HRESULT {
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null.
    let iid = unsafe { *iid };
    let found = iid == IID_IUNKNOWN || iid == IID_RESOLVER;
    // SAFETY: checked non-null.
    unsafe {
        out.write(if found {
            this.cast()
        } else {
            std::ptr::null_mut()
        })
    };
    if !found {
        return E_NOINTERFACE;
    }
    add_ref(this);
    S_OK
}

extern "system" fn add_ref(this: *mut Resolver) -> u32 {
    // SAFETY: as in `host`.
    unsafe { (*this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

extern "system" fn release(this: *mut Resolver) -> u32 {
    // SAFETY: as in `host`.
    let left = unsafe { (*this).refs.fetch_sub(1, Ordering::AcqRel) } - 1;
    if left == 0 {
        // SAFETY: made by `MFCreateSourceResolver`; this was the last
        // reference, to the proxy and to the host object it holds.
        let proxy = unsafe { Box::from_raw(this) };
        // SAFETY: slot 2 is `Release`.
        let release: extern "system" fn(*mut Host) -> u32 = unsafe { Host::method(proxy.host, 2) };
        release(proxy.host);
    }
    left
}

extern "system" fn create_from_url(
    this: *mut Resolver,
    url: *const u16,
    flags: u32,
    props: Unknown,
    kind: *mut u32,
    object: *mut Unknown,
) -> HRESULT {
    let url = match checked(url) {
        Ok(url) => url,
        Err(error) => {
            clear(object);
            return error;
        }
    };
    let host = host(this);
    // SAFETY: slot 3 is `CreateObjectFromURL`.
    let f: extern "system" fn(
        *mut Host,
        *const u16,
        u32,
        Unknown,
        *mut u32,
        *mut Unknown,
    ) -> HRESULT = unsafe { Host::method(host, 3) };
    f(host, url.as_ptr(), flags, props, kind, object)
}

extern "system" fn begin_from_url(
    this: *mut Resolver,
    url: *const u16,
    flags: u32,
    props: Unknown,
    cookie: *mut Unknown,
    callback: Unknown,
    state: Unknown,
) -> HRESULT {
    let url = match checked(url) {
        Ok(url) => kept(url),
        Err(error) => {
            clear(cookie);
            return error;
        }
    };
    let host = host(this);
    // SAFETY: slot 5 is `BeginCreateObjectFromURL`; the URL is kept, so the
    // host may read it while the call runs.
    let f: extern "system" fn(
        *mut Host,
        *const u16,
        u32,
        Unknown,
        *mut Unknown,
        Unknown,
        Unknown,
    ) -> HRESULT = unsafe { Host::method(host, 5) };
    f(host, url, flags, props, cookie, callback, state)
}

extern "system" fn create_from_stream(
    this: *mut Resolver,
    stream: Unknown,
    url: *const u16,
    flags: u32,
    props: Unknown,
    kind: *mut u32,
    object: *mut Unknown,
) -> HRESULT {
    let host = host(this);
    // SAFETY: slot 4 is `CreateObjectFromByteStream`; the URL is only a
    // hint for picking a handler.
    let f: extern "system" fn(
        *mut Host,
        Unknown,
        *const u16,
        u32,
        Unknown,
        *mut u32,
        *mut Unknown,
    ) -> HRESULT = unsafe { Host::method(host, 4) };
    f(host, stream, url, flags, props, kind, object)
}

extern "system" fn end_from_url(
    this: *mut Resolver,
    result: Unknown,
    kind: *mut u32,
    object: *mut Unknown,
) -> HRESULT {
    let host = host(this);
    // SAFETY: slot 6 is `EndCreateObjectFromURL`.
    let f: extern "system" fn(*mut Host, Unknown, *mut u32, *mut Unknown) -> HRESULT =
        unsafe { Host::method(host, 6) };
    f(host, result, kind, object)
}

#[allow(clippy::too_many_arguments)]
extern "system" fn begin_from_stream(
    this: *mut Resolver,
    stream: Unknown,
    url: *const u16,
    flags: u32,
    props: Unknown,
    cookie: *mut Unknown,
    callback: Unknown,
    state: Unknown,
) -> HRESULT {
    let host = host(this);
    // SAFETY: slot 7 is `BeginCreateObjectFromByteStream`.
    let f: extern "system" fn(
        *mut Host,
        Unknown,
        *const u16,
        u32,
        Unknown,
        *mut Unknown,
        Unknown,
        Unknown,
    ) -> HRESULT = unsafe { Host::method(host, 7) };
    f(host, stream, url, flags, props, cookie, callback, state)
}

extern "system" fn end_from_stream(
    this: *mut Resolver,
    result: Unknown,
    kind: *mut u32,
    object: *mut Unknown,
) -> HRESULT {
    let host = host(this);
    // SAFETY: slot 8 is `EndCreateObjectFromByteStream`.
    let f: extern "system" fn(*mut Host, Unknown, *mut u32, *mut Unknown) -> HRESULT =
        unsafe { Host::method(host, 8) };
    f(host, result, kind, object)
}

extern "system" fn cancel(this: *mut Resolver, cookie: Unknown) -> HRESULT {
    let host = host(this);
    // SAFETY: slot 9 is `CancelObjectCreation`.
    let f: extern "system" fn(*mut Host, Unknown) -> HRESULT = unsafe { Host::method(host, 9) };
    f(host, cookie)
}

/// The host's resolver behind our proxy.
pub extern "system" fn MFCreateSourceResolver(out: *mut *mut Resolver) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    static CREATE: OnceLock<Option<usize>> = OnceLock::new();
    let Some(create) =
        *CREATE.get_or_init(|| crate::host::function("mfplat.dll", "MFCreateSourceResolver"))
    else {
        return UNSUPPORTED_SCHEME;
    };
    // SAFETY: the host's `MFCreateSourceResolver(IMFSourceResolver**)`.
    let create: extern "system" fn(*mut *mut Host) -> HRESULT =
        unsafe { std::mem::transmute(create) };
    let mut host = std::ptr::null_mut();
    let hr = create(&mut host);
    if hr < 0 || host.is_null() {
        return hr;
    }
    let proxy = Box::new(Resolver {
        vtable: &METHODS,
        host,
        refs: AtomicU32::new(1),
    });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(proxy)) };
    S_OK
}

// The calls that open a URL or path without a resolver of ours.

/// The host's source reader for a local file. Its own resolver opens the
/// URL, so the URL is checked here.
pub extern "system" fn MFCreateSourceReaderFromURL(
    url: *const u16,
    attributes: Unknown,
    reader: *mut Unknown,
) -> HRESULT {
    let url = match checked(url) {
        Ok(url) => url,
        Err(error) => {
            clear(reader);
            return error;
        }
    };
    let create = host_or_return!("mfreadwrite.dll", "MFCreateSourceReaderFromURL":
        extern "system" fn(*const u16, Unknown, *mut Unknown) -> HRESULT);
    create(url.as_ptr(), attributes, reader)
}

/// The host's sink writer. With a byte stream the URL only hints at the
/// container and nothing is opened from it; without one it names the file
/// written.
pub extern "system" fn MFCreateSinkWriterFromURL(
    url: *const u16,
    stream: Unknown,
    attributes: Unknown,
    writer: *mut Unknown,
) -> HRESULT {
    let create = host_or_return!("mfreadwrite.dll", "MFCreateSinkWriterFromURL":
        extern "system" fn(*const u16, Unknown, Unknown, *mut Unknown) -> HRESULT);
    if !stream.is_null() {
        return create(url, stream, attributes, writer);
    }
    let url = match checked(url) {
        Ok(url) => url,
        Err(error) => {
            clear(writer);
            return error;
        }
    };
    create(url.as_ptr(), stream, attributes, writer)
}

pub extern "system" fn MFCreateFile(
    access: u32,
    open: u32,
    flags: u32,
    path: *const u16,
    stream: *mut Unknown,
) -> HRESULT {
    let create = host_or_return!("mfplat.dll", "MFCreateFile":
        extern "system" fn(u32, u32, u32, *const u16, *mut Unknown) -> HRESULT);
    let host = file_path(path);
    create(
        access,
        open,
        flags,
        host.as_ref().map_or(path, |p| p.as_ptr()),
        stream,
    )
}

/// Asynchronous `MFCreateFile`: the file is opened on a work queue, so a
/// rewritten path is kept. `MFEndCreateFile` and `MFCancelCreateFile` are
/// the host's.
pub extern "system" fn MFBeginCreateFile(
    access: u32,
    open: u32,
    flags: u32,
    path: *const u16,
    callback: Unknown,
    state: Unknown,
    cookie: *mut Unknown,
) -> HRESULT {
    let begin = host_or_return!("mfplat.dll", "MFBeginCreateFile":
        extern "system" fn(u32, u32, u32, *const u16, Unknown, Unknown, *mut Unknown) -> HRESULT);
    let path = file_path(path).map_or(path, kept);
    begin(access, open, flags, path, callback, state, cookie)
}

// The console's own calls for video on the GPU, which the
// host's Media Foundation does not have. Each gives Media Foundation the
// title's D3D12.X device or one of its textures; ours are translated
// objects, and the frames a host decoder makes on the host device would be
// host textures the title cannot use in its own descriptors. Until frames
// can be handed to the title as its own resources, both refuse with the
// error Media Foundation gives for a device it cannot use, so the title
// takes its own way without a GPU decoder (memory buffers, or no video)
// instead of the reporting stub's.

/// `MF_E_UNSUPPORTED_D3D_TYPE`.
const UNSUPPORTED_D3D_TYPE: HRESULT = 0xC00D_6D76_u32 as i32;

/// Says once that the title asked for video on the GPU.
fn no_gpu_video(call: &'static str) {
    static SAID: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if !said.contains(&call) {
        said.push(call);
        tracing::warn!(
            call,
            "media: the title asked for video on the GPU, which is not served (its device and textures are not the host's); refused with MF_E_UNSUPPORTED_D3D_TYPE"
        );
    }
}

pub extern "system" fn MFResetDXGIDeviceManagerX(manager: Unknown, device: Unknown, _token: u32) -> HRESULT {
    if manager.is_null() || device.is_null() {
        return E_POINTER;
    }
    no_gpu_video("MFResetDXGIDeviceManagerX");
    UNSUPPORTED_D3D_TYPE
}

pub extern "system" fn MFCreateDXGISurfaceBufferX(
    iid: *const [u8; 16],
    surface: Unknown,
    _subresource: u32,
    _bottom_up: i32,
    buffer: *mut Unknown,
) -> HRESULT {
    clear(buffer);
    if iid.is_null() || surface.is_null() || buffer.is_null() {
        return E_POINTER;
    }
    no_gpu_video("MFCreateDXGISurfaceBufferX");
    UNSUPPORTED_D3D_TYPE
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "media",
        dlls: &["mfplat.dll"],
        exports: vec![
            hle_export!(MFCreateSourceResolver),
            hle_export!(MFCreateFile),
            hle_export!(MFBeginCreateFile),
            hle_export!(MFResetDXGIDeviceManagerX),
            hle_export!(MFCreateDXGISurfaceBufferX),
        ],
    }
}

/// The source reader and sink writer: `mfreadwrite.dll`.
pub(crate) fn readers() -> HleModule {
    HleModule {
        name: "media readers",
        dlls: &["mfreadwrite.dll"],
        exports: vec![
            hle_export!(MFCreateSourceReaderFromURL),
            hle_export!(MFCreateSinkWriterFromURL),
        ],
    }
}

#[cfg(test)]
#[path = "../../tests/unit/modules/media.rs"]
mod tests;
