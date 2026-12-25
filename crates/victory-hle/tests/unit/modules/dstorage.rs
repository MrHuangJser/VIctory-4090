use std::os::windows::ffi::OsStrExt;
use std::time::{Duration, Instant};

use super::*;
use crate::modules::xgameruntime::method;

fn call<F: Copy>(object: *mut c_void, slot: usize) -> F {
    // SAFETY: every object here starts with the runtime header.
    method(unsafe { &*object.cast::<Object>() }, slot)
}

fn factory() -> *mut c_void {
    let mut factory = std::ptr::null_mut();
    assert_eq!(DStorageGetFactory(&FACTORY, &mut factory), S_OK);
    factory
}

fn open(path: &std::path::Path) -> *mut c_void {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let open: extern "system" fn(*mut c_void, *const u16, *const Guid, Out) -> HRESULT =
        call(factory(), 0x20);
    let mut file = std::ptr::null_mut();
    assert_eq!(
        open(factory(), wide.as_ptr(), std::ptr::null(), &mut file),
        S_OK
    );
    file
}

fn status_array(capacity: u32) -> *mut c_void {
    let create: extern "system" fn(
        *mut c_void,
        u32,
        *const c_char,
        *const Guid,
        Out,
    ) -> HRESULT = call(factory(), 0x28);
    let mut array = std::ptr::null_mut();
    let name = c"test".as_ptr();
    assert_eq!(
        create(factory(), capacity, name, std::ptr::null(), &mut array),
        S_OK
    );
    array
}

fn new_queue(source_type: u64) -> *mut c_void {
    let create: extern "system" fn(*mut c_void, *const QueueDesc, *const Guid, Out) -> HRESULT =
        call(factory(), 0x50);
    let desc = QueueDesc {
        source_type,
        capacity: 0x80,
        priority: 0,
        name: c"test".as_ptr(),
        options: 1,
    };
    let mut queue = std::ptr::null_mut();
    assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
    queue
}

fn request(
    options: u64,
    destination: *mut c_void,
    destination_size: usize,
    source: *const c_void,
    offset: u64,
    source_size: usize,
) -> Request {
    Request {
        options,
        destination,
        page_offset: 0,
        destination_size: destination_size as u32,
        source,
        offset,
        source_size: source_size as u32,
        intermediate_size: 0,
        tag: 0,
        name: std::ptr::null(),
    }
}

fn enqueue(queue: *mut c_void, request: &Request) {
    let f: extern "system" fn(*mut c_void, *const Request) = call(queue, 0x18);
    f(queue, request);
}

fn enqueue_status(queue: *mut c_void, array: *mut c_void, index: u32) {
    let f: extern "system" fn(*mut c_void, *mut c_void, u32) = call(queue, 0x20);
    f(queue, array, index);
}

fn void(object: *mut c_void, slot: usize) {
    let f: extern "system" fn(*mut c_void) = call(object, slot);
    f(object);
}

fn result(array: *mut c_void, index: u32) -> HRESULT {
    let f: extern "system" fn(*mut c_void, u32) -> HRESULT = call(array, 0x20);
    f(array, index)
}

/// Polls as the title does, then returns the entry's result.
fn wait(array: *mut c_void, index: u32) -> HRESULT {
    let done: extern "system" fn(*mut c_void, u32) -> bool = call(array, 0x18);
    let start = Instant::now();
    while !done(array, index) {
        assert!(start.elapsed() < Duration::from_secs(10), "never completed");
        std::thread::sleep(Duration::from_millis(1));
    }
    result(array, index)
}

fn file_with(bytes: &[u8]) -> (tempfile::TempDir, *mut c_void) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.bin");
    std::fs::write(&path, bytes).unwrap();
    let file = open(&path);
    (dir, file)
}

fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 7 + i / 251) as u8).collect()
}

#[test]
fn request_layout_is_the_titles() {
    assert_eq!(size_of::<Request>(), 0x48);
    assert_eq!(std::mem::offset_of!(Request, destination_size), 0x18);
    assert_eq!(std::mem::offset_of!(Request, source), 0x20);
    assert_eq!(std::mem::offset_of!(Request, source_size), 0x30);
    assert_eq!(std::mem::offset_of!(Request, name), 0x40);
    assert_eq!(std::mem::offset_of!(QueueDesc, options), 0x18);
}

fn compress_zlib(plain: &[u8]) -> Vec<u8> {
    let mut buf = vec![0u8; zlib_rs::compress_bound(plain.len())];
    let (packed, rc) =
        zlib_rs::compress_slice(&mut buf, plain, zlib_rs::DeflateConfig::new(6));
    assert_eq!(rc, zlib_rs::ReturnCode::Ok);
    packed.to_vec()
}

#[test]
fn raw_and_zlib_reads_from_a_file() {
    let plain = pattern(300_000);
    let packed = compress_zlib(&plain);
    let mut contents = plain.clone();
    contents.extend_from_slice(&packed);
    let (_dir, file) = file_with(&contents);
    let (queue, array) = (new_queue(0), status_array(1));

    let mut raw = vec![0u8; 1000];
    let mut inflated = vec![0u8; plain.len()];
    let at = |b: &mut Vec<u8>| b.as_mut_ptr().cast();
    enqueue(queue, &request(0, at(&mut raw), 1000, file, 5000, 1000));
    let offset = plain.len() as u64;
    let zlib = request(
        ZLIB,
        at(&mut inflated),
        plain.len(),
        file,
        offset,
        packed.len(),
    );
    enqueue(queue, &zlib);
    enqueue_status(queue, array, 0);
    assert_eq!(result(array, 0), E_PENDING, "pending until done");
    void(queue, 0x30);
    assert_eq!(wait(array, 0), S_OK);
    assert_eq!(raw, plain[5000..6000]);
    assert_eq!(inflated, plain);
    void(queue, 0x40);
}

/// A request names the file it reads, for its failure's warning; one
/// whose bytes are no zlib stream fails as bad data; a memory source
/// names no file.
#[test]
fn a_request_names_the_file_it_reads() {
    let (dir, file) = file_with(b"these bytes are no zlib stream");
    let mut out = vec![0u8; 64];
    let r = request(ZLIB, out.as_mut_ptr().cast(), out.len(), file, 0, 30);
    assert_eq!(source_path(&r), dir.path().join("data.bin").to_string_lossy());
    assert_eq!(execute(&r), Err(INVALID_DATA));
    let source = [0u8; 4];
    let memory = request(ZLIB | MEMORY_SOURCE, out.as_mut_ptr().cast(), out.len(), source.as_ptr().cast(), 0, 4);
    assert_eq!(source_path(&memory), "");
}

#[test]
fn memory_sources_inflate_too() {
    let plain = pattern(70_000);
    let packed = compress_zlib(&plain);
    let (queue, array) = (new_queue(1), status_array(1));
    let mut out = vec![0u8; plain.len()];
    let options = ZLIB | MEMORY_SOURCE;
    let r = request(
        options,
        out.as_mut_ptr().cast(),
        out.len(),
        packed.as_ptr().cast(),
        0,
        packed.len(),
    );
    enqueue(queue, &r);
    enqueue_status(queue, array, 0);
    void(queue, 0x30);
    assert_eq!(wait(array, 0), S_OK);
    assert_eq!(out, plain);
}

#[test]
fn statuses_complete_in_order_with_the_first_failure() {
    let contents = pattern(4096);
    let (_dir, file) = file_with(&contents);
    let (queue, array) = (new_queue(0), status_array(3));
    // Requests in flight together run in any order, so none of them
    // shares a destination (failed ones leave theirs undefined).
    let mut buffers = [[0u8; 16]; 5];
    let [failed, failed_too, out, other, bcpack] = buffers.each_mut().map(|b| b.as_mut_ptr().cast());

    // Segment 0: a read past the end, then a bad stream; the first wins.
    enqueue(queue, &request(0, failed, 16, file, 4090, 16));
    enqueue(queue, &request(ZLIB, failed_too, 16, file, 0, 16));
    enqueue_status(queue, array, 0);
    // Segment 1: two reads.
    enqueue(queue, &request(0, other, 16, file, 0, 16));
    enqueue(queue, &request(0, out, 16, file, 100, 16));
    enqueue_status(queue, array, 1);
    void(queue, 0x30);
    // Segment 2: a BCPack request (BC7) whose stream is empty fails.
    with_test_tables();
    enqueue(queue, &request(7 << 1, bcpack, 16, file, 0, 0));
    enqueue_status(queue, array, 2);
    void(queue, 0x30);

    assert_eq!(wait(array, 2), INVALID_DATA);
    assert_eq!(result(array, 0), END_OF_FILE);
    assert_eq!(result(array, 1), S_OK);
    assert_eq!(buffers[2], contents[100..116]);
    assert_eq!(buffers[3], contents[..16]);
}

fn error_event(queue: *mut c_void) -> HANDLE {
    let f: extern "system" fn(*mut c_void) -> HANDLE = call(queue, 0x48);
    let event = f(queue);
    assert!(!event.is_null());
    event
}

fn signaled(event: HANDLE) -> bool {
    use windows_sys::Win32::System::Threading::WaitForSingleObject;
    // SAFETY: the queue's event, open while the queue is.
    unsafe { WaitForSingleObject(event, 0) == 0 }
}

/// `RetrieveErrorRecord` into a record filled with garbage first.
fn retrieve(queue: *mut c_void) -> (u32, ErrorRecord) {
    let f: extern "system" fn(*mut c_void, *mut ErrorRecord) = call(queue, 0x50);
    let mut bytes = [0xa5u8; size_of::<ErrorRecord>()];
    let record = bytes.as_mut_ptr().cast::<ErrorRecord>();
    f(queue, record);
    // SAFETY: written whole above.
    let record = unsafe { record.read_unaligned() };
    (record.failure_count, record)
}

/// A failed request sets the queue's error event; the record counts
/// the failures since the last retrieval and names the first enqueued,
/// then is empty again.
#[test]
fn a_failed_request_is_in_the_error_record() {
    let contents = pattern(4096);
    let (dir, file) = file_with(&contents);
    let (queue, array) = (new_queue(0), status_array(2));
    let event = error_event(queue);
    let mut buffers = [[0u8; 16]; 3];
    let [past_end, bad_stream, fine] = buffers.each_mut().map(|b| b.as_mut_ptr().cast());
    let mut past = request(0, past_end, 16, file, 4090, 16);
    past.tag = 0x1234;
    past.name = c"past the end".as_ptr();
    enqueue(queue, &request(0, fine, 16, file, 0, 16));
    enqueue_status(queue, array, 0);
    void(queue, 0x30);
    assert_eq!(wait(array, 0), S_OK);
    assert!(!signaled(event), "nothing failed yet");

    enqueue(queue, &past);
    enqueue(queue, &request(ZLIB, bad_stream, 16, file, 0, 16));
    enqueue_status(queue, array, 1);
    void(queue, 0x30);
    assert_eq!(wait(array, 1), END_OF_FILE);
    assert!(signaled(event));
    let (count, record) = retrieve(queue);
    assert_eq!(count, 2);
    let failure = (record.hresult, record.command_type);
    assert_eq!(failure, (END_OF_FILE, COMMAND_REQUEST));
    assert_eq!(record.options, 0);
    assert_eq!(record.destination, past_end);
    assert_eq!((record.destination_size, record.source_size), (16, 16));
    assert_eq!((record.file_offset, record.tag), (4090, 0x1234));
    assert!(record.source.is_null());
    let len = record.filename.iter().position(|&c| c == 0).unwrap();
    let path = String::from_utf16(&record.filename[..len]).unwrap();
    assert_eq!(std::path::Path::new(&path), dir.path().join("data.bin"));
    let name = CStr::from_bytes_until_nul(&record.name).unwrap();
    assert_eq!(name, c"past the end");

    // Retrieved: no failures, the event reset.
    assert!(!signaled(event));
    let (count, record) = retrieve(queue);
    let none = (count, record.command_type, record.hresult);
    assert_eq!(none, (0, COMMAND_NONE, 0));
    void(queue, 0x40);
}

#[test]
fn half_a_queue_waits_for_the_submit() {
    use crate::modules::xmem;
    // Two pages the title owns: the one its list still names from
    // earlier, and the one it maps for this batch when it submits.
    let mut pages = [0usize; 2];
    let mut n = 2;
    assert_eq!(xmem::XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
    let [stale, right] = pages;
    let plain = pattern(64);
    let mut list = [stale];
    let (queue, array) = (new_queue(1), status_array(1));
    // More than half of the queue's 128.
    for i in 0..100 {
        let mut r = request(
            PAGE_DESTINATION | MEMORY_SOURCE,
            list.as_mut_ptr().cast(),
            plain.len(),
            plain.as_ptr().cast(),
            0,
            plain.len(),
        );
        r.page_offset = i * 64;
        enqueue(queue, &r);
    }
    std::thread::sleep(Duration::from_millis(50));
    // SAFETY: our own list, which a worker may be reading.
    unsafe { std::ptr::write_volatile(list.as_mut_ptr(), right) };
    enqueue_status(queue, array, 0);
    void(queue, 0x30);
    assert_eq!(wait(array, 0), S_OK);
    let bytes = |page: usize| -> Vec<u8> {
        xmem::page_window(&[page], 0, 6400).unwrap().bytes().to_vec()
    };
    assert!(bytes(stale) == [0; 6400], "written to the page the list named before");
    assert!(bytes(right) == plain.repeat(100), "not written to the page the list names");
}

#[test]
fn a_full_queue_submits_itself() {
    let (_dir, file) = file_with(&pattern(64));
    let create: extern "system" fn(*mut c_void, *const QueueDesc, *const Guid, Out) -> HRESULT =
        call(factory(), 0x50);
    let desc = QueueDesc {
        source_type: 0,
        capacity: 4,
        priority: 1,
        name: c"small".as_ptr(),
        options: 1,
    };
    let mut queue = std::ptr::null_mut();
    assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
    let array = status_array(1);
    let mut outs = [[0u8; 16]; 4];
    for out in &mut outs[..2] {
        enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 8, 16));
    }
    enqueue_status(queue, array, 0);
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(result(array, 0), E_PENDING, "three of four: not submitted");
    // One more than fits: would wait for good.
    for out in &mut outs[2..] {
        enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 8, 16));
    }
    assert_eq!(wait(array, 0), S_OK);
    void(queue, 0x40);
    assert!(outs[..2].iter().all(|out| out[..] == pattern(64)[8..24]));
}

/// A stand-in `ID3D12Fence`: its references and the value signalled.
#[repr(C)]
struct TestFence {
    vtable: *const Methods<11>,
    refs: AtomicU32,
    value: AtomicU64,
}

extern "system" fn fence_add_ref(this: *const TestFence) -> u32 {
    // SAFETY: the test's fence.
    unsafe { &*this }.refs.fetch_add(1, Ordering::Relaxed) + 1
}
extern "system" fn fence_release(this: *const TestFence) -> u32 {
    // SAFETY: as above.
    unsafe { &*this }.refs.fetch_sub(1, Ordering::Relaxed) - 1
}
extern "system" fn fence_signal(this: *const TestFence, value: u64) -> HRESULT {
    // SAFETY: as above.
    unsafe { &*this }.value.store(value, Ordering::Release);
    S_OK
}

static TEST_FENCE_TABLE: Methods<11> = Methods({
    let mut table = [std::ptr::null::<()>(); 11];
    table[1] = fence_add_ref as *const ();
    table[2] = fence_release as *const ();
    table[10] = fence_signal as *const ();
    table
});

#[test]
fn signals_and_events_come_after_the_reads_before_them() {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    let (_dir, file) = file_with(&pattern(64));
    let queue = new_queue(0);
    let fence = TestFence {
        vtable: &TEST_FENCE_TABLE,
        refs: AtomicU32::new(1),
        value: AtomicU64::new(0),
    };
    let fence_ptr = (&raw const fence).cast_mut().cast::<c_void>();
    // SAFETY: an unnamed manual-reset event.
    let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    let mut out = [0u8; 16];
    enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 8, 16));
    let signal: extern "system" fn(*mut c_void, *mut c_void, u64) = call(queue, 0x28);
    signal(queue, fence_ptr, 5);
    let set_event: extern "system" fn(*mut c_void, HANDLE) = call(queue, 0x60);
    set_event(queue, event);
    assert_eq!(fence.refs.load(Ordering::Relaxed), 2, "held while queued");
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(fence.value.load(Ordering::Acquire), 0, "signalled before the submit");
    void(queue, 0x30);
    // SAFETY: our event.
    assert_eq!(unsafe { WaitForSingleObject(event, 10_000) }, WAIT_OBJECT_0);
    // The fence is signalled on the signal thread, so it may come a little after.
    let start = std::time::Instant::now();
    while fence.refs.load(Ordering::Acquire) != 1 {
        assert!(start.elapsed() < Duration::from_secs(10), "never signalled");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(fence.value.load(Ordering::Acquire), 5);
    assert_eq!(out[..], pattern(64)[8..24], "the event came before the read finished");
    void(queue, 0x40);
    // SAFETY: our event.
    unsafe { CloseHandle(event) };
}

#[test]
fn older_factory_ids_and_file_handles() {
    for iid in [FACTORY_X, FACTORY_X1] {
        let mut f = std::ptr::null_mut();
        assert_eq!(DStorageGetFactory(&iid, &mut f), S_OK, "{iid}");
        assert_eq!(f, factory());
    }
    let (_dir, file) = file_with(&pattern(1234));
    let get: extern "system" fn(*mut c_void) -> HANDLE = call(file, 0x20);
    let handle = get(file);
    assert!(!handle.is_null());
    let mut size = 0i64;
    // SAFETY: the handle we were given, ours to close.
    unsafe {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::Storage::FileSystem::GetFileSizeEx;
        assert_ne!(GetFileSizeEx(handle, &mut size), 0);
        assert_ne!(CloseHandle(handle), 0);
    }
    assert_eq!(size, 1234);
    // Close, then the last reference.
    void(file, 0x18);
    void(file, 0x10);
}

#[test]
fn a_queue_without_options_submits_itself_at_half() {
    /// `DSTORAGE_QUEUE_DESC`: no options.
    #[repr(C)]
    struct Desc {
        source_type: u64,
        capacity: u16,
        priority: i8,
        name: *const c_char,
    }
    assert_eq!(size_of::<Desc>(), 0x18);
    let (_dir, file) = file_with(&pattern(64));
    let create: extern "system" fn(*mut c_void, *const Desc, *const Guid, Out) -> HRESULT =
        call(factory(), 0x18);
    let desc = Desc {
        source_type: 0,
        capacity: 4,
        priority: 0,
        name: c"auto".as_ptr(),
    };
    let mut queue = std::ptr::null_mut();
    assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
    let array = status_array(1);
    let mut out = [0u8; 16];
    enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 8, 16));
    enqueue_status(queue, array, 0);
    // Two of four: submitted without the title's submit.
    assert_eq!(wait(array, 0), S_OK);
    assert_eq!(out[..], pattern(64)[8..24]);
    void(queue, 0x40);
}

#[test]
fn query_reports_the_description_and_room() {
    let queue = new_queue(1);
    let mut info1 = [0u8; 0x28];
    let query1: extern "system" fn(*mut c_void, *mut u8) = call(queue, 0x68);
    query1(queue, info1.as_mut_ptr());
    let u16_at = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
    assert_eq!(info1[0], 1, "source type");
    assert_eq!(u16_at(&info1, 8), 0x80, "capacity");
    assert_eq!(info1[0x18], 1, "options: auto-submit disabled");
    assert_eq!(u16_at(&info1, 0x20), 0x7f, "empty slots, one kept free");
    let mut info = [0u8; 0x20];
    let query: extern "system" fn(*mut c_void, *mut u8) = call(queue, 0x58);
    query(queue, info.as_mut_ptr());
    assert_eq!(u16_at(&info, 8), 0x80);
    assert_eq!(u16_at(&info, 0x18), 0x7f);
    let (count, _) = retrieve(queue);
    assert_eq!(count, 0, "no failures");
    assert!(!signaled(error_event(queue)));
    void(queue, 0x40);
}

#[test]
fn a_list_that_changes_during_the_write_has_its_new_pages_written() {
    use crate::modules::xmem;
    let mut pages = [0usize; 4];
    let mut n = 4;
    assert_eq!(xmem::XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
    // In place (consecutive pages) and through a buffer.
    for old in [[pages[0], pages[1]], [pages[1], pages[0]]] {
        let new = [pages[3], pages[2]];
        let mut list = old;
        let at = list.as_mut_ptr();
        let len = PAGE + 100;
        let r = request(PAGE_DESTINATION, at.cast(), len, std::ptr::null(), 0, len);
        let mut runs = 0;
        let written = into_destination(&r, len, |out| {
            runs += 1;
            out.fill(0xa5);
            // SAFETY: our own list.
            unsafe { at.cast::<[usize; 2]>().write_volatile(new) };
            Ok(out.len())
        });
        assert_eq!((written, runs), (Ok(()), 2));
        assert!(xmem::page_window(&new[..1], 0, PAGE).unwrap().bytes().iter().all(|&b| b == 0xa5));
        assert!(xmem::page_window(&new[1..], 0, 100).unwrap().bytes().iter().all(|&b| b == 0xa5));
        for page in new {
            xmem::page_window(&[page], 0, PAGE).unwrap().bytes().fill(0);
        }
    }
}

#[test]
fn a_read_into_memory_guarded_for_a_moment_is_tried_again() {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, PAGE_READONLY, VirtualAlloc, VirtualProtect,
    };
    let plain = pattern(3 * 4096);
    let (_dir, file) = file_with(&plain);
    // SAFETY: a fresh allocation; its middle page is read-only until the
    // thread opens it, as a guard of the GPU side's would be.
    let at = unsafe {
        VirtualAlloc(std::ptr::null(), plain.len(), MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE)
    } as usize;
    assert_ne!(at, 0);
    let protect = move |to| {
        let mut old = 0;
        // SAFETY: as above.
        unsafe { VirtualProtect((at + 4096) as *const _, 4096, to, &mut old) }
    };
    assert_ne!(protect(PAGE_READONLY), 0);
    let opener = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        protect(PAGE_READWRITE)
    });
    let r = request(0, at as *mut c_void, plain.len(), file, 0, plain.len());
    assert_eq!(execute(&r), Ok(()));
    assert_ne!(opener.join().unwrap(), 0);
    // SAFETY: as above, all of it readable.
    assert_eq!(unsafe { std::slice::from_raw_parts(at as *const u8, plain.len()) }, plain);
}

/// What ways of reading a file give, at `VICTORY_BENCH_FILE` (a file of
/// the title's, only read): 24 threads, requests of 48 KiB at random,
/// first from places nobody read lately, then the same once more.
/// `VICTORY_BENCH_FILE=... cargo test --release -p victory-hle --lib
/// read_bench -- --ignored --nocapture`
#[test]
#[ignore = "a benchmark"]
fn read_bench() {
    const THREADS: usize = 24;
    const SIZE: usize = 48 << 10;
    const READS: usize = 12_000;
    let path = std::env::var("VICTORY_BENCH_FILE").expect("VICTORY_BENCH_FILE");
    let len = std::fs::metadata(&path).unwrap().len();
    let mut seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64 | 1;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for round in 0..2 {
        for mode in [Io::One, Io::Handles, Io::Overlapped, Io::Direct] {
            let file = Files::open_for_test(&path, mode);
            let at: Vec<u64> = (0..READS).map(|_| (random() % (len - SIZE as u64)) & !15).collect();
            for pass in ["cold", "again"] {
                let next = std::sync::atomic::AtomicUsize::new(0);
                let busy = AtomicU64::new(0);
                let start = Instant::now();
                std::thread::scope(|s| {
                    for _ in 0..THREADS {
                        s.spawn(|| {
                            let mut out = vec![0u8; SIZE];
                            while let Some(&at) = at.get(next.fetch_add(1, Ordering::Relaxed)) {
                                let began = Instant::now();
                                let mut done = 0;
                                while done < SIZE {
                                    done += file.read_at(&mut out[done..], at + done as u64).unwrap();
                                }
                                busy.fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
                            }
                        });
                    }
                });
                let took = start.elapsed().as_secs_f64();
                println!(
                    "{round} {mode:?} {pass}: {:.0} MB/s, {:.2} ms a read",
                    (READS * SIZE) as f64 / took / 1e6,
                    busy.load(Ordering::Relaxed) as f64 / READS as f64 / 1e3
                );
            }
        }
    }
}

/// Inflate and BCPack speed on one worker, over chunks taken from a
/// title's packs: `VICTORY_BENCH_CHUNKS` names a folder with
/// `chunks.bin` and `chunks.tsv` (kind, offset, packed size, size; kind
/// 32 zlib, else BCPack with the BC number in kind >> 2).
/// `cargo test -p victory-hle --release decode_bench -- --ignored --nocapture`
#[test]
#[ignore = "a benchmark"]
fn decode_bench() {
    let dir = std::path::PathBuf::from(std::env::var("VICTORY_BENCH_CHUNKS").expect("VICTORY_BENCH_CHUNKS"));
    let blob = std::fs::read(dir.join("chunks.bin")).unwrap();
    let index = std::fs::read_to_string(dir.join("chunks.tsv")).unwrap();
    let tables = Tables::builtin().unwrap();
    let mut kinds: BTreeMap<u32, Vec<(usize, usize, usize)>> = BTreeMap::new();
    for line in index.lines() {
        let v: Vec<usize> = line.split('\t').map(|f| f.parse().unwrap()).collect();
        kinds.entry(v[0] as u32).or_default().push((v[1], v[2], v[3]));
    }
    let mut out = Vec::new();
    for (kind, chunks) in &kinds {
        let (mut failed, mut bytes, mut packed) = (0, 0, 0);
        let start = Instant::now();
        for &(at, len, size) in chunks {
            out.resize(size, 0);
            let source = &blob[at..at + len];
            let ok = if *kind == 32 {
                inflate(source, &mut out).is_ok()
            } else {
                bcpack::decode((kind >> 2) as u8, source, &mut out, &tables).is_ok()
            };
            failed += usize::from(!ok);
            (bytes, packed) = (bytes + size, packed + len);
        }
        let took = start.elapsed().as_secs_f64();
        println!(
            "kind {kind}: {} chunks, {} failed, {:.1} MB packed, {:.1} MB out, {:.0} MB/s out, {:.1} us a chunk",
            chunks.len(),
            failed,
            packed as f64 / 1e6,
            bytes as f64 / 1e6,
            bytes as f64 / took / 1e6,
            took * 1e6 / chunks.len() as f64
        );
    }
}

/// Every way of reading a file gives its bytes, also past its end.
#[test]
fn every_way_of_reading_gives_the_same_bytes() {
    let plain = pattern(300_001);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.bin");
    std::fs::write(&path, &plain).unwrap();
    for mode in [Io::One, Io::Handles, Io::Overlapped, Io::Direct] {
        let file = Files::open_for_test(path.to_str().unwrap(), mode);
        for (at, len) in [(0, 4096), (1, 100), (4095, 2), (8192, 200_000), (12_345, 250_000), (299_990, 11), (300_000, 1)] {
            let mut out = vec![0u8; len];
            let mut done = 0;
            while done < len {
                let n = file.read_at(&mut out[done..], (at + done) as u64).unwrap();
                assert_ne!(n, 0, "{mode:?} {at} {len}");
                done += n;
            }
            assert!(out == plain[at..at + len], "{mode:?} {at} {len}");
        }
        let mut out = [0u8; 16];
        assert_eq!(file.read_at(&mut out, 299_999).unwrap(), 2, "{mode:?}");
        assert_eq!(file.read_at(&mut out, 300_001).unwrap(), 0, "{mode:?}");
        assert_eq!(file.read_at(&mut out, 400_000).unwrap(), 0, "{mode:?}");
    }
}

/// Lanes without workers: what `start` picks, and when statuses land.
fn lanes(staging: u64) -> Lanes {
    Lanes {
        lanes: HashMap::new(),
        next_id: 0,
        next_seq: 0,
        staged: 0,
        staging,
        starved: false,
        barrier_prio: true,
        barrier_overrides: 0,
        clock: [0; 4],
        now: 0,
        lane_now: [0; 4],
        done: Default::default(),
        refused: 0,
        bcpack: Default::default(),
        since: None,
        running_since: HashMap::new(),
    }
}

fn read(lanes: &mut Lanes, id: u64, options: u64, size: u32) {
    let mut r = request(options, std::ptr::null_mut(), 0, std::ptr::null(), 0, 0);
    (r.destination_size, r.source_size) = (size, size);
    let lane = lanes.lanes.get_mut(&id).unwrap();
    let note = Note::default();
    lane.unsubmitted.push(Command::Read(Read { request: r, note }));
}

#[test]
fn priorities_share_by_bytes_about_tenfold() {
    let mut l = lanes(STAGING);
    l.lanes.insert(0, Lane::new(0, 4096));
    l.lanes.insert(1, Lane::new(1, 4096));
    l.lanes.insert(2, Lane::new(2, 4096)); // real-time: as high
    for _ in 0..400 {
        for id in 0..3 {
            read(&mut l, id, 0, 4096);
        }
    }
    (0..3).for_each(|id| l.submit(id, false));
    let mut started = [0u32; 3];
    for _ in 0..330 {
        let job = l.start().unwrap();
        started[job.lane as usize] += 1;
        l.finish(&job, Ok(()));
    }
    // Four-class Xbox DirectStorage weights (`[1000, 100, 10, 1]`):
    // normal (0) : high (1) : real-time (2) share ~1 : 10 : 100 by bytes.
    assert_eq!(started[0], 3, "{started:?}");
    assert_eq!(started[1], 30, "{started:?}");
    assert_eq!(started[2], 297, "{started:?}");
}

#[test]
fn staging_bounds_compressed_bytes_in_flight() {
    let mut l = lanes(100);
    l.lanes.insert(0, Lane::new(0, 64));
    read(&mut l, 0, ZLIB, 60);
    read(&mut l, 0, ZLIB, 60);
    read(&mut l, 0, 0, 1000); // raw: straight to its destination
    l.submit(0, false);
    let first = l.start().unwrap();
    assert!(l.start().is_none(), "60 + 60 > 100");
    l.finish(&first, Ok(()));
    let second = l.start().unwrap();
    let raw = l.start().unwrap();
    assert_eq!((second.staging, raw.staging), (60, 0));
    // Alone, a request larger than the buffer still runs.
    read(&mut l, 0, ZLIB, 500);
    l.submit(0, false);
    assert!(l.start().is_none());
    l.finish(&second, Ok(()));
    assert!(l.start().is_some());
}

#[test]
fn a_status_waits_for_every_earlier_read() {
    let mut l = lanes(STAGING);
    l.lanes.insert(0, Lane::new(0, 64));
    let array = status_array(2).cast::<Instance<StatusArray>>();
    let status = |index| {
        add_ref_instance(array);
        Command::Status(Status { array, index, enqueued: 0 })
    };
    read(&mut l, 0, 0, 16);
    read(&mut l, 0, 0, 16);
    l.lanes.get_mut(&0).unwrap().unsubmitted.push(status(0));
    read(&mut l, 0, 0, 16);
    l.lanes.get_mut(&0).unwrap().unsubmitted.push(status(1));
    // SAFETY: an array we created.
    for entry in unsafe { &(*array).state.entries }.iter() {
        entry.store(E_PENDING, Ordering::Release);
    }
    l.submit(0, false);
    let jobs: Vec<Job> = (0..3).map(|_| l.start().unwrap()).collect();
    // The last read and the first finish; the second then fails.
    l.finish(&jobs[2], Ok(()));
    l.finish(&jobs[0], Ok(()));
    let results = || (result(array.cast(), 0), result(array.cast(), 1));
    assert_eq!(results(), (E_PENDING, E_PENDING));
    l.finish(&jobs[1], Err(INVALID_DATA));
    assert_eq!(results(), (INVALID_DATA, S_OK));
}

#[test]
fn zlib_then_bcpack() {
    with_test_tables();
    let packed = compress_zlib(&BC4_STREAM);
    let (_dir, file) = file_with(&packed);
    let (queue, array) = (new_queue(0), status_array(1));
    let mut out = [0u8; 16];
    let options = ZLIB | 4 << 1;
    let mut r = request(options, out.as_mut_ptr().cast(), 16, file, 0, packed.len());
    r.intermediate_size = BC4_STREAM.len() as u32;
    enqueue(queue, &r);
    enqueue_status(queue, array, 0);
    void(queue, 0x30);
    assert_eq!(wait(array, 0), S_OK);
    assert_eq!(out, bc4_blocks());
}

/// BCPack tables we made (uniform models; BC4 index pairs: low 3 bits,
/// next 3 bits), in a folder kept for the test process.
fn with_test_tables() {
    static DIR: OnceLock<()> = OnceLock::new();
    DIR.get_or_init(|| {
        let mut t = Vec::new();
        for m in 0..128 {
            let g = m / 16;
            for b in 0..9 {
                let f: u16 = if b < g + 2 { 1 << (15 - g) } else { 0 };
                t.extend_from_slice(&f.to_le_bytes());
            }
        }
        t.extend([0; 256 + 64 + 256]);
        t.extend((0..64u8).map(|v| (v & 7) | (v >> 3) << 4));
        t.resize(bcpack::TABLES_SIZE, 0);
        let dir = tempfile::tempdir().unwrap().keep();
        std::fs::write(dir.join("tables.bin"), t).unwrap();
        use_bcpack_tables(dir);
    });
}

/// Two BC4 blocks from the format's test encoder: endpoints 10, -3 with
/// indices p -> p & 7, then the same block plus 1 everywhere.
const BC4_STREAM: [u8; 88] = [
    0, 0, 0, 0, 0, 0, 0, 0, 5, 5, 5, 5, 4, 4, 4, 4, 1, 1, 1, 1, 0x10, 0x10, 0x10, 0x10, 2, 1,
    0, 0, 0, 0, 0, 0, 0, 0, 0x14, 5, 0x20, 0x68, 0xb0, 0xf8, 3, 3, 2, 2, 0x24, 0x24, 0x24,
    0x24, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 4, 4, 0x10, 0x10, 0x10, 0x10, 0, 0, 0, 0,
    0x20, 0x68, 0xb0, 0xf8, 0x24, 0x24, 0x24, 0x24, 0, 0, 0, 0, 0, 0, 0, 0,
];

/// What `BC4_STREAM` unpacks to.
fn bc4_blocks() -> [u8; 16] {
    let code = [0u64, 2, 3, 4, 5, 6, 7, 1];
    let block = |e0: u64, e1: u64, add: usize| {
        let bits = (0..16).fold(0, |a, p| a | code[(p + add) & 7] << (16 + 3 * p));
        (e0 | e1 << 8 | bits).to_le_bytes()
    };
    let mut out = [0; 16];
    out[..8].copy_from_slice(&block(138, 125, 0));
    out[8..].copy_from_slice(&block(139, 126, 1));
    out
}

#[test]
fn bcpack_requests_unpack_into_the_destination() {
    with_test_tables();
    let mut contents = pattern(100);
    contents.extend_from_slice(&BC4_STREAM);
    let (_dir, file) = file_with(&contents);
    let (queue, array) = (new_queue(0), status_array(1));
    let mut out = [0u8; 16];
    enqueue(queue, &request(4 << 1, out.as_mut_ptr().cast(), 16, file, 100, 88));
    enqueue_status(queue, array, 0);
    void(queue, 0x30);
    assert_eq!(wait(array, 0), S_OK);
    assert_eq!(out, bc4_blocks());
}

#[test]
fn a_closed_queue_completes_nothing() {
    let (_dir, file) = file_with(&pattern(64));
    let (queue, array) = (new_queue(0), status_array(1));
    let mut out = [0u8; 16];
    enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 0, 16));
    enqueue_status(queue, array, 0);
    void(queue, 0x40);
    void(queue, 0x30);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(result(array, 0), E_PENDING);
    assert_eq!(out, [0; 16]);
}

#[test]
fn physical_page_destinations() {
    use crate::modules::xmem;
    let mut pages = [0usize; 2];
    let mut n = 2;
    assert_eq!(
        xmem::XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()),
        1
    );
    // Where the title would see them: a reservation of 64 KiB pages.
    let mapped = xmem::XMemVirtualAlloc(
        std::ptr::null_mut(),
        2 * PAGE,
        0x2000 | 0x2040_0000, // reserve, 64 KiB pages
        0,
        0x04,
    );
    assert!(!mapped.is_null());
    assert_eq!(
        xmem::XMemMapPhysicalPages(mapped, 2, pages.as_ptr()),
        mapped
    );

    let plain = pattern(100);
    let (queue, array) = (new_queue(1), status_array(1));
    let mut r = request(
        PAGE_DESTINATION | MEMORY_SOURCE,
        pages.as_mut_ptr().cast(),
        plain.len(),
        plain.as_ptr().cast(),
        0,
        plain.len(),
    );
    r.page_offset = (PAGE - 40) as u64; // across the page boundary
    enqueue(queue, &r);
    enqueue_status(queue, array, 0);
    void(queue, 0x30);
    assert_eq!(wait(array, 0), S_OK);
    // SAFETY: both pages are mapped read-write.
    let seen = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>().add(PAGE - 40), 100) };
    assert_eq!(seen, plain);
}
#[test]
fn zlib_into_pages_in_place_and_across_allocations() {
    use crate::modules::xmem;
    let allocate = |n: usize| {
        let (mut pages, mut given) = (vec![0usize; n], n);
        assert_eq!(
            xmem::XMemAllocatePhysicalPages(0, &mut given, pages.as_mut_ptr()),
            1
        );
        pages
    };
    let (a, b) = (allocate(3), allocate(1));
    let plain = pattern(2 * PAGE + 100);
    let packed = compress_zlib(&plain);
    // One allocation's pages in order (one window), then pages of two
    // (through a buffer), both from 50 bytes into the first.
    let mut destinations = [a.clone(), vec![a[0], a[1], b[0]]];
    let (queue, array) = (new_queue(1), status_array(1));
    for pages in &mut destinations {
        let mut r = request(
            ZLIB | PAGE_DESTINATION | MEMORY_SOURCE,
            pages.as_mut_ptr().cast(),
            plain.len(),
            packed.as_ptr().cast(),
            0,
            packed.len(),
        );
        r.page_offset = 50;
        enqueue(queue, &r);
    }
    enqueue_status(queue, array, 0);
    void(queue, 0x30);
    assert_eq!(wait(array, 0), S_OK);
    for pages in &destinations {
        let mapped = xmem::XMemVirtualAlloc(
            std::ptr::null_mut(),
            3 * PAGE,
            0x2000 | 0x2040_0000, // reserve, 64 KiB pages
            0,
            0x04,
        );
        assert!(!mapped.is_null());
        assert_eq!(
            xmem::XMemMapPhysicalPages(mapped, 3, pages.as_ptr()),
            mapped
        );
        // SAFETY: all three pages are mapped read-write.
        let seen = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), 3 * PAGE) };
        assert!(seen[..50].iter().all(|&b| b == 0));
        assert_eq!(seen[50..50 + plain.len()], plain);
        assert_eq!(
            xmem::XMemMapPhysicalPages(mapped, 3, std::ptr::null()),
            mapped
        );
    }
    assert_eq!(xmem::XMemFreePhysicalPages(3, a.as_ptr()), 1);
    assert_eq!(xmem::XMemFreePhysicalPages(1, b.as_ptr()), 1);
}

#[test]
fn zlib_inflate_handles_short_exact_empty_and_bad_streams() {
    let plain = pattern(65_537);
    let packed = compress_zlib(&plain);

    // Exact fit.
    let mut exact = vec![0u8; plain.len()];
    assert_eq!(inflate(&packed, &mut exact), Ok(plain.len()));
    assert_eq!(exact, plain);

    // Short stream into a larger buffer passes and returns bytes written;
    // guard bytes outside the slice passed to `inflate` stay untouched.
    let mut larger = vec![0xAA; plain.len() + 64];
    assert_eq!(
        inflate(&packed, &mut larger[..plain.len() + 32]),
        Ok(plain.len())
    );
    assert_eq!(&larger[..plain.len()], &plain[..]);
    assert!(larger[plain.len() + 32..].iter().all(|&b| b == 0xAA));

    // Empty valid stream passes for empty or non-empty destinations.
    let empty = compress_zlib(&[]);
    assert_eq!(inflate(&empty, &mut []), Ok(0));
    let mut scratch = [0x55u8; 4];
    assert_eq!(inflate(&empty, &mut scratch), Ok(0));

    // Oversized stream (destination too small, including empty) fails.
    let mut small = vec![0u8; plain.len() - 1];
    assert_eq!(inflate(&packed, &mut small), Err(INVALID_DATA));
    assert_eq!(inflate(&packed, &mut []), Err(INVALID_DATA));

    // Truncated stream (missing trailer or payload bytes) fails.
    let mut out = vec![0u8; plain.len()];
    assert_eq!(
        inflate(&packed[..packed.len() - 1], &mut out),
        Err(INVALID_DATA)
    );
    assert_eq!(
        inflate(&packed[..packed.len() / 2], &mut out),
        Err(INVALID_DATA)
    );
    assert_eq!(inflate(&[], &mut out), Err(INVALID_DATA));

    // Corrupt Adler-32 trailer fails.
    let mut bad_adler = packed.clone();
    *bad_adler.last_mut().unwrap() ^= 1;
    assert_eq!(inflate(&bad_adler, &mut out), Err(INVALID_DATA));

    // Corrupt header/payload fails, and subsequent valid inflate on the
    // same thread still succeeds (verifies thread-local state reset).
    let mut bad_body = packed.clone();
    bad_body[2] ^= 0xFF;
    assert_eq!(inflate(&bad_body, &mut out), Err(INVALID_DATA));
    assert_eq!(inflate(&packed, &mut out), Ok(plain.len()));
    assert_eq!(out, plain);
}

/// The legacy CreateQueue (factory 0x18) takes the description without
/// options; QueryInterface answers for IUnknown and nulls `*out`
/// otherwise, and so does DStorageGetFactory for an unknown id.
#[test]
fn the_legacy_queue_creation_and_query_interface() {
    let data = pattern(64);
    let (_dir, file) = file_with(&data);
    let create: extern "system" fn(*mut c_void, *const u8, *const Guid, Out) -> HRESULT = call(factory(), 0x18);
    // DSTORAGE_QUEUE_DESC: source type, capacity, priority, name.
    let mut desc = [0u8; 0x18];
    desc[8..10].copy_from_slice(&64u16.to_le_bytes());
    desc[16..].copy_from_slice(&(c"old".as_ptr() as usize).to_le_bytes());
    let mut queue = std::ptr::null_mut();
    assert_eq!(create(factory(), desc.as_ptr(), std::ptr::null(), &mut queue), S_OK);
    let array = status_array(1);
    let mut out = [0u8; 16];
    enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 0, 16));
    enqueue_status(queue, array, 0);
    void(queue, 0x30);
    assert_eq!(wait(array, 0), S_OK);
    assert_eq!(out, data[..16]);

    type Query = extern "system" fn(*mut c_void, *const Guid, Out) -> HRESULT;
    let other = Guid::new(1, 2, 3, [4; 8]);
    for object in [factory(), queue, array] {
        let mut found = std::ptr::null_mut();
        assert_eq!(call::<Query>(object, 0)(object, &IUNKNOWN, &mut found), S_OK);
        assert_eq!(found, object);
        let mut found = object;
        assert_eq!(call::<Query>(object, 0)(object, &other, &mut found), E_NOINTERFACE);
        assert!(found.is_null());
    }
    let mut found = factory();
    assert_eq!(call::<Query>(found, 0)(found, &FACTORY, &mut found), S_OK);
    assert_eq!(found, factory());
    let mut f = factory();
    assert_eq!(DStorageGetFactory(&other, &mut f), E_NOINTERFACE);
    assert!(f.is_null());
    void(queue, 0x40);
    void(queue, 0x10); // the reference QueryInterface took
}

/// Spare buffers are kept while the bytes kept
/// stay within the budget, counted again when one leaves, and not bounded
/// at all with none.
#[test]
fn spare_buffers_are_kept_within_the_budget() {
    assert!(within(0, 100, 0), "no budget: no bound");
    assert!(within(900, 100, 1000));
    assert!(!within(901, 100, 1000));
    assert!(!within(u64::MAX, 100, 1000), "no wraparound");
    let kept = AtomicU64::new(10);
    let budget = 260;
    assert!(scratch_keep(&kept, 100, budget));
    assert!(scratch_keep(&kept, 100, budget));
    assert!(!scratch_keep(&kept, 100, budget), "a third does not fit");
    assert_eq!(kept.load(Ordering::Relaxed), 210, "and is not counted");
    scratch_left(&kept, 100);
    assert!(scratch_keep(&kept, 100, budget), "room again");
    assert!(scratch_keep(&kept, 1 << 40, 0), "no budget, no bound");
    scratch_left(&kept, 1 << 40);
    scratch_left(&kept, 200);
    assert_eq!(kept.load(Ordering::Relaxed), 10);
}

/// A buffer a request is done with is the next request's (the pages are
/// already in the working set), zeroed again as `vec![0; len]` was; one
/// larger than the spare ones is made, and one past the most a worker
/// keeps is not kept.
#[test]
fn a_spare_buffer_is_reused_zeroed_and_counted_while_kept() {
    let spare = || SPARE.with_borrow(|s| s.0.len());
    // On a thread of its own: the spare buffers are the thread's. (The
    // total kept is shared with the other tests' workers, so it is only
    // bounded from below here.)
    std::thread::spawn(move || {
        let mut first = Scratch::zeroed(100_000);
        first.fill(0xAB);
        let at = first.as_ptr();
        let capacity = first.bytes.capacity();
        drop(first);
        assert_eq!(spare(), 1, "kept");
        assert!(KEPT.load(Ordering::Relaxed) >= capacity as u64, "and counted");
        let second = Scratch::zeroed(90_000);
        assert_eq!(second.as_ptr(), at, "the same memory");
        assert_eq!(second.len(), 90_000);
        assert!(second.iter().all(|&b| b == 0), "zeroed again");
        assert_eq!(spare(), 0, "in use, not spare");
        drop(second);
        // Larger than any spare one: another buffer, and both are kept.
        let big = Scratch::zeroed(capacity + 1);
        assert!(big.iter().all(|&b| b == 0));
        drop(big);
        assert_eq!(spare(), 2);
        // Past the most a worker keeps: made and let go, never kept.
        let huge = Scratch::zeroed(SPARE_MAX + 1);
        assert!(!huge.keep);
        drop(huge);
        assert_eq!(spare(), 2);
    })
    .join()
    .expect("the worker");
}

/// A worker keeps three spare buffers at most; the rest are let go at the
/// end of their requests (the budget's own rules are tested above).
#[test]
fn a_worker_keeps_three_spare_buffers_at_most() {
    std::thread::spawn(|| {
        let held: Vec<Scratch> = (0..SPARE_COUNT + 2).map(|_| Scratch::zeroed(70_000)).collect();
        drop(held);
        assert_eq!(SPARE.with_borrow(|s| s.0.len()), SPARE_COUNT);
    })
    .join()
    .expect("the worker");
}

#[test]
fn default_io_uses_direct_on_32_gib_or_smaller_hosts_to_protect_working_set() {
    const GIB: u64 = 1 << 30;
    assert_eq!(Io::default_for_ram(Some(16 * GIB)), Io::Direct);
    assert_eq!(Io::default_for_ram(Some(32 * GIB)), Io::Direct);
    assert_eq!(Io::default_for_ram(Some(48 * GIB)), Io::Handles);
    assert_eq!(Io::default_for_ram(Some(64 * GIB)), Io::Handles);
    assert_eq!(Io::default_for_ram(None), Io::Handles);
}

#[test]
fn scratch_buffers_are_sector_aligned_and_for_read_skips_redundant_rezero() {
    std::thread::spawn(|| {
        let mut first = Scratch::zeroed(8192);
        assert_eq!(first.as_ptr() as usize % SCRATCH_ALIGN, 0, "Scratch must be 4 KiB-aligned for Io::Direct");
        assert!(first.iter().all(|&b| b == 0));
        first[0] = 0xAB;
        first[8191] = 0xCD;
        drop(first);

        let reused = Scratch::for_read(8192);
        assert_eq!(reused.as_ptr() as usize % SCRATCH_ALIGN, 0);
        assert_eq!(reused[0], 0xAB, "for_read must reuse pooled buffer without redundant memset(0)");
        assert_eq!(reused[8191], 0xCD);
        drop(reused);

        let zeroed_again = Scratch::zeroed(8192);
        assert_eq!(zeroed_again.as_ptr() as usize % SCRATCH_ALIGN, 0);
        assert!(zeroed_again.iter().all(|&b| b == 0), "Scratch::zeroed must clear reused bytes");
    })
    .join()
    .expect("scratch test thread");
}

#[test]
fn r1_dstorage_policy_topology_v2_and_fast_bcpack_tables_parse() {
    let default_p = SchedulingPolicy::from_env(|_| None);
    assert!(default_p.barrier_prio);
    assert!(default_p.shield);
    assert!(!default_p.topology_v2);

    let explicit_prio = SchedulingPolicy::from_env(|k| (k == "VICTORY_DSTORAGE_PRIORITY").then(|| "0".into()));
    assert!(!explicit_prio.shield, "explicit priority must disable shield");

    let off_p = SchedulingPolicy::from_env(|k| match k {
        "VICTORY_DSTORAGE_BARRIER_PRIO" => Some("0".into()),
        "VICTORY_DSTORAGE_SHIELD" => Some("off".into()),
        "VICTORY_DSTORAGE_TOPOLOGY_V2" => Some("1".into()),
        _ => None,
    });
    assert!(!off_p.barrier_prio);
    assert!(!off_p.shield);
    assert!(off_p.topology_v2);

    assert_eq!(topology_v2_workers(16, 16), 4);
    assert_eq!(topology_v2_workers(16, 32), 8);
    assert_eq!(topology_v2_workers(64, 64), 16);

    // Built-in BCPack tables must parse cleanly in both fast-bcpack 0.2.0 and
    // zero-dependency victory-formats::bcpack.
    assert!(fast_bcpack::Tables::parse(BUILTIN_BCPACK_BYTES).is_ok());
    assert!(Tables::builtin().is_ok());
}
