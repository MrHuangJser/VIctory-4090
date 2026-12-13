use super::*;

#[test]
fn watchdog_skips_before_first_present() {
    let mut state = WatchdogState::default();
    assert_eq!(state.poll(0, 0), None);
    assert_eq!(state.poll(20_000, 0), None);
    assert_eq!(state.poll(60_000, 0), None);
}

#[test]
fn watchdog_warns_after_15s_and_repeats_every_15s_until_present_advances() {
    let mut state = WatchdogState::default();
    assert_eq!(state.poll(1_000, 10), None);
    assert_eq!(state.poll(15_999, 10), None);
    assert_eq!(state.poll(16_000, 10), Some(15_000));
    // Does not spam before another 15 s elapse.
    assert_eq!(state.poll(21_000, 10), None);
    assert_eq!(state.poll(30_999, 10), None);
    // Repeats at +15 s.
    assert_eq!(state.poll(31_000, 10), Some(30_000));
    // Advancing present count resets stall tracking cleanly.
    assert_eq!(state.poll(32_000, 11), None);
    assert_eq!(state.poll(46_999, 11), None);
    assert_eq!(state.poll(47_000, 11), Some(15_000));
}

#[test]
fn lane_tracker_records_stage_elapsed_and_tid() {
    let lane = LaneTracker::new();
    assert_eq!(lane.snapshot(5_000), (0, 0, 0));
    lane.set_at(PresentStage::SwapchainPresent as u32, 10_000, 4242);
    assert_eq!(lane.snapshot(12_345), (PresentStage::SwapchainPresent as u32, 2_345, 4242));
    assert_eq!(PresentStage::name(PresentStage::SwapchainPresent as u32), "SwapchainPresent");
    assert_eq!(SubmitStage::name(SubmitStage::WaitSubmissionLock as u32), "WaitSubmissionLock");
    assert_eq!(SendStage::name(SendStage::WaitHeapRecords as u32), "WaitHeapRecords");
    assert_eq!(RelayStage::name(RelayStage::FetchWaitCopy as u32), "FetchWaitCopy");
}
