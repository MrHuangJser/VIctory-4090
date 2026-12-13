use super::*;
use windows::Win32::System::Threading::INFINITE;

/// What goes ahead of and behind a submission says when it ran, by the
/// PC's own counter.
#[test]
fn a_submissions_times_are_the_pcs() {
    let Some(host) = host() else {
        return;
    };
    timeline_ready();
    let Some((ahead, behind)) = lists(5) else {
        return;
    };
    let sent = crate::timeline::ticks();
    {
        let mut submitted = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
        // Behind every submission published and not sent yet
        // (`VICTORY_SUBMIT_SPLIT`), whose fence values are lower.
        super::wait_sent();
        *submitted += 1;
        // SAFETY: closed lists; the fence and event are the host's, under
        // its lock.
        unsafe {
            host.queue.ExecuteCommandLists(&[Some(ahead), Some(behind)]);
            host.queue.Signal(&host.fence, *submitted).unwrap();
            host.fence.SetEventOnCompletion(*submitted, host.event).unwrap();
            WaitForSingleObject(host.event, INFINITE);
        }
    }
    let done = crate::timeline::ticks();
    let times = times(6);
    assert_eq!(times[4], (0, 0), "not run");
    let (from, to) = times[5];
    // (The two clocks agree to some tens of microseconds.)
    let near = 2_000;
    assert!(from <= to && from + near >= sent && to <= done + near, "{sent} {from} {to} {done}");
}
