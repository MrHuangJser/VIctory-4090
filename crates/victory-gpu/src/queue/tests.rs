use super::*;
use crate::object::slot;

#[test]
fn the_queue_table_has_room_after_its_last_method() {
    crate::object::assert_room::<QUEUE, 46>(&super::FUNCTIONS, 38);
}

#[test]
fn the_newer_queue_table_has_room_after_its_last_method() {
    crate::object::assert_room::<QUEUE, 46>(&super::NEWER_FUNCTIONS, 38);
}

/// Only rectangles inside the texture or the screen, with an area, are
/// kept: anything else (including what follows a caller's short prefix)
/// leaves the plane whole.
#[test]
fn present_rectangles_are_kept_only_when_they_make_sense() {
    assert_eq!(source_rect([0, 0, 1280, 720], 1920, 1080), Some([0, 0, 1280, 720]));
    assert_eq!(source_rect([0, 0, 1920, 1080], 1920, 1080), Some([0, 0, 1920, 1080]));
    for bad in [[0, 0, 1921, 1080], [0, 0, 1920, 1081], [-1, 0, 10, 10], [10, 0, 10, 10], [0, 10, 10, 5]] {
        assert_eq!(source_rect(bad, 1920, 1080), None, "{bad:?}");
    }
    assert_eq!(dest_rect([0.0, 0.0, 1.0, 1.0]), Some([0.0, 0.0, 1.0, 1.0]));
    assert_eq!(dest_rect([0.125, 0.0, 0.875, 1.0]), Some([0.125, 0.0, 0.875, 1.0]));
    for bad in [[0.0, 0.0, 1.5, 1.0], [-0.1, 0.0, 1.0, 1.0], [0.5, 0.0, 0.5, 1.0], [f32::NAN, 0.0, 1.0, 1.0]] {
        assert_eq!(dest_rect(bad), None, "{bad:?}");
    }
    assert_eq!(size_of::<RetailPlane>(), 72);
    assert_eq!(std::mem::offset_of!(RetailPlane, source_rects), 0x18);
    assert_eq!(std::mem::offset_of!(RetailPlane, destination), 0x20);
    assert_eq!(std::mem::offset_of!(RetailPlane, color_space), 0x28);
}

/// Both queue tables reach the console's last slot: `EnableLiveDebuggingX`
/// 0x120 and `WaitX` 0x128 fail as unwritten slots do instead of
/// jumping through what follows the table. The methods we answer sit
/// where the console's `ID3D12CommandQueue` puts them in the
/// newer layout.
#[test]
fn queue_tables_cover_every_console_slot() {
    // The newer table answers `WaitX` at 0x128 (`wait_x`).
    for (table, offsets) in [(&FUNCTIONS, &[0x120, 0x128][..]), (&NEWER_FUNCTIONS, &[0x120][..])] {
        for &offset in offsets {
            // SAFETY: an unwritten slot holds `object::missing`, which
            // takes no arguments.
            let f: extern "system" fn() -> HRESULT =
                unsafe { std::mem::transmute(table.0[offset / 8]) };
            assert_eq!(f(), object::E_NOTIMPL, "{offset:#x}");
        }
    }
    let at = |offset: usize| NEWER_FUNCTIONS.0[offset / 8];
    #[rustfmt::skip]
    let slots = [
        (0x08, object::add_ref as *const (), "AddRef"),
        (0x10, release as *const (), "Release"),
        (0x50, execute as *const (), "ExecuteCommandLists"),
        (0x80, signal as *const (), "Signal"),
        (0x88, wait as *const (), "Wait"),
        (0x90, timestamp_frequency as *const (), "GetTimestampFrequency"),
        (0xe0, desc as *const (), "GetDesc"),
        (0xf8, copy_page_mappings as *const (), "CopyPageMappingsBatchX"),
        (0x100, present as *const (), "PresentX"),
        (0x110, signal2_x as *const (), "Signal2X"),
        (0x118, execute_x as *const (), "ExecuteCommandLists2X"),
        (0x128, wait_x as *const (), "WaitX"),
    ];
    for (offset, method, name) in slots {
        assert_eq!(at(offset), method, "{name} at {offset:#x}");
    }
}

/// Where a queue's signal is: newer layouts have it two slots later.
/// Another test may switch layouts while this one runs, so the queue's
/// own table decides.
fn signal_slot(q: This) -> usize {
    // SAFETY: one of our queues; its first field is the table.
    let table = unsafe { *q.cast::<*const *const ()>() };
    if table == NEWER_FUNCTIONS.0.as_ptr() {
        0x80
    } else {
        0x70
    }
}

#[test]
fn a_queue_is_stuck_when_it_gave_up_nothing_between_presents() {
    let before: std::collections::HashMap<usize, u64> = [(1, 4), (2, 9)].into();
    let now = |q: usize| match q {
        1 => 4,  // stood still
        2 => 10, // moved
        _ => 0,  // held nothing at the last present
    };
    assert_eq!(stuck_since(&before, &[1, 2, 3], now), [1]);
}

/// Another queue's wait is kept across one present and run at the next;
/// a present on the queue that holds runs it at once.
#[cfg(windows)]
#[test]
fn a_present_keeps_another_queues_wait_for_one_frame() {
    let null = std::ptr::null();
    let desc = QueueDesc { kind: 0, priority: 0, flags: 0, nodes: 0 };
    let compute = QueueDesc { kind: 2, ..desc };
    let (mut presenting, mut other) = (null, null);
    assert_eq!(create(null, &desc, &QUEUE_IIDS[0], &mut presenting), S_OK);
    assert_eq!(create(null, &compute, &QUEUE_IIDS[0], &mut other), S_OK);
    let fence = || {
        let mut f = null;
        assert_eq!(crate::fence::create(null, 0, 0, &crate::fence::FENCE_IIDS[0], &mut f), S_OK);
        f
    };
    let (never, done) = (fence(), fence());
    let value = |f: This| slot::<extern "system" fn(This) -> u64>(f, 0x40)(f);
    let wait = slot::<extern "system" fn(This, This, u64) -> HRESULT>(other, signal_slot(other) + 8);
    let signal = slot::<extern "system" fn(This, This, u64) -> HRESULT>(other, signal_slot(other));

    // The other queue waits for a value nothing writes, then signals.
    assert_eq!(wait(other, never, 1), S_OK);
    assert_eq!(signal(other, done, 5), S_OK);
    assert_eq!(value(done), 0, "held behind the wait");
    release_at_present(presenting);
    assert_eq!(value(done), 0, "kept across one present");
    release_at_present(presenting);
    assert_eq!(value(done), 5, "run at the next");

    // Held on the presenting queue itself: run at that present.
    assert_eq!(wait(other, never, 1), S_OK);
    assert_eq!(signal(other, done, 6), S_OK);
    release_at_present(other);
    assert_eq!(value(done), 6);
}

#[test]
fn queue_signals_complete_at_once() {
    let null = std::ptr::null();
    let desc = QueueDesc {
        kind: 0,
        priority: 0,
        flags: 0,
        nodes: 0,
    };
    let mut q = null;
    assert_eq!(create(null, &desc, &QUEUE_IIDS[0], &mut q), S_OK);
    // SAFETY: the title reads the type at +0x10.
    assert_eq!(unsafe { q.cast::<u8>().add(0x10).cast::<u32>().read() }, 0);
    let mut fence = null;
    let fence_iid = &crate::fence::FENCE_IIDS[0];
    assert_eq!(
        crate::fence::create(null, 0, 0, fence_iid, &mut fence),
        S_OK
    );
    let signal = slot::<extern "system" fn(This, This, u64) -> HRESULT>(q, signal_slot(q));
    assert_eq!(signal(q, fence, 7), S_OK);
    assert_eq!(
        slot::<extern "system" fn(This) -> u64>(fence, 0x40)(fence),
        7
    );
    assert_eq!(slot::<extern "system" fn(This) -> u32>(q, 0x10)(q), 0);
}

/// The title's compute queue: `{COMPUTE, 0, pipe 1, queue 0}`.
#[test]
fn console_queues_are_created_as_on_pc() {
    let null = std::ptr::null();
    let desc = QueueDescX {
        kind: 2,
        flags: 0,
        engine_or_pipe: 1,
        queue: 0,
    };
    let mut q = null;
    assert_eq!(create_x(null, &desc, &QUEUE_IIDS[0], &mut q), S_OK);
    assert_eq!(queue(q).desc.kind, 2);
    let none = std::ptr::null();
    assert_eq!(create_x(null, none, &QUEUE_IIDS[0], &mut q), E_INVALIDARG);
}

#[test]
fn newer_queues_have_their_methods_two_slots_later() {
    let (old, new) = (queue_table(false), queue_table(true));
    assert_eq!(old[10], new[10]); // submission stays at 0x50
    assert_eq!(old[14], new[16]); // signal 0x70 → 0x80
    assert_eq!(old[30], new[32]); // present 0xf0 → 0x100
    assert_eq!(new[35], execute_x as *const ()); // 0x118
    // As the console's queue has them.
    assert_eq!(new[0x98 / 8], clock_calibration as *const ()); // GetClockCalibration
    assert_eq!(new[0xb8 / 8], suspend_x as *const ()); // SuspendX
    assert_eq!(new[0xc0 / 8], resume_x as *const ()); // ResumeX
    assert_eq!(new[37], wait_x as *const ()); // 0x128
}

/// A calibration reads both clocks; suspending and resuming a queue
/// succeed (the title calls SuspendX when it is suspended).
#[test]
fn calibration_and_suspension_are_answered() {
    let (mut gpu, mut cpu) = (0, 0);
    assert_eq!(
        clock_calibration(std::ptr::null(), &mut gpu, &mut cpu),
        S_OK
    );
    let mut later = 0;
    std::thread::sleep(std::time::Duration::from_millis(2));
    assert_eq!(
        clock_calibration(std::ptr::null(), &mut later, &mut cpu),
        S_OK
    );
    assert!(later > gpu);
    #[cfg(windows)]
    assert!(cpu > 0);
    assert_eq!(
        clock_calibration(std::ptr::null(), std::ptr::null_mut(), &mut cpu),
        E_INVALIDARG
    );
    assert_eq!(suspend_x(std::ptr::null(), 0), S_OK);
    assert_eq!(resume_x(std::ptr::null()), S_OK);
}

#[test]
fn a_pair_of_timestamps_shows_the_load_it_is_given() {
    let (start, end) = (0x000d_0419_6698, 0x000d_0419_6690);
    assert_eq!(as_loaded(5_000_000, end, 4_000_000) - as_loaded(5_000_000, start, 4_000_000), 4_000_000);
    assert_eq!(as_loaded(5_000_000, start, 0), 5_000_000);
    assert_eq!(as_loaded(5, start, 100), 1);
}

#[test]
fn a_copy_behind_the_list_takes_its_source() {
    let src = [1u8, 2, 3, 4, 5, 6, 7, 8];
    let mut dst = [0u8; 8];
    Written::From(src.as_ptr() as u64).write(dst.as_mut_ptr(), 8);
    assert_eq!(dst, src);
}

#[test]
fn timestamps_and_values_are_written() {
    let mut at = [0u64; 2];
    Written::Value(0x1_0000_0002).write(at.as_mut_ptr().cast(), 4);
    assert_eq!(at[0], 2);
    Written::GpuTimestamp.write(at[1..].as_mut_ptr().cast(), 8);
    let first = at[1];
    std::thread::sleep(std::time::Duration::from_millis(2));
    Written::GpuTimestamp.write(at[1..].as_mut_ptr().cast(), 8);
    assert!(at[1] > first);
}

fn new_queue() -> This {
    let null = std::ptr::null();
    let desc = QueueDesc { kind: 0, priority: 0, flags: 0, nodes: 1 };
    let mut q = null;
    assert_eq!(create(null, &desc, &QUEUE_IIDS[0], &mut q), S_OK);
    q
}

fn new_fence() -> This {
    let null = std::ptr::null();
    let mut f = null;
    assert_eq!(crate::fence::create(null, 0, 0, &crate::fence::FENCE_IIDS[0], &mut f), S_OK);
    f
}

/// The title's own release of an object (slot 2).
fn title_release(object: This) -> u32 {
    slot::<extern "system" fn(This) -> u32>(object, 0x10)(object)
}

/// How many references an object has now.
fn refs(object: This) -> u32 {
    let counted = crate::object::add_ref(object);
    title_release(object);
    counted - 1
}

/// The line whoever runs a
/// queue's commands holds outlives the queue, and is retired and off the
/// list when the queue is gone.
#[cfg(windows)]
#[test]
fn a_line_in_hand_outlives_its_queue_and_is_retired() {
    let q = new_queue();
    lock(&queue(q).held.commands).push(Held::Run(vec![], vec![]));
    register(q);
    register(q);
    let worker = {
        let waiting = lock(&WAITING);
        let mut matches = waiting.iter().filter(|(_, line)| Arc::ptr_eq(line, &queue(q).held));
        let line = matches.next().expect("registered").1.clone();
        assert!(matches.next().is_none(), "registered once");
        line
    };
    assert!(!worker.retired.load(Ordering::Acquire));
    assert_eq!(title_release(q), 0);
    assert!(worker.retired.load(Ordering::Acquire));
    assert!(!lock(&WAITING).iter().any(|(_, line)| Arc::ptr_eq(line, &worker)));
    assert!(matches!(&lock(&worker.commands)[..], [Held::Run(..)]), "what it held is still there to read");
}

/// A retired line is not run: what a thread that took the line before the
/// title released the queue finds is left where it is.
#[cfg(windows)]
#[test]
fn a_retired_line_is_not_run() {
    let q = new_queue();
    let gate = new_fence();
    wait(q, gate, 1);
    let line = queue(q).held.clone();
    assert_eq!(lock(&line.commands).len(), 1);
    crate::fence::set(gate, 1);
    line.retired.store(true, Ordering::Release);
    // The line is on the list still (the queue is not released): the wait
    // is met, but a retired line is not looked at.
    release_held(false);
    assert_eq!(lock(&line.commands).len(), 1, "left as it was");
    line.retired.store(false, Ordering::Release);
    release_held(false);
    assert!(lock(&line.commands).is_empty(), "run once it is not retired");
    assert_eq!(title_release(q), 0);
    title_release(gate);
}

/// A queued wait or
/// signal keeps its fence, whatever the title does with its own
/// reference, and lets it go when the command has run or the queue is
/// gone.
#[cfg(windows)]
#[test]
fn a_queued_wait_or_signal_keeps_its_fence() {
    let (q, gate, signalled) = (new_queue(), new_fence(), new_fence());
    assert_eq!(refs(gate), 1);
    assert_eq!(wait(q, gate, 1), S_OK);
    assert_eq!(refs(gate), 2, "the queue holds the fence it waits for");
    // The queue waits, so its signal is held behind the wait.
    assert_eq!(signal(q, signalled, 3), S_OK);
    assert_eq!(refs(signalled), 2, "and the fence it will signal");
    // The title lets go of the gate: the fence is still there to be read.
    assert_eq!(title_release(gate), 1);
    assert_eq!(crate::fence::completed(gate), 0);
    // The fence is reached (by the card, here by hand): the wait is
    // passed, the signal made, and both references let go.
    crate::fence::set(gate, 1);
    release_held(false);
    assert_eq!(crate::fence::completed(signalled), 3);
    assert_eq!(refs(signalled), 1, "the signal has run: only the title's");
    assert!(lock(&queue(q).held.commands).is_empty());
    title_release(signalled);
    title_release(q);

    // A queue released with a wait pending lets its fence go.
    let (q, gate) = (new_queue(), new_fence());
    assert_eq!(wait(q, gate, 1), S_OK);
    assert_eq!(refs(gate), 2);
    assert_eq!(title_release(q), 0);
    assert_eq!(refs(gate), 1, "the queue is gone and took its reference with it");
    title_release(gate);
}

/// The reference a queued command holds is another reference to the same
/// fence, which a clone and a place taker follow.
#[cfg(windows)]
#[test]
fn a_fence_reference_is_counted_and_cloned() {
    let f = new_fence();
    let held = crate::fence::FenceRef::retain(f);
    assert_eq!(held.as_this(), f);
    assert_eq!(refs(f), 2);
    let again = held.clone();
    assert_eq!(refs(f), 3);
    drop(again);
    drop(held);
    assert_eq!(refs(f), 1);
    let none = crate::fence::FenceRef::none();
    let _also = none.clone();
    drop(none);
    title_release(f);
}
