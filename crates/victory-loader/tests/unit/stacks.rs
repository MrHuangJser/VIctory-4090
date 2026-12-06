use super::*;

#[test]
fn another_threads_stack_unwinds_to_its_start() {
    let (tx, rx) = std::sync::mpsc::channel();
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let parked = std::thread::spawn(move || {
        // SAFETY: plain query.
        tx.send(unsafe { GetCurrentThreadId() }).unwrap();
        stop_rx.recv().ok();
    });
    let id = rx.recv().unwrap();
    // SAFETY: a thread of this process.
    let thread = unsafe {
        OpenThread(
            THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION,
            0,
            id,
        )
    };
    assert!(!thread.is_null());
    let (frames, _) = frames_of(thread);
    // Waiting in the kernel, several frames down from the thread start.
    assert!(frames.len() >= 3, "{frames:?}");
    assert!(start_of(thread) != 0);
    // SAFETY: opened above.
    unsafe { CloseHandle(thread) };
    dump_stacks();
    stop_tx.send(()).unwrap();
    parked.join().unwrap();
}

/// Times no `Duration` holds are left out instead of panicking the dump
/// thread (`from_secs_f64` panicked on `inf`); the rest come in order.
#[test]
fn schedules_skip_times_out_of_range() {
    let secs = |list| {
        schedule(list)
            .iter()
            .map(|d| d.as_secs_f64())
            .collect::<Vec<_>>()
    };
    assert_eq!(secs("30, 5,x,-2,inf,NaN,1e20"), [0.0, 5.0, 30.0]);
    assert!(schedule("").is_empty());
}
