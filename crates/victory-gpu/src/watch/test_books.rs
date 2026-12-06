/// What that runtime keeps in its books alone: address, bytes, and
/// where their pages are (0: nowhere, never read); apart from each other.
pub(crate) static IN_BOOKS: std::sync::Mutex<Vec<(usize, usize, usize)>> = std::sync::Mutex::new(Vec::new());

/// Its hooks: the views are [`IN_BOOKS`], read from their pages; it
/// makes none real itself.
pub(crate) fn books() {
    fn read_books(at: usize, to: *mut u8, len: usize) -> (bool, usize) {
        let views = IN_BOOKS.lock().unwrap_or_else(|e| e.into_inner());
        let readable = |view: &&(usize, usize, usize)| view.2 != 0 && (view.0..view.0 + view.1).contains(&at);
        if let Some(&(base, bytes, pages)) = views.iter().find(readable) {
            let n = (base + bytes - at).min(len);
            // SAFETY: the test's pages hold the view's bytes, and
            // its `to` as many as it asked for.
            unsafe { std::ptr::copy_nonoverlapping((pages + (at - base)) as *const u8, to, n) };
            return (true, n);
        }
        let next = views.iter().filter(|view| view.2 != 0).map(|view| view.0).filter(|&base| base > at).min();
        (false, next.map_or(len, |next| (next - at).min(len)))
    }
    super::use_soft_views(super::SoftViews {
        materialize: |_, _| false,
        fault: |_, _| false,
        read: read_books,
        read_wc: read_books,
        runs: |at, len| {
            let views = IN_BOOKS.lock().unwrap_or_else(|e| e.into_inner());
            let mut runs: Vec<(usize, usize)> = views
                .iter()
                .map(|&(base, bytes, _)| (base.max(at), (base + bytes).min(at + len)))
                .filter(|&(from, to)| from < to)
                .map(|(from, to)| (from, to - from))
                .collect();
            runs.sort_unstable();
            runs
        },
    });
}
