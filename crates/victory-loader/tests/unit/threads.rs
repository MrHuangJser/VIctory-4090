use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

/// A thread that counts in `ticks` until it ends; returns its thread id
/// when it has counted once.
fn busy(ticks: &'static AtomicU64) -> u32 {
    static ID: AtomicU32 = AtomicU32::new(0);
    ID.store(0, Ordering::SeqCst);
    std::thread::spawn(move || {
        // SAFETY: a plain query of the calling thread.
        let id = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
        ID.store(id, Ordering::SeqCst);
        loop {
            ticks.fetch_add(1, Ordering::SeqCst);
            std::thread::yield_now();
        }
    });
    while ticks.load(Ordering::SeqCst) == 0 {
        std::thread::yield_now();
    }
    ID.load(Ordering::SeqCst)
}

/// Whether `ticks` stays the same for a short time.
fn stopped(ticks: &AtomicU64) -> bool {
    let at = ticks.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(50));
    ticks.load(Ordering::SeqCst) == at
}

/// In a child process of the next test: ends the other threads but one
/// kept thread, and checks that a busy thread stopped and the kept one
/// did not.
#[test]
fn exit_child() {
    if std::env::var_os("VICTORY_EXIT_CHILD").is_none() {
        return;
    }
    static ENDS: AtomicU64 = AtomicU64::new(0);
    static KEPT: AtomicU64 = AtomicU64::new(0);
    busy(&ENDS);
    let kept = busy(&KEPT);
    super::end_other_threads(&[kept]);
    let ended = stopped(&ENDS);
    let still_running = !stopped(&KEPT);
    // The test harness's threads are gone too: leave at once.
    println!(
        "{} {}",
        if ended { "ENDED" } else { "STILL RUNNING" },
        if still_running { "KEPT" } else { "NOT KEPT" }
    );
    std::process::exit(0);
}

#[test]
fn exit_ends_the_other_threads_first() {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "threads::tests::exit_child", "--nocapture"])
        .env("VICTORY_EXIT_CHILD", "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && text.contains("ENDED KEPT"),
        "{text}"
    );
}
