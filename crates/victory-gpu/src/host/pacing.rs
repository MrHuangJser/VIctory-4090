//! Application intervals between successive meter calls, including unsuccessful presents.
use std::time::Duration;

#[derive(Default, Debug)]
pub(super) struct Window {
    pub intervals: u64,
    pub elapsed_ns: u128,
    pub over_60hz: u64,
    pub over_30hz: u64,
    pub attempts: u64,
    pub refused_attempts: u64,
    pub retried: u64,
    pub accepted: u64,
    pub status: u64,
    pub failed: u64,
}

impl Window {
    pub fn observe(&mut self, interval: Option<Duration>, first: i32, retry: Option<i32>) {
        if let Some(dt) = interval {
            let ns = dt.as_nanos();
            self.intervals += 1;
            self.elapsed_ns += ns;
            self.over_60hz += u64::from(ns * 60 > 1_000_000_000);
            self.over_30hz += u64::from(ns * 30 > 1_000_000_000);
        }
        self.attempts += 1 + u64::from(retry.is_some());
        self.refused_attempts += u64::from(first < 0) + u64::from(retry.is_some_and(|hr| hr < 0));
        self.retried += u64::from(retry.is_some());
        match retry.unwrap_or(first).cmp(&0) {
            std::cmp::Ordering::Equal => self.accepted += 1,
            std::cmp::Ordering::Greater => self.status += 1,
            std::cmp::Ordering::Less => self.failed += 1,
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/host/pacing.rs"]
mod tests;
