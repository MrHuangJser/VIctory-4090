//! Next-fit contiguous allocator for a host descriptor heap's dynamic slots.
//!
//! Preserves exact next-fit cursor, wrap-around (without wrapping a single
//! contiguous run past the physical end), `free`, `too_long`, and release
//! semantics. (The legacy two-level bitmap path behind `VICTORY_SLOTS_BITMAP`
//! was removed because it caused blocky see-through character descriptor
//! corruption.)

/// Pure-Rust allocator for `0..len` contiguous dynamic descriptor slots.
pub(crate) struct DynamicSlots {
    /// Total number of allocatable slots (`0..len`).
    len: u32,
    /// Next-fit search cursor (`0..len`, or `0` when `len == 0`).
    cursor: u32,
    /// Number of currently free slots (`0..=len`).
    free: u32,
    /// Shortest request length that found no contiguous free run since slots
    /// were last given back (`u32::MAX`: none).
    too_long: u32,
    /// One flag per slot (`true` = taken, `false` = free).
    taken: Vec<bool>,
}

impl DynamicSlots {
    /// Creates an allocator managing `len` initially free slots (`0..len`).
    pub(crate) fn new(len: u32) -> Self {
        Self {
            len,
            cursor: 0,
            free: len,
            too_long: u32::MAX,
            taken: vec![false; len as usize],
        }
    }

    /// Number of free slots remaining.
    #[inline]
    pub(crate) fn free(&self) -> u32 {
        self.free
    }

    /// Whether relative slot `index` is currently taken (`None` if out of range).
    #[cfg_attr(not(any(feature = "diagnostics", test)), allow(dead_code))]
    #[inline]
    pub(crate) fn is_taken(&self, index: u32) -> Option<bool> {
        self.taken.get(index as usize).copied()
    }

    /// Allocates `n` contiguous free slots starting from the next-fit cursor,
    /// wrapping to `0` (extending past the cursor by `n - 1` so runs crossing
    /// the cursor are found, while never wrapping a single run past `len`).
    pub(crate) fn alloc(&mut self, n: u32) -> Option<u32> {
        let end = self.taken.len();
        if n == 0 || n > self.len || self.free < n || n >= self.too_long {
            return None;
        }
        let count = n as usize;
        let cursor = self.cursor as usize;
        let second_end = cursor.saturating_add(count - 1).min(end);
        let starts = (cursor..end).chain(0..second_end);
        let mut run = 0;
        let mut found = None;
        let mut last = usize::MAX;
        for at in starts {
            if at != last.wrapping_add(1) {
                run = 0;
            }
            last = at;
            run = if self.taken[at] { 0 } else { run + 1 };
            if run == count {
                found = Some(at + 1 - count);
                break;
            }
        }
        let Some(first) = found else {
            self.too_long = self.too_long.min(n);
            return None;
        };
        self.taken[first..first + count].fill(true);
        self.free -= n;
        self.cursor = ((first + count) % end) as u32;
        Some(first as u32)
    }

    /// Releases `n` slots starting at relative index `at`. Safe with
    /// overlapping, duplicate, zero-length, or out-of-range inputs. Returns
    /// the number of slots that were actually taken and freed.
    pub(crate) fn release(&mut self, at: u32, n: u32) -> u32 {
        if at >= self.len || n == 0 {
            return 0;
        }
        let end = (at as usize).saturating_add(n as usize).min(self.taken.len());
        let Some(slots) = self.taken.get_mut(at as usize..end) else {
            return 0;
        };
        let given = slots.iter().filter(|t| **t).count() as u32;
        if given > 0 {
            slots.fill(false);
            self.free += given;
            self.too_long = u32::MAX;
        }
        given
    }

    /// Releases a batch of `(at, n)` relative slot ranges in one pass.
    /// Produces the exact same state as calling [`Self::release`] on each
    /// range in order. Returns total slots freed.
    pub(crate) fn release_batch(&mut self, ranges: impl IntoIterator<Item = (u32, u32)>) -> u32 {
        ranges.into_iter().map(|(at, n)| self.release(at, n)).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::DynamicSlots;

    #[test]
    fn alloc_wrap_and_release_preserve_invariants() {
        let mut s = DynamicSlots::new(10);
        assert_eq!(s.free(), 10);
        assert_eq!(s.alloc(0), None);
        assert_eq!(s.alloc(11), None);
        assert_eq!(s.alloc(6), Some(0));
        assert_eq!(s.alloc(4), Some(6));
        assert_eq!(s.free(), 0);
        assert_eq!(s.alloc(1), None);
        assert_eq!(s.release(2, 4), 4);
        assert_eq!(s.free(), 4);
        assert_eq!(s.is_taken(1), Some(true));
        assert_eq!(s.is_taken(2), Some(false));
        assert_eq!(s.is_taken(10), None);
        assert_eq!(s.alloc(4), Some(2));
        assert_eq!(s.free(), 0);
    }

    #[test]
    fn noop_releases_preserve_too_long_watermark() {
        let mut s = DynamicSlots::new(64);
        for i in (0..64).step_by(8) {
            assert_eq!(s.alloc(4), Some(i));
            assert_eq!(s.alloc(4), Some(i + 4));
        }
        for i in (4..64).step_by(8) {
            assert_eq!(s.release(i, 4), 4);
        }
        assert_eq!(s.free(), 32);
        assert_eq!(s.alloc(16), None);
        assert_eq!(s.too_long, 16);

        assert_eq!(s.release(0, 0), 0);
        assert_eq!(s.release(64, 4), 0);
        assert_eq!(s.release(4, 4), 0);
        assert_eq!(s.release_batch([(0, 0), (4, 4), (64, 8)]), 0);
        assert_eq!(s.too_long, 16);

        assert_eq!(s.release(8, 4), 4);
        assert_eq!(s.too_long, u32::MAX);
    }
}
