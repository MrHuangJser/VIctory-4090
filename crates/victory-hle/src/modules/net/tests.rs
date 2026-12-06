use super::*;
use victory_pe::ImportSymbol;

fn v4(ip: [u8; 4], port: u16) -> [u8; 16] {
    let mut a = [0u8; 16];
    a[..2].copy_from_slice(&AF_INET.to_le_bytes());
    a[2..4].copy_from_slice(&port.to_be_bytes());
    a[4..8].copy_from_slice(&ip);
    a
}

// TEST-NET-1 (192.0.2.0/24): never routed, and never tried here.
const AWAY: [u8; 4] = [192, 0, 2, 1];
const HOME: [u8; 4] = [127, 0, 0, 1];

#[test]
fn blocked_name_lookups_clear_the_result() {
    let ansi = c"blocked.invalid".as_ptr();
    let wide: Vec<u16> = "blocked.invalid\0".encode_utf16().collect();
    let wide = wide.as_ptr();
    let null = std::ptr::null();
    let null_mut = std::ptr::null_mut();
    let check = |lookup: &dyn Fn(*mut *mut c_void) -> i32| {
        let mut result = std::ptr::dangling_mut::<c_void>();
        assert_eq!(lookup(&mut result), WSAHOST_NOT_FOUND);
        assert!(result.is_null());
        assert_eq!(lookup(std::ptr::null_mut()), WSAHOST_NOT_FOUND);
    };
    check(&|result| getaddrinfo(ansi, std::ptr::null(), null, result));
    check(&|result| GetAddrInfoW(wide, std::ptr::null(), null, result));
    check(&|result| {
        GetAddrInfoExA(
            ansi,
            std::ptr::null(),
            0,
            null,
            null,
            result,
            null,
            null_mut,
            null,
            std::ptr::null_mut(),
        )
    });
    check(&|result| {
        GetAddrInfoExW(
            wide,
            std::ptr::null(),
            0,
            null,
            null,
            result,
            null,
            null_mut,
            null,
            std::ptr::null_mut(),
        )
    });
}

/// `[::]` becomes `[::1]`, or on a dual-stack socket the IPv4 loopback,
/// which 127.0.0.1 then reaches.
#[test]
fn ipv6_binds_to_all_become_the_loopback_they_can_hear() {
    let _winsock = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let socket = host!("ws2_32.dll", "socket": extern "system" fn(i32, i32, i32) -> Socket);
    let close = host!("ws2_32.dll", "closesocket": extern "system" fn(Socket) -> i32);
    let set = host!("ws2_32.dll", "setsockopt": extern "system" fn(Socket, i32, i32, *const u8, i32) -> i32);
    let name = host!("ws2_32.dll", "getsockname": extern "system" fn(Socket, *mut u8, *mut i32) -> i32);
    let listen = host!("ws2_32.dll", "listen": extern "system" fn(Socket, i32) -> i32);
    let any = {
        let mut a = [0u8; 28];
        a[0] = 23; // AF_INET6
        a
    };
    let bound = |dual: bool| {
        let s = socket(23, 1, 6);
        assert_ne!(s, INVALID_SOCKET);
        let only = u32::from(!dual);
        assert_eq!(set(s, 41, 27, (&raw const only).cast(), 4), 0);
        assert_eq!(bind(s, any.as_ptr(), 28), 0);
        let (mut a, mut len) = ([0u8; 28], 28);
        assert_eq!(name(s, a.as_mut_ptr(), &mut len), 0);
        (s, a)
    };
    let (s, a) = bound(false);
    assert_eq!(&a[8..24], &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1], "[::1]");
    close(s);
    let (s, a) = bound(true);
    assert_eq!(&a[8..24], &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 127, 0, 0, 1]);
    assert_eq!(listen(s, 1), 0);
    let port = u16::from_be_bytes([a[2], a[3]]);
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_ok(), "IPv4 loopback reaches it");
    close(s);
}

fn v6(ip: [u8; 16], port: u16) -> [u8; 28] {
    let mut a = [0u8; 28];
    a[..2].copy_from_slice(&AF_INET6.to_le_bytes());
    a[2..4].copy_from_slice(&port.to_be_bytes());
    a[8..24].copy_from_slice(&ip);
    a
}

/// `::ffff:a.b.c.d`.
fn mapped(ip: [u8; 4]) -> [u8; 16] {
    let mut a = [0u8; 16];
    a[10..12].copy_from_slice(&[0xff, 0xff]);
    a[12..].copy_from_slice(&ip);
    a
}

fn w(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// The edges of the boundary: IPv4-mapped IPv6 addresses count as the
/// IPv4 address they carry; other families and addresses too short for
/// their family are off the machine; a send without an address goes to
/// the connected peer; connecting by name takes loopback names and
/// literals only; lookups and WinHTTP refuse other names. Nothing here
/// leaves the machine: blocked calls stop before the host's.
#[test]
fn the_boundary_holds_at_its_edges() {
    // Also starts Winsock for the raw calls below.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let socket = host!("ws2_32.dll", "socket": extern "system" fn(i32, i32, i32) -> Socket);
    let close = host!("ws2_32.dll", "closesocket": extern "system" fn(Socket) -> i32);
    let last_error = host!("ws2_32.dll", "WSAGetLastError": extern "system" fn() -> i32);
    let set = host!("ws2_32.dll", "setsockopt": extern "system" fn(Socket, i32, i32, *const u8, i32) -> i32);
    let dual_stack = |kind: i32, protocol: i32| {
        let s = socket(23, kind, protocol);
        assert_ne!(s, INVALID_SOCKET);
        let only = 0u32;
        assert_eq!(set(s, 41, 27, (&raw const only).cast(), 4), 0);
        s
    };
    let refused = |result: i32| result == SOCKET_ERROR && last_error() == WSAENETUNREACH;

    // IPv4-mapped IPv6: the IPv4 address decides.
    let s = dual_stack(1, 6);
    assert!(refused(connect(
        s,
        v6(mapped([8, 8, 8, 8]), 53).as_ptr(),
        28
    )));
    assert!(refused(connect(s, v6(mapped(AWAY), 80).as_ptr(), 28)));
    assert_eq!(connect(s, v6(mapped(HOME), port).as_ptr(), 28), 0);
    listener.accept().unwrap();
    close(s);
    let u = dual_stack(2, 17);
    let send = |to: &[u8]| sendto(u, b"x".as_ptr(), 1, 0, to.as_ptr(), to.len() as i32);
    assert!(refused(send(&v6(mapped([8, 8, 8, 8]), 53))));
    assert_eq!(send(&v6(mapped(HOME), port)), 1);
    close(u);

    // Other families, and addresses too short for theirs.
    let s = socket(2, 1, 6);
    let mut unix = [0u8; 110];
    unix[0] = 1; // AF_UNIX
    assert!(refused(connect(s, unix.as_ptr(), 110)));
    let mut unknown = v4(HOME, port);
    unknown[0] = 99;
    assert!(refused(connect(s, unknown.as_ptr(), 16)));
    assert!(refused(connect(s, v4(HOME, port).as_ptr(), 8)));
    assert!(refused(connect(s, v6([0; 16], port).as_ptr(), 24)));
    assert!(refused(connect(s, v4(HOME, port).as_ptr(), 3)));
    assert!(refused(connect(s, v4(HOME, port).as_ptr(), -1)));
    assert!(refused(connect(s, std::ptr::null(), 16)));
    close(s);
    let u = socket(2, 2, 17);
    let send = |to: &[u8], len: i32| sendto(u, b"x".as_ptr(), 1, 0, to.as_ptr(), len);
    assert!(refused(send(&unix, 110)));
    assert!(refused(send(&v4(HOME, port), 8)));
    // No address: to the peer `connect` vetted.
    assert_eq!(connect(u, v4(HOME, port).as_ptr(), 16), 0);
    assert_eq!(sendto(u, b"x".as_ptr(), 1, 0, std::ptr::null(), 0), 1);
    close(u);

    // Connecting by name: loopback names and literals pass the guard,
    // bracketed IPv6 too; other literals are unreachable, names unknown.
    for name in [
        "localhost",
        "LocalHost",
        "127.0.0.1",
        "127.1.2.3",
        "::1",
        "[::1]",
    ] {
        assert!(reachable_name(Some(name.into())), "{name}");
    }
    assert!(reachable_name(None), "the host rejects a null name");
    for (name, error) in [
        ("example.com", WSAHOST_NOT_FOUND),
        ("localhost.example.com", WSAHOST_NOT_FOUND),
        ("192.0.2.1", WSAENETUNREACH),
        ("::ffff:8.8.8.8", WSAENETUNREACH),
    ] {
        let s = dual_stack(1, 6);
        let null = std::ptr::null_mut();
        let (node, service) = (w(name), w("80"));
        let given = WSAConnectByNameW(
            s,
            node.as_ptr(),
            service.as_ptr(),
            null,
            null.cast(),
            null,
            null.cast(),
            null.cast(),
            null.cast(),
        );
        assert_eq!((given, last_error()), (0, error), "{name}");
        close(s);
    }
    // A loopback literal reaches the listener through the host.
    let s = dual_stack(1, 6);
    let null = std::ptr::null_mut();
    let (node, service) = (w("127.0.0.1"), w(&port.to_string()));
    let given = WSAConnectByNameW(
        s,
        node.as_ptr(),
        service.as_ptr(),
        null,
        null.cast(),
        null,
        null.cast(),
        null.cast(),
        null.cast(),
    );
    assert_eq!(given, 1, "error {}", last_error());
    listener.accept().unwrap();
    close(s);

    // Forward lookups of other names fail before the host's.
    let mut result = std::ptr::null_mut();
    for name in [c"example.com", c"localhost.example.com", c"[::1]"] {
        let given = getaddrinfo(
            name.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            &mut result,
        );
        assert_eq!((given, result), (WSAHOST_NOT_FOUND, std::ptr::null_mut()));
    }

    // WinHTTP: no handle for a host that is not loopback.
    let session = WinHttpOpen(
        w("victory-test").as_ptr(),
        0,
        std::ptr::null(),
        std::ptr::null(),
        0,
    );
    assert!(!session.is_null());
    for server in ["example.com", "192.0.2.1", "[::ffff:8.8.8.8]", "8.8.8.8"] {
        assert!(
            WinHttpConnect(session, w(server).as_ptr(), 443, 0).is_null(),
            "{server}"
        );
        // SAFETY: no arguments.
        let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        assert_eq!(error, ERROR_WINHTTP_CANNOT_CONNECT, "{server}");
    }
    let close_handle =
        host!("winhttp.dll", "WinHttpCloseHandle": extern "system" fn(Handle) -> i32);
    // A connection handle sends nothing until a request does.
    for server in ["localhost", "127.0.0.1", "[::1]"] {
        let connection = WinHttpConnect(session, w(server).as_ptr(), port, 0);
        assert!(!connection.is_null(), "{server}");
        close_handle(connection);
    }
    close_handle(session);
}

#[test]
fn only_loopback_is_reachable() {
    // Also starts Winsock for the raw calls below.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let socket = host!("ws2_32.dll", "socket": extern "system" fn(i32, i32, i32) -> Socket);
    let close = host!("ws2_32.dll", "closesocket": extern "system" fn(Socket) -> i32);
    let last_error = host!("ws2_32.dll", "WSAGetLastError": extern "system" fn() -> i32);
    let null = std::ptr::null_mut::<c_void>();

    // Connects.
    let s = socket(2, 1, 6);
    assert_ne!(s, INVALID_SOCKET);
    assert_eq!(connect(s, v4(AWAY, 80).as_ptr(), 16), SOCKET_ERROR);
    assert_eq!(last_error(), WSAENETUNREACH);
    let n = null.cast();
    assert_eq!(
        WSAConnectByNameA(
            s,
            c"example.com".as_ptr(),
            c"80".as_ptr(),
            n,
            null,
            n,
            null,
            null,
            null
        ),
        0
    );
    assert_eq!(last_error(), WSAHOST_NOT_FOUND);
    assert_eq!(connect(s, v4(HOME, port).as_ptr(), 16), 0);
    listener.accept().unwrap();
    // A stream socket sends to its vetted peer whatever `to` says.
    assert_eq!(sendto(s, b"x".as_ptr(), 1, 0, v4(AWAY, 9).as_ptr(), 16), 1);
    close(s);

    // `ConnectEx` from `WSAIoctl` is the vetted one.
    let s = socket(2, 1, 6);
    let mut f = 0usize;
    let mut size = 0u32;
    let guid = WSAID_CONNECTEX;
    let got = WSAIoctl(
        s,
        SIO_GET_EXTENSION_FUNCTION_POINTER,
        (&raw const guid).cast(),
        16,
        (&raw mut f).cast(),
        8,
        &mut size,
        null,
        null,
    );
    assert_eq!((got, f), (0, connect_ex as *const () as usize));
    assert_eq!(
        connect_ex(s, v4(AWAY, 80).as_ptr(), 16, null, 0, n, null),
        0
    );
    assert_eq!(last_error(), WSAENETUNREACH);
    close(s);

    // Datagram sends.
    let u = socket(2, 2, 17);
    assert_eq!(
        sendto(u, b"x".as_ptr(), 1, 0, v4(AWAY, 9).as_ptr(), 16),
        SOCKET_ERROR
    );
    assert_eq!(last_error(), WSAENETUNREACH);
    assert_eq!(
        sendto(u, b"x".as_ptr(), 1, 0, v4(HOME, port).as_ptr(), 16),
        1
    );
    close(u);

    // Forward and reverse lookups.
    let mut result = null;
    assert_eq!(
        getaddrinfo(
            c"example.com".as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            &mut result
        ),
        WSAHOST_NOT_FOUND
    );
    let name: Vec<u16> = "example.com\0".encode_utf16().collect();
    assert_eq!(
        GetAddrInfoW(
            name.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            &mut result
        ),
        WSAHOST_NOT_FOUND
    );
    let mut text = [0 as c_char; 64];
    let away = v4(AWAY, 80);
    assert_eq!(
        getnameinfo(
            away.as_ptr(),
            16,
            text.as_mut_ptr(),
            64,
            std::ptr::null_mut(),
            0,
            0
        ),
        0
    );
    // SAFETY: NUL-terminated by `getnameinfo`.
    let numeric = unsafe { CStr::from_ptr(text.as_ptr()) };
    assert_eq!(numeric.to_str(), Ok("192.0.2.1"));
    assert_eq!(
        getnameinfo(
            away.as_ptr(),
            16,
            text.as_mut_ptr(),
            64,
            std::ptr::null_mut(),
            0,
            NI_NAMEREQD
        ),
        WSAHOST_NOT_FOUND
    );
    assert!(gethostbyaddr(AWAY.as_ptr().cast(), 4, 2).is_null());

    // WinHTTP.
    assert!(WinHttpConnect(null, name.as_ptr(), 443, 0).is_null());
    // SAFETY: no arguments.
    let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
    assert_eq!(error, ERROR_WINHTTP_CANNOT_CONNECT);
    assert_eq!(
        WinHttpGetProxyForUrlEx(null, name.as_ptr(), std::ptr::null(), 0),
        ERROR_WINHTTP_AUTODETECTION_FAILED
    );

    // The ordinals we override name the functions they stand for.
    let m = module();
    for e in m.exports.iter().filter(|e| e.name.starts_with('#')) {
        let named = m
            .exports
            .iter()
            .find(|n| n.address == e.address && !n.name.starts_with('#'))
            .unwrap();
        let by_ordinal = ImportSymbol::Ordinal(e.name[1..].parse().unwrap());
        assert_eq!(
            crate::HostPolicy::default().resolve("ws2_32.dll", &by_ordinal),
            crate::host::function("ws2_32.dll", named.name),
            "{} is not {}",
            e.name,
            named.name
        );
    }
    // Every override names a real export of its DLL. Some exports only
    // exist on newer Windows (WinHttpGetProxySettingsEx is absent from
    // Windows 10's winhttp.dll); the HLE supplies those itself, so skip
    // them only when the host really lacks them.
    const NEWER_WINDOWS_ONLY: &[&str] = &["WinHttpGetProxySettingsEx"];
    for e in m.exports.iter().filter(|e| !e.name.starts_with('#')) {
        let dll = if e.name.starts_with("WinHttp") {
            "winhttp.dll"
        } else {
            "ws2_32.dll"
        };
        let present = crate::host::function(dll, e.name).is_some();
        if !present && NEWER_WINDOWS_ONLY.contains(&e.name) {
            continue;
        }
        assert!(present, "{dll} lacks {}", e.name);
    }
}
