use super::*;
use std::sync::atomic::AtomicU32;

#[test]
fn the_task_queue_table_has_room_after_its_last_method() {
    crate::modules::xgameruntime::assert_room(&super::VTABLE, 31);
}

fn slot<F: Copy>(offset: usize) -> F {
    crate::modules::xgameruntime::method(&OBJECT, offset)
}

#[test]
fn time_sensitivity_is_per_thread() {
    type Set = extern "system" fn(This, bool) -> HRESULT;
    type Is = extern "system" fn(This) -> bool;
    let (set, is) = (slot::<Set>(0xd8), slot::<Is>(0xf0));
    assert!(!is(&OBJECT), "off until set");
    assert_eq!(set(&OBJECT, true), S_OK);
    assert!(is(&OBJECT));
    assert!(!std::thread::spawn(move || is(&OBJECT)).join().unwrap(), "another thread");
    set(&OBJECT, false);
    assert!(!is(&OBJECT));
}

static RAN: AtomicU32 = AtomicU32::new(0);
extern "system" fn count(context: *mut c_void, canceled: bool) {
    RAN.fetch_add(
        if canceled { 100 } else { context as u32 },
        Ordering::SeqCst,
    );
}

#[test]
fn manual_ports_run_callbacks_when_dispatched() {
    type Create = extern "system" fn(This, u32, u32, *mut *const Queue) -> HRESULT;
    type Submit = extern "system" fn(This, *const Queue, u32, *mut c_void, Callback) -> HRESULT;
    type Dispatch = extern "system" fn(This, *const Queue, u32, u32) -> bool;
    type Close = extern "system" fn(This, *const Queue);
    let this: This = &OBJECT;
    let mut q = std::ptr::null();
    assert_eq!(slot::<Create>(0x60)(this, 0, 0, &mut q), S_OK);
    assert_eq!(
        slot::<Submit>(0x90)(this, q, COMPLETION, 5 as *mut c_void, count),
        S_OK
    );
    assert_eq!(RAN.load(Ordering::SeqCst), 0, "manual: nothing runs yet");
    assert!(
        !slot::<Dispatch>(0x80)(this, q, WORK, 0),
        "work port is empty"
    );
    assert!(slot::<Dispatch>(0x80)(this, q, COMPLETION, 0));
    assert_eq!(RAN.load(Ordering::SeqCst), 5);
    assert!(!slot::<Dispatch>(0x80)(this, q, COMPLETION, 0));
    slot::<Close>(0x88)(this, q);
}

/// A provider that schedules its work and returns a u64 result.
extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
    // SAFETY: the runtime passes valid provider data.
    let data = unsafe { &*data };
    match op {
        OP_BEGIN => XAsyncSchedule(data.block, 0),
        OP_DO_WORK => {
            XAsyncComplete(data.block, S_OK, 8);
            S_OK
        }
        OP_GET_RESULT => {
            // SAFETY: at least 8 bytes, checked by the runtime.
            unsafe { data.buffer.cast::<u64>().write(data.context as u64) };
            S_OK
        }
        _ => S_OK,
    }
}

static COMPLETED: AtomicU32 = AtomicU32::new(0);
extern "system" fn completed(_: *mut AsyncBlock) {
    COMPLETED.fetch_add(1, Ordering::SeqCst);
}

/// A title that never takes a call's result and frees its block: the
/// next block allocated at that address (zeroed, as a new block must
/// be) begins a call like any other.
#[test]
fn a_new_block_where_a_result_was_left_begins_a_call() {
    static CLEANED: AtomicU32 = AtomicU32::new(0);
    /// Completes at once with one byte to fetch; counts its cleanups.
    extern "system" fn left(op: u32, data: *const ProviderData) -> HRESULT {
        match op {
            // SAFETY: the runtime passes valid provider data.
            OP_BEGIN => XAsyncComplete(unsafe { (*data).block }, S_OK, 1),
            OP_CLEANUP => drop(CLEANED.fetch_add(1, Ordering::SeqCst)),
            _ => {}
        }
        S_OK
    }
    /// Never completes by itself.
    extern "system" fn idle(_: u32, _: *const ProviderData) -> HRESULT {
        S_OK
    }
    let fresh = || AsyncBlock {
        queue: std::ptr::null(),
        context: std::ptr::null_mut(),
        callback: None,
        internal: [0; 4],
    };
    let (none, identity) = (std::ptr::null_mut(), 0x1e as *const c_void);
    let begin = |block: &mut AsyncBlock, provider: Provider| {
        XAsyncBegin(block, none, identity, std::ptr::null(), Some(provider))
    };

    let mut block = fresh();
    assert_eq!(begin(&mut block, left), S_OK);
    assert_eq!(XAsyncGetStatus(&mut block, false), S_OK);
    // The block as the call left it is still that call's.
    assert_eq!(begin(&mut block, left), E_INVALIDARG);
    assert_eq!(CLEANED.load(Ordering::SeqCst), 0);

    // Freed with its result never taken, and a new block in its place.
    block = fresh();
    assert_eq!(finished_with(&mut block, identity, Ok(vec![9])), S_OK);
    assert_eq!(CLEANED.load(Ordering::SeqCst), 1, "the call left behind");
    let mut value = 0u8;
    assert_eq!(result(&mut block, identity, &mut value), S_OK);
    assert_eq!(value, 9);
    assert!(call(&mut block).is_none());

    // A call still in flight keeps its address, whatever the block holds.
    let mut block = fresh();
    assert_eq!(begin(&mut block, idle), S_OK);
    block = fresh();
    assert_eq!(begin(&mut block, left), E_INVALIDARG);
    XAsyncComplete(&mut block, E_ABORT, 0);
    assert!(call(&mut block).is_none());
}

#[test]
fn async_calls_complete_and_return_results() {
    let mut q = std::ptr::null();
    // Work on a thread pool, completion dispatched by hand.
    assert_eq!(XTaskQueueCreate(1, 0, &mut q), S_OK);
    let mut block = AsyncBlock {
        queue: q,
        context: std::ptr::null_mut(),
        callback: Some(completed),
        internal: [0; 4],
    };
    let identity = 0x1d as *const c_void;
    assert_eq!(
        XAsyncBegin(
            &mut block,
            42 as *mut c_void,
            identity,
            std::ptr::null(),
            Some(provider)
        ),
        S_OK
    );
    assert_eq!(XAsyncGetStatus(&mut block, true), S_OK);
    let mut size = 0;
    assert_eq!(XAsyncGetResultSize(&mut block, &mut size), S_OK);
    assert_eq!(size, 8);
    assert_eq!(COMPLETED.load(Ordering::SeqCst), 0, "completion is manual");
    assert!(XTaskQueueDispatch(q, COMPLETION, INFINITE));
    assert_eq!(COMPLETED.load(Ordering::SeqCst), 1);

    let mut value = 0u64;
    let mut small = 0u32;
    let out = (&mut small as *mut u32).cast();
    assert_eq!(
        XAsyncGetResult(&mut block, identity, 4, out, std::ptr::null_mut()),
        E_NOT_SUFFICIENT_BUFFER
    );
    let out = (&mut value as *mut u64).cast();
    let mut used = 0;
    assert_eq!(
        XAsyncGetResult(&mut block, identity, 8, out, &mut used),
        S_OK
    );
    assert_eq!((value, used), (42, 8));
    assert!(call(&mut block).is_none(), "the call ends with its result");
    XTaskQueueCloseHandle(q);
}

/// What a test sees of a block that a title reuses: its completion
/// routine begins the next call on the same block.
#[derive(Default)]
struct Reuse {
    completions: AtomicU32,
    next_begun: AtomicBool,
    next_worked: AtomicBool,
}

/// A block whose completion routine is [`begin_next`].
fn reused_block(queue: *const Queue, reuse: &Reuse) -> AsyncBlock {
    AsyncBlock {
        queue,
        context: std::ptr::from_ref(reuse).cast_mut().cast(),
        callback: Some(begin_next),
        internal: [0; 4],
    }
}

/// Begins a call without an identity.
fn begin(block: *mut AsyncBlock, context: *mut c_void, provider: Provider) -> HRESULT {
    let none = std::ptr::null();
    XAsyncBegin(block, context, none, none.cast(), Some(provider))
}

/// Begins the next call on the block the first time a call completes,
/// as a title that keeps one block for repeated calls does.
extern "system" fn begin_next(block: *mut AsyncBlock) {
    // SAFETY: the block is from `reused_block`, its `Reuse` still alive.
    let context = unsafe { (*block).context };
    // SAFETY: as above.
    let reuse = unsafe { &*context.cast::<Reuse>() };
    if reuse.completions.fetch_add(1, Ordering::SeqCst) == 0 {
        let hr = begin(block, context, next_call);
        reuse.next_begun.store(hr == S_OK, Ordering::SeqCst);
    }
}

/// The next call's provider: it never ends on its own, and notes being
/// asked to work.
extern "system" fn next_call(op: u32, data: *const ProviderData) -> HRESULT {
    // SAFETY: the runtime passes valid provider data; its context is
    // the test's `Reuse`.
    let reuse = unsafe { &*(*data).context.cast::<Reuse>() };
    if op == OP_DO_WORK {
        reuse.next_worked.store(true, Ordering::SeqCst);
        return E_PENDING;
    }
    S_OK
}

/// A provider that ends its call itself, in `DoWork` and on cancel, then
/// returns `S_OK`, as providers do.
extern "system" fn ends_itself(op: u32, data: *const ProviderData) -> HRESULT {
    // SAFETY: the runtime passes valid provider data.
    let block = unsafe { (*data).block };
    match op {
        OP_DO_WORK => XAsyncComplete(block, S_OK, 0),
        OP_CANCEL => XAsyncComplete(block, E_ABORT, 0),
        _ => {}
    }
    S_OK
}

#[test]
fn a_finished_calls_work_result_leaves_the_next_call_alone() {
    let mut q = std::ptr::null();
    // Work dispatched by hand; completion routines run where the call
    // completes, inside the provider's `DoWork`.
    assert_eq!(XTaskQueueCreate(0, 3, &mut q), S_OK);
    let reuse = Reuse::default();
    let mut block = reused_block(q, &reuse);
    assert_eq!(begin(&mut block, std::ptr::null_mut(), ends_itself), S_OK);
    assert_eq!(XAsyncSchedule(&mut block, 0), S_OK);
    assert!(XTaskQueueDispatch(q, WORK, 0));
    assert!(reuse.next_begun.load(Ordering::SeqCst));
    assert_eq!(XAsyncGetStatus(&mut block, false), E_PENDING);
    assert_eq!(reuse.completions.load(Ordering::SeqCst), 1);

    XAsyncCancel(&mut block);
    assert_eq!(XAsyncGetStatus(&mut block, false), E_ABORT);
    XTaskQueueCloseHandle(q);
}

/// A waiter's callback is submitted to its port when its handle is
/// signaled, once; an unregistered waiter submits nothing.
#[cfg(windows)]
#[test]
fn a_signaled_waiter_submits_its_callback() {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent};
    static RAN: AtomicUsize = AtomicUsize::new(0);
    extern "system" fn ran(context: *mut c_void, canceled: bool) {
        assert!(!canceled);
        RAN.fetch_add(context as usize, Ordering::SeqCst);
    }
    let mut q = std::ptr::null();
    assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
    // SAFETY: plain auto-reset events, closed below.
    let (event, other) = unsafe {
        (
            CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()),
            CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()),
        )
    };
    let (mut token, mut gone) = (0, 0);
    let (one, hundred) = (
        std::ptr::without_provenance_mut(1),
        std::ptr::without_provenance_mut(100),
    );
    assert_eq!(
        XTaskQueueRegisterWaiter(q, WORK, event, one, Some(ran), &mut token),
        S_OK
    );
    assert_eq!(
        XTaskQueueRegisterWaiter(q, WORK, other, hundred, Some(ran), &mut gone),
        S_OK
    );
    assert_ne!(token, gone);
    XTaskQueueUnregisterWaiter(q, gone);
    // SAFETY: our events.
    unsafe {
        SetEvent(event);
        SetEvent(other);
    }
    assert!(XTaskQueueDispatch(q, WORK, 5000));
    assert_eq!(RAN.load(Ordering::SeqCst), 1);
    // SAFETY: as above.
    unsafe { SetEvent(event) };
    assert!(!XTaskQueueDispatch(q, WORK, 50));
    assert_eq!(RAN.load(Ordering::SeqCst), 1);
    XTaskQueueUnregisterWaiter(q, token);
    let mut none = 0;
    assert_eq!(
        XTaskQueueRegisterWaiter(
            q,
            WORK,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            Some(ran),
            &mut none
        ),
        E_INVALIDARG
    );
    // SAFETY: our events, no longer waited on.
    unsafe {
        CloseHandle(event);
        CloseHandle(other);
    }
    XTaskQueueCloseHandle(q);
}

#[test]
fn a_canceled_call_leaves_the_next_call_alone() {
    let mut q = std::ptr::null();
    assert_eq!(XTaskQueueCreate(0, 3, &mut q), S_OK);
    let reuse = Reuse::default();
    let mut block = reused_block(q, &reuse);
    assert_eq!(begin(&mut block, std::ptr::null_mut(), ends_itself), S_OK);
    assert_eq!(XAsyncSchedule(&mut block, 0), S_OK);
    // The provider ends the call on cancel, before its work has run.
    XAsyncCancel(&mut block);
    assert!(reuse.next_begun.load(Ordering::SeqCst));
    assert_eq!(XAsyncGetStatus(&mut block, false), E_PENDING);
    // The canceled call's work is still queued; it runs nothing now.
    assert!(XTaskQueueDispatch(q, WORK, 0));
    assert!(!reuse.next_worked.load(Ordering::SeqCst));
    assert_eq!(XAsyncGetStatus(&mut block, false), E_PENDING);
    assert_eq!(reuse.completions.load(Ordering::SeqCst), 1);

    XAsyncCancel(&mut block);
    assert_eq!(XAsyncGetStatus(&mut block, false), E_ABORT);
    XTaskQueueCloseHandle(q);
}

#[test]
fn a_nonnegative_completion_still_returns_its_payload() {
    const S_FALSE: HRESULT = 1;
    extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data.
        let data = unsafe { &*data };
        match op {
            OP_BEGIN => XAsyncSchedule(data.block, 0),
            OP_DO_WORK => {
                XAsyncComplete(data.block, S_FALSE, 8);
                S_OK
            }
            OP_GET_RESULT => {
                // SAFETY: the caller checked eight bytes.
                unsafe { data.buffer.cast::<u64>().write(0x1234) };
                S_OK
            }
            _ => S_OK,
        }
    }
    let mut q = std::ptr::null();
    assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
    let mut block = AsyncBlock {
        queue: q,
        context: std::ptr::null_mut(),
        callback: None,
        internal: [0; 4],
    };
    let identity = 0x77 as *const c_void;
    assert_eq!(
        XAsyncBegin(&mut block, std::ptr::null_mut(), identity, std::ptr::null(), Some(provider)),
        S_OK
    );
    assert!(XTaskQueueDispatch(q, WORK, 0));
    assert_eq!(XAsyncGetStatus(&mut block, false), S_FALSE);
    let mut size = 0;
    assert_eq!(XAsyncGetResultSize(&mut block, &mut size), S_FALSE);
    assert_eq!(size, 8);
    let mut value = 0u64;
    let mut used = 0;
    assert_eq!(
        XAsyncGetResult(&mut block, identity, 8, (&mut value as *mut u64).cast(), &mut used),
        S_OK
    );
    assert_eq!((value, used), (0x1234, 8));
    assert!(call(&raw mut block).is_none(), "the call ends with its result");
    XTaskQueueCloseHandle(q);
}

#[test]
fn canceling_a_completed_call_leaves_it_alone() {
    static CANCELS: AtomicU32 = AtomicU32::new(0);
    extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data.
        let data = unsafe { &*data };
        match op {
            OP_BEGIN => {
                XAsyncComplete(data.block, S_OK, 1);
                S_OK
            }
            OP_CANCEL => {
                CANCELS.fetch_add(1, Ordering::SeqCst);
                S_OK
            }
            OP_GET_RESULT => {
                // SAFETY: the runtime checked one byte.
                unsafe { data.buffer.cast::<u8>().write(0x5a) };
                S_OK
            }
            _ => S_OK,
        }
    }
    let mut q = std::ptr::null();
    assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
    let mut block = AsyncBlock {
        queue: q,
        context: std::ptr::null_mut(),
        callback: None,
        internal: [0; 4],
    };
    let identity = 0x78 as *const c_void;
    assert_eq!(
        XAsyncBegin(
            &mut block,
            std::ptr::null_mut(),
            identity,
            std::ptr::null(),
            Some(provider),
        ),
        S_OK
    );
    assert_eq!(XAsyncGetStatus(&mut block, false), S_OK);
    XAsyncCancel(&mut block);
    assert_eq!(CANCELS.load(Ordering::SeqCst), 0);
    assert_eq!(XAsyncGetStatus(&mut block, false), S_OK);
    let mut byte = 0u8;
    let mut used = 0;
    assert_eq!(
        XAsyncGetResult(
            &mut block,
            identity,
            1,
            (&mut byte as *mut u8).cast(),
            &mut used,
        ),
        S_OK
    );
    assert_eq!((byte, used), (0x5a, 1));
    XTaskQueueCloseHandle(q);
}

#[test]
fn a_canceled_pending_call_cannot_complete_the_next_call_on_its_block() {
    extern "system" fn idle(_: u32, _: *const ProviderData) -> HRESULT {
        S_OK
    }
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let mut block = AsyncBlock {
        queue: std::ptr::null(),
        context: std::ptr::null_mut(),
        callback: None,
        internal: [0; 4],
    };
    let first = 0x91 as *const c_void;
    assert_eq!(
        pending_with(&mut block, first, move || {
            let _ = gate.recv();
            Ok(vec![1, 2])
        }),
        S_OK
    );
    XAsyncCancel(&mut block);
    assert_eq!(XAsyncGetStatus(&mut block, false), E_ABORT);

    // The title reuses the block for a new call, zeroed as new blocks are.
    block.internal = [0; 4];
    let second = 0x92 as *const c_void;
    assert_eq!(
        XAsyncBegin(
            &mut block,
            std::ptr::null_mut(),
            second,
            std::ptr::null(),
            Some(idle)
        ),
        S_OK
    );
    assert_eq!(XAsyncGetStatus(&mut block, false), E_PENDING);

    // The canceled call's work ends now: it must not finish the new call.
    assert!(release.send(()).is_ok());
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        XAsyncGetStatus(&mut block, false),
        E_PENDING,
        "the second call is still pending"
    );
    XAsyncComplete(&mut block, S_OK, 0);
}

#[test]
fn a_pending_call_hands_out_what_its_work_returns() {
    let mut block = AsyncBlock {
        queue: std::ptr::null(),
        context: std::ptr::null_mut(),
        callback: None,
        internal: [0; 4],
    };
    let identity = 0x93 as *const c_void;
    assert_eq!(
        pending_with(&mut block, identity, || Ok(vec![7, 8, 9])),
        S_OK
    );
    assert_eq!(XAsyncGetStatus(&mut block, true), S_OK);
    let mut size = 0;
    assert_eq!(XAsyncGetResultSize(&mut block, &mut size), S_OK);
    assert_eq!(size, 3);
    let mut out = [0u8; 3];
    assert_eq!(
        XAsyncGetResult(
            &mut block,
            identity,
            out.len(),
            out.as_mut_ptr().cast(),
            std::ptr::null_mut()
        ),
        S_OK
    );
    assert_eq!(out, [7, 8, 9]);
}

// Only the regression test's waiter has a paused cleanup to release.
thread_local! {
    static RESUME_CLEANUP: std::cell::Cell<Option<Arc<std::sync::Barrier>>> =
        const { std::cell::Cell::new(None) };
}

pub(super) fn resume_cleanup_if_waiting() {
    if let Some(resume) = RESUME_CLEANUP.take() {
        resume.wait();
    }
}

#[test]
fn status_waits_for_cleanup_to_publish_the_result() {
    use std::sync::Barrier;

    extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
        if op == OP_CLEANUP {
            // SAFETY: the test keeps the barrier alive until this thread joins.
            let gate = unsafe { &*(*data).context.cast::<Barrier>() };
            gate.wait(); // Tell the waiter cleanup has started.
            gate.wait(); // Wait for permission to finish cleanup.
        }
        S_OK
    }

    let gate = Arc::new(Barrier::new(2));
    let context = Arc::as_ptr(&gate).cast_mut().cast();
    let mut block = AsyncBlock {
        queue: std::ptr::null(),
        context: std::ptr::null_mut(),
        callback: None,
        internal: [0; 4],
    };
    assert_eq!(begin(&raw mut block, context, provider), S_OK);
    let address = (&raw mut block) as usize;
    let (poll, waited) = std::thread::scope(|scope| {
        scope.spawn(move || XAsyncComplete(address as *mut AsyncBlock, E_ABORT, 0));
        gate.wait();
        let poll = XAsyncGetStatus(address as *mut AsyncBlock, false);
        // Release cleanup once this thread has found the call to wait on.
        // If it misses, hold cleanup until after it reads the block's status.
        RESUME_CLEANUP.set(Some(gate.clone()));
        let result = XAsyncGetStatus(address as *mut AsyncBlock, true);
        resume_cleanup_if_waiting();
        (poll, result)
    });
    assert_eq!(poll, E_PENDING);
    assert_eq!(waited, E_ABORT);
}

#[test]
fn run_returns_the_work_result() {
    extern "system" fn work(_: *mut AsyncBlock) -> HRESULT {
        E_ABORT
    }
    let mut block = AsyncBlock {
        queue: std::ptr::null(),
        context: std::ptr::null_mut(),
        callback: None,
        internal: [0; 4],
    };
    assert_eq!(
        slot::<extern "system" fn(This, *mut AsyncBlock, Option<Work>) -> HRESULT>(0x30)(
            &OBJECT,
            &mut block,
            Some(work)
        ),
        S_OK
    );
    assert_eq!(XAsyncGetStatus(&mut block, true), E_ABORT);
}

#[test]
fn pool_callbacks_may_wait_for_each_other() {
    static SECOND: AtomicBool = AtomicBool::new(false);
    static FIRST: AtomicBool = AtomicBool::new(false);
    extern "system" fn waits(_: *mut c_void, _: bool) {
        let start = std::time::Instant::now();
        while !SECOND.load(Ordering::SeqCst) && start.elapsed().as_secs() < 5 {
            std::thread::yield_now();
        }
        FIRST.store(SECOND.load(Ordering::SeqCst), Ordering::SeqCst);
    }
    extern "system" fn releases(_: *mut c_void, _: bool) {
        SECOND.store(true, Ordering::SeqCst);
    }
    let mut q = std::ptr::null();
    assert_eq!(XTaskQueueCreate(1, 1, &mut q), S_OK);
    let none = std::ptr::null_mut();
    assert_eq!(
        XTaskQueueSubmitDelayedCallback(q, WORK, 0, none, Some(waits)),
        S_OK
    );
    assert_eq!(
        XTaskQueueSubmitDelayedCallback(q, WORK, 0, none, Some(releases)),
        S_OK
    );
    let start = std::time::Instant::now();
    while !FIRST.load(Ordering::SeqCst) && start.elapsed().as_secs() < 10 {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(FIRST.load(Ordering::SeqCst));
    XTaskQueueCloseHandle(q);
}

/// Waits up to 10 s for `done`.
fn eventually(done: impl Fn() -> bool) -> bool {
    let start = std::time::Instant::now();
    while !done() && start.elapsed().as_secs() < 10 {
        std::thread::sleep(Duration::from_millis(1));
    }
    done()
}

/// Workers started for a burst end once they have sat idle, and the
/// pool starts a new one for the next task.
#[test]
fn idle_pool_workers_end() {
    static PAUSE: Pool = Pool::new(4);
    static RAN: AtomicU32 = AtomicU32::new(0);
    let pause = || {
        Pooled::Job(Box::new(|| {
            std::thread::sleep(Duration::from_millis(20));
            RAN.fetch_add(1, Ordering::SeqCst);
        }))
    };
    for _ in 0..3 {
        PAUSE.submit(pause());
    }
    assert_eq!(lock(&PAUSE.state).workers, 3);
    assert!(eventually(|| RAN.load(Ordering::SeqCst) == 3));
    assert!(eventually(|| lock(&PAUSE.state).workers == 0));
    PAUSE.submit(pause());
    assert!(eventually(|| RAN.load(Ordering::SeqCst) == 4));
}

/// A burst that keeps the workers busy (and making progress) starts no
/// more of them than the cap.
#[test]
fn a_burst_starts_no_more_workers_than_the_cap() {
    static CAPPED: Pool = Pool::new(2);
    static NOW: AtomicU32 = AtomicU32::new(0);
    static MOST: AtomicU32 = AtomicU32::new(0);
    static RAN: AtomicU32 = AtomicU32::new(0);
    for _ in 0..40 {
        CAPPED.submit(Pooled::Job(Box::new(|| {
            let now = NOW.fetch_add(1, Ordering::SeqCst) + 1;
            MOST.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(2));
            NOW.fetch_sub(1, Ordering::SeqCst);
            RAN.fetch_add(1, Ordering::SeqCst);
        })));
    }
    assert!(eventually(|| RAN.load(Ordering::SeqCst) == 40));
    assert_eq!(MOST.load(Ordering::SeqCst), 2);
}

/// Past the cap, workers that all wait for a task still queued are a
/// stall: the pool starts one more, so the task runs.
#[test]
fn a_stalled_pool_grows_past_its_cap() {
    static CAPPED: Pool = Pool::new(2);
    static RELEASED: AtomicBool = AtomicBool::new(false);
    static WAITED: AtomicU32 = AtomicU32::new(0);
    for _ in 0..2 {
        CAPPED.submit(Pooled::Job(Box::new(|| {
            let start = std::time::Instant::now();
            while !RELEASED.load(Ordering::SeqCst) && start.elapsed().as_secs() < 10 {
                std::thread::sleep(Duration::from_millis(1));
            }
            if RELEASED.load(Ordering::SeqCst) {
                WAITED.fetch_add(1, Ordering::SeqCst);
            }
        })));
    }
    CAPPED.submit(Pooled::Job(Box::new(|| {
        RELEASED.store(true, Ordering::SeqCst)
    })));
    assert!(eventually(|| WAITED.load(Ordering::SeqCst) == 2));
    assert!(lock(&CAPPED.state).workers > 2, "started past the cap");
}

/// Delayed callbacks wait on the one timer thread and are delivered on
/// the pool, not on a thread each: on an immediate port each runs on
/// the thread that delivers it.
#[test]
fn delayed_callbacks_do_not_start_a_thread_each() {
    static THREADS: LazyLock<Mutex<std::collections::HashSet<std::thread::ThreadId>>> =
        LazyLock::new(Default::default);
    static RAN: AtomicU32 = AtomicU32::new(0);
    extern "system" fn note(_: *mut c_void, canceled: bool) {
        assert!(!canceled);
        lock(&THREADS).insert(std::thread::current().id());
        RAN.fetch_add(1, Ordering::SeqCst);
    }
    let mut q = std::ptr::null();
    // Immediate work and completion ports.
    assert_eq!(XTaskQueueCreate(3, 3, &mut q), S_OK);
    let none = std::ptr::null_mut();
    for _ in 0..200 {
        let hr = XTaskQueueSubmitDelayedCallback(q, WORK, 20, none, Some(note));
        assert_eq!(hr, S_OK);
    }
    assert!(eventually(|| RAN.load(Ordering::SeqCst) == 200));
    let threads = lock(&THREADS).len();
    assert!(
        threads <= POOL.cap() + 4,
        "{threads} threads for 200 callbacks"
    );
    XTaskQueueCloseHandle(q);
}

/// A dispatcher thread's loop, `while (XTaskQueueDispatch(queue, port,
/// INFINITE));`, ends when its queue is terminated: nothing can be
/// submitted to it any more, so nothing else would ever wake it.
#[test]
fn terminate_ends_a_waiting_dispatch() {
    static RAN: AtomicU32 = AtomicU32::new(0);
    extern "system" fn ran(_: *mut c_void, _: bool) {
        RAN.fetch_add(1, Ordering::SeqCst);
    }
    /// Dispatches `queue`'s work until a dispatch returns false, then
    /// says so.
    fn dispatcher(queue: *const Queue) -> std::sync::mpsc::Receiver<()> {
        let (done, ended) = std::sync::mpsc::channel();
        let queue = queue as usize;
        std::thread::spawn(move || {
            while XTaskQueueDispatch(queue as *const Queue, WORK, INFINITE) {}
            let _ = done.send(());
        });
        ended
    }
    let run_one = |queue, total| {
        let none = std::ptr::null_mut();
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(queue, WORK, 0, none, Some(ran)),
            S_OK
        );
        for _ in 0..500 {
            if RAN.load(Ordering::SeqCst) == total {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("callback {total} did not run");
    };
    let (long, short) = (Duration::from_secs(5), Duration::from_millis(200));
    let none = std::ptr::null_mut();

    // Two queues on the same manual ports.
    let (mut a, mut b) = (std::ptr::null(), std::ptr::null());
    assert_eq!(XTaskQueueCreate(0, 0, &mut a), S_OK);
    let (mut work, mut completion) = (std::ptr::null(), std::ptr::null());
    assert_eq!(XTaskQueueGetPort(a, WORK, &mut work), S_OK);
    assert_eq!(XTaskQueueGetPort(a, COMPLETION, &mut completion), S_OK);
    assert_eq!(XTaskQueueCreateComposite(work, completion, &mut b), S_OK);

    let ended = dispatcher(a);
    run_one(a, 1);
    // The other queue's end is not this one's: the wait goes on and
    // still runs what comes in.
    assert_eq!(XTaskQueueTerminate(b, false, none, None), S_OK);
    assert!(
        ended.recv_timeout(short).is_err(),
        "ended with another queue"
    );
    run_one(a, 2);
    // Its own queue's end is.
    assert_eq!(XTaskQueueTerminate(a, false, none, None), S_OK);
    assert!(
        ended.recv_timeout(long).is_ok(),
        "still waiting on a terminated queue"
    );
    // And a dispatch that starts after the end returns at once.
    assert!(!XTaskQueueDispatch(a, WORK, INFINITE));
    XTaskQueueCloseHandle(a);
    XTaskQueueCloseHandle(b);
}

#[test]
fn terminate_cancels_what_is_queued() {
    static TERMINATED: AtomicBool = AtomicBool::new(false);
    extern "system" fn terminated(_: *mut c_void) {
        TERMINATED.store(true, Ordering::SeqCst);
    }
    extern "system" fn note(context: *mut c_void, canceled: bool) {
        // SAFETY: the test passes a pointer to its flag.
        unsafe { *context.cast::<bool>() = canceled };
    }
    let mut q = std::ptr::null();
    assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
    let mut canceled = false;
    let flag = (&mut canceled as *mut bool).cast();
    assert_eq!(
        XTaskQueueSubmitDelayedCallback(q, WORK, 0, flag, Some(note)),
        S_OK
    );
    assert_eq!(
        XTaskQueueTerminate(q, true, std::ptr::null_mut(), Some(terminated)),
        S_OK
    );
    assert!(canceled && TERMINATED.load(Ordering::SeqCst));
    assert_eq!(
        XTaskQueueSubmitDelayedCallback(q, WORK, 0, flag, Some(note)),
        E_ABORT
    );
    XTaskQueueCloseHandle(q);
}

#[test]
fn terminate_cancels_delayed_callbacks() {
    static EVENTS: Mutex<Vec<&str>> = Mutex::new(Vec::new());
    extern "system" fn delayed(_: *mut c_void, canceled: bool) {
        lock(&EVENTS).push(if canceled { "canceled" } else { "ran" });
    }
    extern "system" fn terminated(_: *mut c_void) {
        lock(&EVENTS).push("terminated");
    }
    let mut q = std::ptr::null();
    assert_eq!(XTaskQueueCreate(1, 1, &mut q), S_OK);
    let none = std::ptr::null_mut();
    let hr = XTaskQueueSubmitDelayedCallback(q, WORK, 50, none, Some(delayed));
    assert_eq!(hr, S_OK);
    assert_eq!(XTaskQueueTerminate(q, true, none, Some(terminated)), S_OK);
    assert_eq!(*lock(&EVENTS), ["canceled", "terminated"]);
    // Its delay passes without it running.
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(*lock(&EVENTS), ["canceled", "terminated"]);
    XTaskQueueCloseHandle(q);
}

const LONG: Duration = Duration::from_secs(10);

/// A cancel on another thread while the provider's `DoWork` runs: the
/// call ends at once, but its cleanup (which frees the provider's
/// context) waits for `DoWork` to return.
#[test]
fn cleanup_waits_for_work_under_way() {
    use std::sync::mpsc::{Receiver, Sender, channel};
    struct Gate {
        entered: Sender<()>,
        go: Mutex<Receiver<()>>,
        cleaned: Sender<bool>,
        worked: AtomicBool,
    }
    extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data; its context
        // is the test's leaked `Gate`.
        let (data, gate) = unsafe { (&*data, &*(*data).context.cast::<Gate>()) };
        match op {
            OP_BEGIN => return XAsyncSchedule(data.block, 0),
            OP_DO_WORK => {
                gate.entered.send(()).unwrap();
                let _ = lock(&gate.go).recv();
                gate.worked.store(true, Ordering::SeqCst);
            }
            OP_CLEANUP => gate.cleaned.send(gate.worked.load(Ordering::SeqCst)).unwrap(),
            _ => {}
        }
        S_OK
    }
    let (entered, entered_rx) = channel();
    let (go, go_rx) = channel();
    let (cleaned, cleaned_rx) = channel();
    let gate: &'static Gate = Box::leak(Box::new(Gate {
        entered,
        go: Mutex::new(go_rx),
        cleaned,
        worked: AtomicBool::new(false),
    }));
    let mut q = std::ptr::null();
    assert_eq!(XTaskQueueCreate(1, 1, &mut q), S_OK);
    let mut block = AsyncBlock {
        queue: q,
        context: std::ptr::null_mut(),
        callback: None,
        internal: [0; 4],
    };
    let context = std::ptr::from_ref(gate).cast_mut().cast();
    assert_eq!(begin(&mut block, context, provider), S_OK);
    entered_rx.recv_timeout(LONG).unwrap();
    XAsyncCancel(&mut block);
    assert_eq!(XAsyncGetStatus(&mut block, false), E_ABORT);
    assert!(cleaned_rx.try_recv().is_err(), "cleaned up under DoWork");
    go.send(()).unwrap();
    assert!(cleaned_rx.recv_timeout(LONG).unwrap(), "cleaned up before DoWork returned");
    XTaskQueueCloseHandle(q);
}

/// Termination is complete, and its callback runs, only once callbacks
/// already running have returned, whether `XTaskQueueTerminate` waits
/// for that or returns first.
#[test]
fn terminate_completes_once_running_callbacks_return() {
    use std::sync::mpsc::{Receiver, Sender, channel};
    struct Hold {
        entered: Sender<()>,
        go: Mutex<Receiver<()>>,
        release: Sender<()>,
        events: Mutex<Vec<&'static str>>,
        done: Sender<()>,
    }
    fn hold(context: *mut c_void) -> &'static Hold {
        // SAFETY: the test's leaked `Hold`.
        unsafe { &*context.cast::<Hold>() }
    }
    /// Runs on the pool until let go.
    extern "system" fn holds(context: *mut c_void, _: bool) {
        let hold = hold(context);
        hold.entered.send(()).unwrap();
        let _ = lock(&hold.go).recv();
        lock(&hold.events).push("ran");
    }
    /// Queued on the manual port: terminating cancels it, which lets
    /// the held callback go while termination is under way.
    extern "system" fn releases(context: *mut c_void, canceled: bool) {
        let hold = hold(context);
        lock(&hold.events).push(if canceled { "canceled" } else { "released" });
        hold.release.send(()).unwrap();
    }
    extern "system" fn terminated(context: *mut c_void) {
        let hold = hold(context);
        lock(&hold.events).push("terminated");
        hold.done.send(()).unwrap();
    }
    for wait in [true, false] {
        let (entered, entered_rx) = channel();
        let (release, go) = channel();
        let (done, done_rx) = channel();
        let hold: &'static Hold = Box::leak(Box::new(Hold {
            entered,
            go: Mutex::new(go),
            release,
            events: Mutex::default(),
            done,
        }));
        let context = std::ptr::from_ref(hold).cast_mut().cast();
        let mut q = std::ptr::null();
        // Work on the pool, completion dispatched by hand.
        assert_eq!(XTaskQueueCreate(1, 0, &mut q), S_OK);
        let submit = |port, callback: Callback| {
            XTaskQueueSubmitDelayedCallback(q, port, 0, context, Some(callback))
        };
        assert_eq!(submit(WORK, holds), S_OK);
        entered_rx.recv_timeout(LONG).unwrap();
        assert_eq!(submit(COMPLETION, releases), S_OK);
        assert_eq!(XTaskQueueTerminate(q, wait, context, Some(terminated)), S_OK);
        if !wait {
            done_rx.recv_timeout(LONG).unwrap();
        }
        assert_eq!(*lock(&hold.events), ["canceled", "ran", "terminated"], "wait: {wait}");
        XTaskQueueCloseHandle(q);
    }
}

/// Composite queues share ports: terminating one cancels its own queued
/// callbacks, not the other's.
#[test]
fn terminate_leaves_other_queues_on_the_port_alone() {
    extern "system" fn note(context: *mut c_void, canceled: bool) {
        // SAFETY: the test passes a pointer to its counter.
        unsafe { *context.cast::<u32>() = if canceled { 2 } else { 1 } };
    }
    let (mut a, mut b) = (std::ptr::null(), std::ptr::null());
    assert_eq!(XTaskQueueCreate(0, 0, &mut a), S_OK);
    let (mut work, mut completion) = (std::ptr::null(), std::ptr::null());
    assert_eq!(XTaskQueueGetPort(a, WORK, &mut work), S_OK);
    assert_eq!(XTaskQueueGetPort(a, COMPLETION, &mut completion), S_OK);
    assert_eq!(XTaskQueueCreateComposite(work, completion, &mut b), S_OK);
    let (mut of_a, mut of_b) = (0u32, 0u32);
    let (to_a, to_b) = ((&raw mut of_a).cast(), (&raw mut of_b).cast());
    assert_eq!(XTaskQueueSubmitDelayedCallback(a, WORK, 0, to_a, Some(note)), S_OK);
    assert_eq!(XTaskQueueSubmitDelayedCallback(b, WORK, 0, to_b, Some(note)), S_OK);
    assert_eq!(XTaskQueueTerminate(b, false, std::ptr::null_mut(), None), S_OK);
    assert_eq!((of_a, of_b), (0, 2));
    assert!(XTaskQueueDispatch(a, WORK, 0));
    assert_eq!(of_a, 1);
    XTaskQueueCloseHandle(a);
    XTaskQueueCloseHandle(b);
}

/// A callback that terminates its own queue and asks to wait: it waits for
/// the queue's other callbacks, not itself, and returns after the
/// termination callback, as a waiting terminate does (libHttpClient's
/// TaskQueue.cpp would hang there instead).
#[test]
fn terminate_waiting_from_its_own_callback_returns() {
    struct Own {
        queue: usize,
        events: Mutex<Vec<&'static str>>,
        done: std::sync::mpsc::Sender<()>,
    }
    fn own(context: *mut c_void) -> &'static Own {
        // SAFETY: the test's leaked `Own`.
        unsafe { &*context.cast::<Own>() }
    }
    extern "system" fn terminates(context: *mut c_void, _: bool) {
        let own = own(context);
        let queue = own.queue as *const Queue;
        assert_eq!(XTaskQueueTerminate(queue, true, context, Some(terminated)), S_OK);
        lock(&own.events).push("returned");
    }
    extern "system" fn terminated(context: *mut c_void) {
        let own = own(context);
        lock(&own.events).push("terminated");
        own.done.send(()).unwrap();
    }
    let mut q = std::ptr::null();
    assert_eq!(XTaskQueueCreate(1, 1, &mut q), S_OK);
    let (done, done_rx) = std::sync::mpsc::channel();
    let own: &'static Own = Box::leak(Box::new(Own {
        queue: q as usize,
        events: Mutex::default(),
        done,
    }));
    let context = std::ptr::from_ref(own).cast_mut().cast();
    assert_eq!(XTaskQueueSubmitDelayedCallback(q, WORK, 0, context, Some(terminates)), S_OK);
    done_rx.recv_timeout(LONG).expect("the termination never completed");
    assert_eq!(*lock(&own.events), ["terminated", "returned"]);
    XTaskQueueCloseHandle(q);
}

/// Waits up to five seconds for `done`.
fn until(done: impl Fn() -> bool) -> bool {
    (0..5000).any(|_| {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
        false
    })
}

/// A composite queue shares its ports with the queue it was made from,
/// but ending it ends only its own work: its callback is canceled, and
/// the other queue's, waiting on the same manual port, runs when
/// dispatched.
#[test]
fn terminating_a_composite_queue_leaves_its_ports_other_queues_alone() {
    static EVENTS: Mutex<Vec<&str>> = Mutex::new(Vec::new());
    extern "system" fn first(_: *mut c_void, canceled: bool) {
        lock(&EVENTS).push(if canceled {
            "first canceled"
        } else {
            "first ran"
        });
    }
    extern "system" fn composite(_: *mut c_void, canceled: bool) {
        lock(&EVENTS).push(if canceled {
            "composite canceled"
        } else {
            "composite ran"
        });
    }
    let none = std::ptr::null_mut();
    let mut a = std::ptr::null();
    assert_eq!(XTaskQueueCreate(0, 0, &mut a), S_OK);
    let (mut work, mut done) = (std::ptr::null(), std::ptr::null());
    assert_eq!(XTaskQueueGetPort(a, WORK, &mut work), S_OK);
    assert_eq!(XTaskQueueGetPort(a, COMPLETION, &mut done), S_OK);
    let mut b = std::ptr::null();
    assert_eq!(XTaskQueueCreateComposite(work, done, &mut b), S_OK);
    assert_eq!(
        XTaskQueueSubmitDelayedCallback(a, WORK, 0, none, Some(first)),
        S_OK
    );
    assert_eq!(
        XTaskQueueSubmitDelayedCallback(b, WORK, 0, none, Some(composite)),
        S_OK
    );

    assert_eq!(XTaskQueueTerminate(b, true, none, None), S_OK);
    assert_eq!(*lock(&EVENTS), ["composite canceled"]);
    assert!(
        XTaskQueueDispatch(a, WORK, 0),
        "the other queue's callback is still queued"
    );
    assert_eq!(*lock(&EVENTS), ["composite canceled", "first ran"]);
    XTaskQueueCloseHandle(b);
    XTaskQueueCloseHandle(a);
}

/// Without `wait`, termination returns at once and its callback comes
/// later, after a callback still running on a pool thread has finished.
#[test]
fn the_termination_callback_waits_for_a_running_callback() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    static RELEASE: AtomicBool = AtomicBool::new(false);
    static EVENTS: Mutex<Vec<&str>> = Mutex::new(Vec::new());
    extern "system" fn work(_: *mut c_void, _: bool) {
        STARTED.store(true, Ordering::SeqCst);
        // (No assert here: a panic cannot leave a callback.)
        until(|| RELEASE.load(Ordering::SeqCst));
        lock(&EVENTS).push("work done");
    }
    extern "system" fn terminated(_: *mut c_void) {
        lock(&EVENTS).push("terminated");
    }
    let none = std::ptr::null_mut();
    let mut q = std::ptr::null();
    assert_eq!(XTaskQueueCreate(1, 1, &mut q), S_OK);
    assert_eq!(
        XTaskQueueSubmitDelayedCallback(q, WORK, 0, none, Some(work)),
        S_OK
    );
    assert!(until(|| STARTED.load(Ordering::SeqCst)));

    assert_eq!(XTaskQueueTerminate(q, false, none, Some(terminated)), S_OK);
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        lock(&EVENTS).is_empty(),
        "ended before its running callback"
    );
    RELEASE.store(true, Ordering::SeqCst);
    assert!(until(|| lock(&EVENTS).len() == 2));
    assert_eq!(*lock(&EVENTS), ["work done", "terminated"]);
    XTaskQueueCloseHandle(q);
}

/// With `wait`, termination returns only after its callback has run,
/// and that callback runs after the one still running.
#[test]
fn terminate_with_wait_returns_after_its_running_callback_and_its_end() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    static EVENTS: Mutex<Vec<&str>> = Mutex::new(Vec::new());
    extern "system" fn work(_: *mut c_void, _: bool) {
        STARTED.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(100));
        lock(&EVENTS).push("work done");
    }
    extern "system" fn terminated(_: *mut c_void) {
        lock(&EVENTS).push("terminated");
    }
    let none = std::ptr::null_mut();
    let mut q = std::ptr::null();
    assert_eq!(XTaskQueueCreate(1, 1, &mut q), S_OK);
    assert_eq!(
        XTaskQueueSubmitDelayedCallback(q, WORK, 0, none, Some(work)),
        S_OK
    );
    assert!(until(|| STARTED.load(Ordering::SeqCst)));

    assert_eq!(XTaskQueueTerminate(q, true, none, Some(terminated)), S_OK);
    assert_eq!(*lock(&EVENTS), ["work done", "terminated"]);
    XTaskQueueCloseHandle(q);
}

/// A callback that terminates its own queue and waits is not left
/// waiting for itself (the header says nothing of this case; it
/// returned before, and still does), and the end still comes.
#[test]
fn a_callback_may_terminate_its_own_queue_and_wait() {
    static EVENTS: Mutex<Vec<&str>> = Mutex::new(Vec::new());
    extern "system" fn terminated(_: *mut c_void) {
        lock(&EVENTS).push("terminated");
    }
    extern "system" fn work(queue: *mut c_void, _: bool) {
        let queue = queue.cast_const().cast::<Queue>();
        let hr = XTaskQueueTerminate(queue, true, std::ptr::null_mut(), Some(terminated));
        assert_eq!(hr, S_OK);
        lock(&EVENTS).push("returned");
    }
    let mut q = std::ptr::null();
    assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
    let context = q.cast_mut().cast();
    assert_eq!(
        XTaskQueueSubmitDelayedCallback(q, WORK, 0, context, Some(work)),
        S_OK
    );
    assert!(XTaskQueueDispatch(q, WORK, 0));
    assert_eq!(*lock(&EVENTS), ["terminated", "returned"]);
    XTaskQueueCloseHandle(q);
}
