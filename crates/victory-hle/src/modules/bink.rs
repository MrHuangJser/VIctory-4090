//! Skipping the title's Bink movies (`VICTORY_SKIP_BINK`). The title's own
//! Bink DLL stays loaded and opens every movie as before, but a movie that is
//! skipped is put on its last frame before its first one is shown and no
//! frame of it is decoded, so the title's own end-of-movie check ends it at
//! once. Off unless asked for: `1` skips the movies that do not loop (logos,
//! intros), `all` those that loop too (menu backgrounds, which then stay
//! dark).
//!
//! Only the exports a player loop calls on an open movie are wrapped; they
//! all take the movie first and at most three integer or pointer arguments,
//! so a wrapper passes all four argument registers on unchanged. Opening,
//! frame buffers, sound and the decoding threads go straight to the DLL,
//! except that a skipped movie is paused (`BinkPause`, if the title
//! imports it), which stops its sound. A structure that does not read as
//! the known movie header (another Bink version) is not skipped.
//! `BinkCopyToBuffer` and `BinkCopyToBufferRect` take more than four
//! arguments: they are wrapped with eleven slots ([`Copy`]), and a skipped
//! movie's frame is not copied.
//! shortcut: GPU frame paths (`BinkGetFrameBuffersInfo`, textures) are not
//! wrapped: a skipped movie's planes stay as the DLL left them.
//! Each movie is looked at once, on the first of these calls for it, when
//! its looping flag is final (`BinkSetWillLoop` may change it after opening).
//!
//! Imports bound by the loader are wrapped ([`SkipMovies`]): those of the
//! executable and its DLLs at startup (beneath the FidelityFX interposer,
//! which only looks at its own DLL), and those of DLLs the title loads
//! later. Bink exports looked up with `GetProcAddress` are wrapped too
//! (`modules::kernel`), whether the DLL was loaded by the host or mapped as
//! a title image. They are wrapped even when no movie is skipped, to tell
//! frame generation that a movie is being shown. Only the first Bink DLL's
//! export address can be wrapped; a second one is reported and left alone.
//!
//! Written by C-GDev (fork PR 613, 75fe122c; the idea from XCL PR #1053,
//! code written anew for VIctory's loader), as carried in
//! CuteBooty/victory-8gb; moved under `modules` for this tree.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use victory_loader::{ImportResolver, Provenance, Resolution};
use victory_pe::ImportSymbol;

/// Which movies are skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Mode {
    Off,
    /// Movies that play once.
    NotLooping,
    All,
}

fn parse_mode(value: Option<&OsStr>) -> Mode {
    let Some(value) = value.and_then(OsStr::to_str) else {
        return Mode::Off;
    };
    match value.trim() {
        "" | "0" => Mode::Off,
        "1" => Mode::NotLooping,
        v if v.eq_ignore_ascii_case("all") => Mode::All,
        v => {
            tracing::warn!(
                value = v,
                "VICTORY_SKIP_BINK: expected 1 or all; not skipping"
            );
            Mode::Off
        }
    }
}

/// The start of the player's movie structure (`HBINK` points at it).
#[repr(C)]
#[allow(dead_code)] // the layout; not every field is read
struct Movie {
    width: u32,
    height: u32,
    frames: u32,
    /// The frame shown now, from 1.
    frame_num: u32,
    last_frame_num: u32,
    frame_rate: u32,
    frame_rate_div: u32,
    read_error: u32,
    open_flags: u32,
}
const _: () = assert!(std::mem::offset_of!(Movie, open_flags) == 0x20);

/// `open_flags`: the movie starts over after its last frame.
const WILL_LOOP: u32 = 0x80;

/// The wrapped exports, in the order of [`WRAPPERS`].
const NAMES: [&str; 12] = [
    "BinkClose",
    "BinkWait",
    "BinkShouldSkip",
    "BinkDoFrame",
    "BinkDoFrameAsync",
    "BinkDoFrameAsyncMulti",
    "BinkDoFrameAsyncWait",
    "BinkNextFrame",
    "BinkGoto",
    "BinkPause",
    "BinkCopyToBuffer",
    "BinkCopyToBufferRect",
];
const CLOSE: usize = 0;
/// `BinkPause(movie, pause)`: a skipped movie is paused, so its sound stops.
const PAUSE: usize = 9;

type Export = extern "system" fn(*mut Movie, usize, usize, usize) -> usize;

const WRAPPERS: [Export; 10] = [
    close,
    wait,
    should_skip,
    do_frame,
    do_frame_async,
    do_frame_async_multi,
    do_frame_async_wait,
    next_frame,
    goto,
    pause,
];
/// The copies of a frame to the title's memory, wrapped with eleven
/// argument slots ([`Copy`]).
const COPIES: [Copy; 2] = [copy_to_buffer, copy_to_buffer_rect];

/// The DLL's own address of each wrapped export (0 until bound).
static ORIGINALS: [AtomicUsize; 12] = [const { AtomicUsize::new(0) }; 12];
/// The [`Mode`] the wrappers were bound with.
static MODE: AtomicU8 = AtomicU8::new(Mode::Off as u8);
/// Open movies seen so far, and whether each is skipped.
static MOVIES: Mutex<Option<HashMap<usize, bool>>> = Mutex::new(None);

/// The address an import of `dll!name` found at `address` is bound to: a
/// wrapper for a wrapped Bink export (whether or not movies are skipped).
pub fn wrap(dll: &str, name: &str, address: usize) -> usize {
    static FROM_ENV: OnceLock<Mode> = OnceLock::new();
    let mode = *FROM_ENV.get_or_init(|| {
        let mode = parse_mode(std::env::var_os("VICTORY_SKIP_BINK").as_deref());
        if mode != Mode::Off {
            tracing::info!(?mode, "Bink movies are skipped");
        }
        mode
    });
    wrap_with(mode, dll, name, address)
}

fn wrap_with(mode: Mode, dll: &str, name: &str, address: usize) -> usize {
    let is_bink = dll
        .get(..4)
        .is_some_and(|start| start.eq_ignore_ascii_case("bink"));
    if !is_bink || address == 0 {
        return address;
    }
    let Some(i) = NAMES.iter().position(|&n| n == name) else {
        return address;
    };
    // One Bink DLL: the wrappers call the first one's exports.
    let first = ORIGINALS[i].compare_exchange(0, address, Ordering::AcqRel, Ordering::Acquire);
    if first.is_err_and(|bound| bound != address) {
        tracing::warn!(dll, name, "a second Bink DLL: its movies are not skipped");
        return address;
    }
    MODE.store(mode as u8, Ordering::Relaxed);
    match WRAPPERS.get(i) {
        Some(&w) => w as usize,
        None => COPIES[i - WRAPPERS.len()] as usize,
    }
}

/// Calls the DLL's own export `i`.
fn forward(i: usize, movie: *mut Movie, a: usize, b: usize, c: usize) -> usize {
    let address = ORIGINALS[i].load(Ordering::Acquire);
    // SAFETY: only a wrapper calls this, and a wrapper is only bound once
    // its original is stored; every wrapped export has this shape (see the
    // module comment).
    let original: Export = unsafe { std::mem::transmute::<usize, Export>(address) };
    original(movie, a, b, c)
}

fn movies() -> std::sync::MutexGuard<'static, Option<HashMap<usize, bool>>> {
    MOVIES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether the start of a movie structure reads as `Movie` does: a size a
/// movie has, a frame count and a frame rate. Another Bink version's header
/// would not, and is then not written to.
fn plausible(m: &Movie) -> bool {
    (1..=16_384).contains(&m.width)
        && (1..=16_384).contains(&m.height)
        && (1..=10_000_000).contains(&m.frames)
        && m.frame_rate > 0
        && m.frame_rate_div > 0
}

/// Whether `movie` is skipped, deciding it the first time; a skipped movie
/// is (kept) on its last frame, and paused when first skipped (its sound
/// comes from the DLL's own thread, which frame skipping does not stop).
fn skipped(movie: *mut Movie) -> bool {
    if movie.is_null() {
        return false;
    }
    let mode = MODE.load(Ordering::Relaxed);
    let mut first = false;
    let skip = {
        let mut movies = movies();
        let movies = movies.get_or_insert_with(HashMap::new);
        *movies.entry(movie as usize).or_insert_with(|| {
            // SAFETY: the title passes the handle the DLL opened; it points at
            // the movie structure, which starts with `Movie`.
            let m = unsafe { &*movie };
            let looping = m.open_flags & WILL_LOOP != 0;
            // The movie is on screen from the first player call until BinkClose,
            // including skipped movies held on their last frame and long gaps
            // between wrapped calls. Keep frame generation off for all of it.
            victory_gpu::streamline::bink_movie_opened();
            if !plausible(m) {
                tracing::warn!(
                    width = m.width,
                    height = m.height,
                    frames = m.frames,
                    "a Bink movie whose structure is not the one known here (another Bink version?): not skipped"
                );
                return false;
            }
            let skip = mode != Mode::Off as u8 && (!looping || mode == Mode::All as u8);
            tracing::info!(width = m.width, height = m.height, frames = m.frames, looping, skip, "Bink movie");
            first = skip;
            skip
        })
    };
    if first && ORIGINALS[PAUSE].load(Ordering::Acquire) != 0 {
        // Not under our lock: the DLL may call back into the player.
        forward(PAUSE, movie, 1, 0, 0);
    }
    if skip {
        // SAFETY: as above; the title reads these fields, the DLL does not
        // run for this movie any more (except to close it).
        unsafe {
            let frames = (*movie).frames;
            (*movie).frame_num = frames;
            (*movie).last_frame_num = frames;
        }
        // A skipped movie is held on its last frame. The wrapper returns
        // before the normal Bink sign below, so without this the frame
        // generation gate's bounded idle lease would expire while the last
        // frame (and its letterbox borders) is still on screen.
        victory_gpu::streamline::note_bink_movie();
    }
    skip
}

extern "system" fn close(movie: *mut Movie, a: usize, b: usize, c: usize) -> usize {
    if movies()
        .as_mut()
        .is_some_and(|movies| movies.remove(&(movie as usize)).is_some())
    {
        victory_gpu::streamline::bink_movie_closed();
    }
    forward(CLOSE, movie, a, b, c)
}

/// Generates the wrapper of export `$i` (in [`NAMES`]): it answers
/// `$skipped` for a skipped movie and calls the DLL for any other.
macro_rules! wrapper {
    ($name:ident, $i:literal, $skipped:expr) => {
        extern "system" fn $name(movie: *mut Movie, a: usize, b: usize, c: usize) -> usize {
            if skipped(movie) {
                return $skipped;
            }
            // A movie frame is being shown or worked on: hold frame
            // generation off, even with VICTORY_SKIP_BINK=0.
            victory_gpu::streamline::note_bink_movie();
            forward($i, movie, a, b, c)
        }
    };
}

// No waiting for the frame's time; nothing to skip; decoding done at once
// (a started asynchronous decode is reported started and finished); no
// advancing or seeking off the last frame.
wrapper!(wait, 1, 0);
wrapper!(should_skip, 2, 0);
wrapper!(do_frame, 3, 0);
wrapper!(do_frame_async, 4, 1);
wrapper!(do_frame_async_multi, 5, 1);
wrapper!(do_frame_async_wait, 6, 1);
wrapper!(next_frame, 7, 0);
wrapper!(goto, 8, 0);

/// `BinkCopyToBuffer(movie, dest, pitch, height, x, y, flags)` and
/// `BinkCopyToBufferRect(movie, dest, pitch, height, x, y, src x, src y,
/// width, height, flags)`, taken with eleven argument slots: the longest,
/// so either goes through whole. A callee reads only the arguments it has
/// and the caller frees the stack (the x64 convention), so slots beyond a
/// call's are never a problem.
type Copy = extern "system" fn(*mut Movie, usize, usize, usize, usize, usize, usize, usize, usize, usize, usize) -> usize;

/// A frame of a skipped movie is never decoded: none is copied to the
/// title's memory (which keeps what it held, not the frame buffers' leftovers),
/// and the copy says it went well.
macro_rules! copy_wrapper {
    ($name:ident, $i:literal) => {
        #[allow(clippy::too_many_arguments)]
        extern "system" fn $name(
            movie: *mut Movie,
            a: usize,
            b: usize,
            c: usize,
            d: usize,
            e: usize,
            f: usize,
            g: usize,
            h: usize,
            i: usize,
            j: usize,
        ) -> usize {
            if skipped(movie) {
                return 0;
            }
            let address = ORIGINALS[$i].load(Ordering::Acquire);
            // SAFETY: bound once its original is stored; see `Copy`.
            let original: Copy = unsafe { std::mem::transmute::<usize, Copy>(address) };
            original(movie, a, b, c, d, e, f, g, h, i, j)
        }
    };
}
copy_wrapper!(copy_to_buffer, 10);
copy_wrapper!(copy_to_buffer_rect, 11);

/// `BinkPause(movie, pause)`: a skipped movie stays paused (the title may
/// resume it when its first frame would show); others go to the DLL.
extern "system" fn pause(movie: *mut Movie, a: usize, b: usize, c: usize) -> usize {
    if skipped(movie) {
        return forward(PAUSE, movie, 1, b, c);
    }
    forward(PAUSE, movie, a, b, c)
}

/// Resolves through `inner`, binding the title's Bink exports to the
/// wrappers above when `VICTORY_SKIP_BINK` asks for it.
pub struct SkipMovies<'a> {
    pub inner: &'a dyn ImportResolver,
}

impl ImportResolver for SkipMovies<'_> {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
        match (self.inner.resolve(dll, symbol), symbol) {
            (
                Resolution::Found {
                    address,
                    provenance: Provenance::Title,
                },
                ImportSymbol::Name { name, .. },
            ) => Resolution::Found {
                address: wrap(dll, name, address),
                provenance: Provenance::Title,
            },
            (found, _) => found,
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/modules/bink.rs"]
mod tests;
