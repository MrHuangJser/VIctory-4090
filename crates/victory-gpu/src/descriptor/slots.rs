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
    /// Reverse next-fit hint for permanent/long-lived 1-slot allocations
    /// (`alloc_back`), packing them at the tail so they never fragment
    /// contiguous multi-slot bump slabs in `[0..back)`.
    back_cursor: u32,
    /// Number of currently free slots (`0..=len`).
    free: u32,
    /// Shortest request length that found no contiguous free run since slots
    /// were last given back (`u32::MAX`: none).
    too_long: u32,
    /// One flag per slot (`true` = taken, `false` = free).
    taken: Vec<bool>,
}

/// Finds the first index `i` in `slice` where `slice[i..i + count]` are all
/// `false`, scanning 8 bytes per step on aligned/unaligned `u64` words.
#[inline]
fn find_free_run(slice: &[bool], count: usize) -> Option<usize> {
    let n = slice.len();
    if count == 0 || count > n {
        return None;
    }
    let mut i = 0usize;
    let mut run = 0usize;
    while i + 8 <= n {
        let w = u64::from_ne_bytes([
            u8::from(slice[i]),
            u8::from(slice[i + 1]),
            u8::from(slice[i + 2]),
            u8::from(slice[i + 3]),
            u8::from(slice[i + 4]),
            u8::from(slice[i + 5]),
            u8::from(slice[i + 6]),
            u8::from(slice[i + 7]),
        ]);
        if w == 0 {
            run += 8;
            if run >= count {
                return Some(i + 8 - run);
            }
            i += 8;
            continue;
        }
        // Fast-skip an all-taken 8-slot block (`0x0101_0101_0101_0101`).
        if w == 0x0101_0101_0101_0101 {
            run = 0;
            i += 8;
            continue;
        }
        for k in 0..8 {
            if slice[i + k] {
                run = 0;
            } else {
                run += 1;
                if run == count {
                    return Some(i + k + 1 - count);
                }
            }
        }
        i += 8;
    }
    while i < n {
        if slice[i] {
            run = 0;
        } else {
            run += 1;
            if run == count {
                return Some(i + 1 - count);
            }
        }
        i += 1;
    }
    None
}

impl DynamicSlots {
    /// Creates an allocator managing `len` initially free slots (`0..len`).
    pub(crate) fn new(len: u32) -> Self {
        Self {
            len,
            cursor: 0,
            back_cursor: len,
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
        let first = if let Some(rel) = find_free_run(&self.taken[cursor..end], count) {
            cursor + rel
        } else {
            let second_end = cursor.saturating_add(count - 1).min(end);
            if let Some(at) = find_free_run(&self.taken[..second_end], count) {
                at
            } else {
                self.too_long = self.too_long.min(n);
                return None;
            }
        };
        self.taken[first..first + count].fill(true);
        self.free -= n;
        self.cursor = ((first + count) % end) as u32;
        Some(first as u32)
    }

    /// Allocates a single long-lived slot from the tail of the dynamic range
    /// downward (`len - 1` toward `0`) without moving `cursor`. Keeps permanent
    /// or slowly-pruned entries (such as `shared_root_srvs`) packed at the top
    /// of the heap instead of punching 1-slot holes through contiguous
    /// 1024-slot `TLS_DYNAMIC_SLAB` regions.
    pub(crate) fn alloc_back(&mut self) -> Option<u32> {
        let end = self.taken.len();
        if end == 0 || self.free == 0 || 1 >= self.too_long {
            return None;
        }
        let start = (self.back_cursor as usize).min(end);
        let found = self.taken[..start]
            .iter()
            .rposition(|&t| !t)
            .or_else(|| self.taken[start..end].iter().rposition(|&t| !t).map(|i| start + i));
        let Some(at) = found else {
            self.too_long = 1;
            return None;
        };
        self.taken[at] = true;
        self.free -= 1;
        self.back_cursor = at as u32;
        Some(at as u32)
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
            let hi = end as u32;
            if hi > self.back_cursor {
                self.back_cursor = hi;
            }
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
#[path = "../../tests/unit/descriptor/slots.rs"]
mod tests;
