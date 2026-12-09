//! Shared half-open `[start, end)` byte-range coalescing helpers reused across
//! `victory-gpu` (`host`, `host::cross`, `list::thin`, `shadow`, `watch`).
//!
//! All hot-path helpers operate in place on caller-owned `Vec` scratch buffers
//! to avoid per-submission heap allocations.

/// Sorts and merges overlapping or adjacent `[start, end)` byte ranges in place.
/// Empty ranges (`start >= end`) are dropped.
#[inline]
#[allow(dead_code)]
pub(crate) fn merge_u64_ranges(ranges: &mut Vec<(u64, u64)>) {
    ranges.retain(|&(a, b)| a < b);
    if ranges.len() <= 1 {
        return;
    }
    ranges.sort_unstable_by_key(|&(a, _)| a);
    let mut write = 0usize;
    for read in 1..ranges.len() {
        let (a, b) = ranges[read];
        if a <= ranges[write].1 {
            if b > ranges[write].1 {
                ranges[write].1 = b;
            }
        } else {
            write += 1;
            ranges[write] = (a, b);
        }
    }
    ranges.truncate(write + 1);
}

/// Sorts and merges `[start, end)` `usize` ranges in place when separated by at
/// most `max_gap` bytes (pass `0` for strict overlapping/adjacent coalescing).
/// Empty ranges (`start >= end`) are dropped.
#[inline]
#[allow(dead_code)]
pub(crate) fn merge_usize_ranges_with_gap(ranges: &mut Vec<(usize, usize)>, max_gap: usize) {
    ranges.retain(|&(a, b)| a < b);
    if ranges.len() <= 1 {
        return;
    }
    ranges.sort_unstable_by_key(|&(a, _)| a);
    let mut write = 0usize;
    for read in 1..ranges.len() {
        let (a, b) = ranges[read];
        if a <= ranges[write].1.saturating_add(max_gap) {
            if b > ranges[write].1 {
                ranges[write].1 = b;
            }
        } else {
            write += 1;
            ranges[write] = (a, b);
        }
    }
    ranges.truncate(write + 1);
}

/// Returns whether a sorted, disjoint slice of `[start, end)` ranges overlaps `[from, to)`.
#[inline]
#[allow(dead_code)]
pub(crate) fn sorted_overlaps_u64(sorted: &[(u64, u64)], from: u64, to: u64) -> bool {
    if from >= to || sorted.is_empty() {
        return false;
    }
    let idx = sorted.partition_point(|&(_, end)| end <= from);
    idx < sorted.len() && sorted[idx].0 < to
}

#[cfg(test)]
#[path = "../tests/unit/range_util.rs"]
mod tests;
