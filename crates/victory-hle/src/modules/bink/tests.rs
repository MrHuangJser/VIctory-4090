use super::*;

#[test]
fn mode_values() {
    let mode = |v: &str| parse_mode(Some(OsStr::new(v)));
    assert_eq!(parse_mode(None), Mode::Off);
    assert_eq!(mode(""), Mode::Off);
    assert_eq!(mode("0"), Mode::Off);
    assert_eq!(mode("1"), Mode::NotLooping);
    assert_eq!(mode("all"), Mode::All);
    assert_eq!(mode(" ALL "), Mode::All);
    assert_eq!(mode("yes"), Mode::Off);
}

static CALLS: AtomicUsize = AtomicUsize::new(0);
static CLOSED: AtomicUsize = AtomicUsize::new(0);

extern "system" fn dll_wait(_: *mut Movie, _: usize, _: usize, _: usize) -> usize {
    CALLS.fetch_add(1, Ordering::Relaxed);
    7
}
extern "system" fn dll_next(movie: *mut Movie, _: usize, _: usize, _: usize) -> usize {
    CALLS.fetch_add(1, Ordering::Relaxed);
    // SAFETY: the test's own movie.
    unsafe { (*movie).frame_num += 1 };
    0
}
extern "system" fn dll_close(_: *mut Movie, _: usize, _: usize, _: usize) -> usize {
    CLOSED.fetch_add(1, Ordering::Relaxed);
    0
}

fn movie(frames: u32, open_flags: u32) -> Box<Movie> {
    Box::new(Movie {
        width: 1920,
        height: 1080,
        frames,
        frame_num: 1,
        last_frame_num: 0,
        frame_rate: 30,
        frame_rate_div: 1,
        read_error: 0,
        open_flags,
    })
}

// The wrappers' state is global, so all of it in one test.
#[test]
fn skips_movies_and_passes_the_rest_through() {
    let bind = |mode, dll: &str, name: &str, f: Export| -> Export {
        let address = wrap_with(mode, dll, name, f as usize);
        // SAFETY: either `f` or a wrapper of the same type.
        unsafe { std::mem::transmute::<usize, Export>(address) }
    };
    let dll = "Bink2Scarlett.dll";
    // Other DLLs and exports that are not wrapped stay as they are.
    assert_eq!(wrap_with(Mode::Off, "game.dll", "BinkWait", 0x1000), 0x1000);
    assert_eq!(wrap_with(Mode::Off, dll, "BinkGetRects", 0x1000), 0x1000);
    assert_eq!(wrap_with(Mode::Off, dll, "BinkWait", 0), 0);

    // Bink exports are wrapped even when movies are not skipped.
    let wait = bind(Mode::Off, dll, "BinkWait", dll_wait);
    let next = bind(Mode::NotLooping, dll, "BinkNextFrame", dll_next);
    let close = bind(Mode::NotLooping, dll, "BinkClose", dll_close);
    let do_async = bind(Mode::NotLooping, dll, "BinkDoFrameAsyncMulti", dll_wait);
    // The same wrapper now serves the not-skipping mode.
    bind(Mode::NotLooping, dll, "BinkWait", dll_wait);
    assert_ne!(wait as usize, dll_wait as *const () as usize);
    // A second Bink DLL keeps its own exports.
    assert_eq!(
        wrap_with(Mode::NotLooping, "bink2other.dll", "BinkWait", 0x2000),
        0x2000
    );

    // A movie that plays once is on its last frame at its first wait,
    // and stays there; the DLL is not called until it is closed.
    let mut intro = movie(300, 0);
    let intro_ptr: *mut Movie = &mut *intro;
    assert_eq!(wait(intro_ptr, 0, 0, 0), 0);
    assert_eq!((intro.frame_num, intro.last_frame_num), (300, 300));
    assert_eq!(do_async(intro_ptr, 0, 0, 0), 1);
    assert_eq!(next(intro_ptr, 0, 0, 0), 0);
    assert_eq!(intro.frame_num, 300);
    assert_eq!(CALLS.load(Ordering::Relaxed), 0);

    // A looping one plays.
    let mut menu = movie(120, WILL_LOOP);
    let menu_ptr: *mut Movie = &mut *menu;
    assert_eq!(wait(menu_ptr, 0, 0, 0), 7);
    next(menu_ptr, 0, 0, 0);
    assert_eq!(menu.frame_num, 2);
    assert_eq!(CALLS.load(Ordering::Relaxed), 2);

    close(intro_ptr, 0, 0, 0);
    close(menu_ptr, 0, 0, 0);
    assert_eq!(CLOSED.load(Ordering::Relaxed), 2);
    assert!(movies().as_ref().unwrap().is_empty());

    // With `all`, looping movies are skipped too (decided per movie,
    // when it is first seen).
    bind(Mode::All, dll, "BinkWait", dll_wait);
    let mut menu = movie(120, WILL_LOOP);
    let menu_ptr: *mut Movie = &mut *menu;
    assert_eq!(wait(menu_ptr, 0, 0, 0), 0);
    assert_eq!(menu.frame_num, 120);
    close(menu_ptr, 0, 0, 0);
    // A null handle (a failed open) goes to the DLL.
    assert_eq!(wait(std::ptr::null_mut(), 0, 0, 0), 7);

    // With BinkPause bound, a skipped movie is paused when first seen,
    // and stays paused when the title resumes it.
    let pause = bind(Mode::All, dll, "BinkPause", dll_pause);
    let mut logo = movie(90, 0);
    let logo_ptr: *mut Movie = &mut *logo;
    assert_eq!(wait(logo_ptr, 0, 0, 0), 0);
    assert_eq!((PAUSES.load(Ordering::Relaxed), PAUSED.load(Ordering::Relaxed)), (1, 1));
    pause(logo_ptr, 0, 0, 0);
    assert_eq!((PAUSES.load(Ordering::Relaxed), PAUSED.load(Ordering::Relaxed)), (2, 1));
    close(logo_ptr, 0, 0, 0);

    // A structure that does not read as a movie is not written to.
    let mut odd = movie(90, 0);
    odd.width = 0;
    let odd_ptr: *mut Movie = &mut *odd;
    assert_eq!(wait(odd_ptr, 0, 0, 0), 7);
    assert_eq!(odd.frame_num, 1);
    assert_eq!(PAUSES.load(Ordering::Relaxed), 2);
    close(odd_ptr, 0, 0, 0);

    // Copies: a skipped movie's frame is not copied; another movie's
    // copy gets all eleven argument slots.
    let address = wrap_with(Mode::NotLooping, dll, "BinkCopyToBufferRect", dll_copy as *const () as usize);
    // SAFETY: the wrapper has `Copy`'s shape.
    let copy = unsafe { std::mem::transmute::<usize, Copy>(address) };
    let mut intro = movie(300, 0);
    assert_eq!(copy(&mut *intro, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10), 0);
    assert_eq!(COPIED.load(Ordering::Relaxed), 0);
    let mut menu = movie(120, WILL_LOOP);
    assert_eq!(copy(&mut *menu, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10), 55);
    assert_eq!(COPIED.load(Ordering::Relaxed), 1);
    close(&mut *intro, 0, 0, 0);
    close(&mut *menu, 0, 0, 0);
}

static COPIED: AtomicUsize = AtomicUsize::new(0);
#[allow(clippy::too_many_arguments)]
extern "system" fn dll_copy(
    _: *mut Movie,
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
    COPIED.fetch_add(1, Ordering::Relaxed);
    a + b + c + d + e + f + g + h + i + j
}

static PAUSES: AtomicUsize = AtomicUsize::new(0);
static PAUSED: AtomicUsize = AtomicUsize::new(9);
extern "system" fn dll_pause(_: *mut Movie, pause: usize, _: usize, _: usize) -> usize {
    PAUSES.fetch_add(1, Ordering::Relaxed);
    PAUSED.store(pause, Ordering::Relaxed);
    0
}
