use std::sync::Arc;

use super::*;
use crate::HleResolver;
use crate::HostPolicy;
use victory_loader::Provenance;
use victory_pe::ImportSymbol;

/// The eight entries after the table's first `old_len` (what it had
/// before they were added) are there, are all different and answer like
/// the table's unwritten ones: `E_NOTIMPL`, or 0 for a reading's.
fn assert_room<const N: usize>(table: &super::Table<N>, old_len: usize, reading: bool) {
    assert!(N >= old_len + 8, "{N} entries, {old_len} before");
    let spare = &table.0[old_len..old_len + 8];
    for (i, &entry) in spare.iter().enumerate() {
        assert!(!entry.is_null(), "entry {}", old_len + i);
        assert!(!spare[..i].contains(&entry), "entry {i} repeats");
        if reading {
            type Spare = extern "system" fn(*const std::ffi::c_void) -> usize;
            // SAFETY: a spare entry, which takes the object and returns a value.
            let spare: Spare = unsafe { std::mem::transmute(entry) };
            assert_eq!(spare(std::ptr::null()), 0);
        } else {
            type Spare = extern "system" fn(*const std::ffi::c_void) -> i32;
            // SAFETY: a spare entry, which takes the object and returns a result.
            let spare: Spare = unsafe { std::mem::transmute(entry) };
            assert_eq!(spare(std::ptr::null()), super::E_NOTIMPL);
        }
    }
}

#[test]
fn the_input_table_has_room_after_its_last_method() {
    assert_room(&super::INPUT, 22, false);
}

#[test]
fn the_device_table_has_room_after_its_last_method() {
    // 0xa0 is the last of the table, 21 entries.
    assert_room(&super::DEVICE, 21, false);
}

#[test]
fn the_reading_table_has_room_after_its_last_method() {
    assert_room(&super::READING, 25, true);
}

#[derive(Default)]
struct FakeHost {
    mouse: Option<MouseState>,
    pads: [Option<PadState>; PADS],
    overlay: PadState,
    lt_override: Option<f32>,
    rt_override: Option<f32>,
    seat: VehicleSeat,
    keys: Vec<KeyState>,
    rumble: Vec<(usize, u16, u16)>,
}

struct Fake(Arc<Mutex<FakeHost>>);

impl Source for Fake {
    fn mouse(&mut self) -> Option<MouseState> { self.0.lock().unwrap().mouse }
    fn pad_overlay(&mut self) -> PadState {
        self.0.lock().unwrap().overlay
    }
    fn overlay(&mut self, _pads: &[Option<PadState>; PADS], _keys: &[KeyState]) -> PadOverlay {
        let h = self.0.lock().unwrap();
        PadOverlay {
            pad: h.overlay,
            lt_override: h.lt_override,
            rt_override: h.rt_override,
            seat: h.seat,
        }
    }

    fn pad(&mut self, slot: usize) -> Option<PadState> {
        self.0.lock().unwrap().pads[slot]
    }
    fn keys(&mut self) -> Vec<KeyState> {
        self.0.lock().unwrap().keys.clone()
    }
    fn rumble(&mut self, slot: usize, low: u16, high: u16) {
        self.0.lock().unwrap().rumble.push((slot, low, high));
    }
}

fn fake() -> (&'static Hub, Arc<Mutex<FakeHost>>) {
    fake_with(false)
}

fn fake_with(one_pad: bool) -> (&'static Hub, Arc<Mutex<FakeHost>>) {
    let host = Arc::new(Mutex::new(FakeHost::default()));
    let hub = Hub::new(Box::new(Fake(Arc::clone(&host))), one_pad);
    hub.poll();
    (hub, host)
}

fn key(virtual_key: u8) -> KeyState {
    KeyState {
        scan_code: letter_position(virtual_key).unwrap_or(u32::from(virtual_key) + 0x100),
        virtual_key,
        ..Default::default()
    }
}

fn slot<F: Copy, T>(object: *const T, offset: usize) -> F {
    // SAFETY: our objects start with their table, which has the slot.
    let f = unsafe { *(*(object as *const *const *const ())).add(offset / 8) };
    // SAFETY: the caller names the slot's signature.
    unsafe { std::mem::transmute_copy(&f) }
}

/// Device callbacks seen: device index, current and previous status.
type Log = Mutex<Vec<(usize, u32, u32)>>;

extern "system" fn record(
    _token: u64,
    context: *mut c_void,
    device: *const Device,
    _timestamp: u64,
    current: u32,
    previous: u32,
) {
    // SAFETY: the test passes its log and one of the hub's devices.
    let (log, index) = unsafe { (&*(context as *const Log), (*device).index) };
    log.lock().unwrap().push((index, current, previous));
}

fn register(hub: &Hub, kind: u32, enumeration: u32, log: &Log) -> u64 {
    type Register = extern "system" fn(
        This,
        *const Device,
        u32,
        u32,
        u32,
        *mut c_void,
        Option<DeviceCallback>,
        *mut u64,
    ) -> HRESULT;
    let mut token = 0;
    let context = log as *const Log as *mut c_void;
    let register = slot::<Register, _>(&hub.object, 0x48);
    let hr = register(
        &hub.object,
        std::ptr::null(),
        kind,
        1,
        enumeration,
        context,
        Some(record),
        &mut token,
    );
    assert_eq!(hr, S_OK);
    assert_ne!(token, 0);
    token
}

fn result(hr: HRESULT, out: *const c_void) -> Result<*const Reading, HRESULT> {
    if hr == S_OK {
        Ok(out.cast())
    } else {
        assert!(out.is_null());
        Err(hr)
    }
}

fn current(hub: &Hub, kind: u32, device: usize) -> Result<*const Reading, HRESULT> {
    type Current = extern "system" fn(This, u32, *const Device, Out) -> HRESULT;
    let mut out = std::ptr::null();
    let hr = slot::<Current, _>(&hub.object, 0x20)(
        &hub.object,
        kind,
        &hub.devices[device],
        &mut out,
    );
    result(hr, out)
}

fn walk(hub: &Hub, offset: usize, from: *const Reading) -> Result<*const Reading, HRESULT> {
    type Walk = extern "system" fn(This, *const Reading, u32, *const Device, Out) -> HRESULT;
    let mut out = std::ptr::null();
    let device = reading(from).device;
    let hr =
        slot::<Walk, _>(&hub.object, offset)(&hub.object, from, GAMEPAD_KIND, device, &mut out);
    result(hr, out)
}

fn pad(reading: *const Reading) -> PadState {
    let mut state = PadState::default();
    let get =
        slot::<extern "system" fn(*const Reading, *mut PadState) -> bool, _>(reading, 0xb0);
    assert!(get(reading, &mut state));
    state
}

fn stamp(reading: *const Reading) -> (u64, u64) {
    let time = slot::<extern "system" fn(*const Reading) -> u64, _>(reading, 0x28);
    let sequence = slot::<extern "system" fn(*const Reading, u32) -> u64, _>(reading, 0x20);
    (time(reading), sequence(reading, GAMEPAD_KIND))
}

fn release(reading: *const Reading) {
    slot::<extern "system" fn(*const Reading) -> u32, _>(reading, 0x10)(reading);
}

#[test]
fn ordinal_one_resolves_to_create() {
    let r = HleResolver::new(HostPolicy::none());
    assert_eq!(
        r.classify("GameInput.dll", &ImportSymbol::Ordinal(1)),
        Some(Provenance::Hle)
    );
    assert_eq!(r.classify("GameInput.dll", &ImportSymbol::Ordinal(2)), None);
}

#[test]
fn mouse_readings_connect_and_disconnect_in_both_pad_modes() {
    for one_pad in [false, true] {
        let (hub, host) = fake_with(one_pad);
        let log = Log::default();
        register(hub, MOUSE_KIND, 2, &log);
        assert!(log.lock().unwrap().is_empty());
        let sample = MouseState { position_x: 30, position_y: -12, buttons: 1, ..Default::default() };
        host.lock().unwrap().mouse = Some(sample);
        hub.poll();
        let r = current(hub, MOUSE_KIND, MOUSE).unwrap();
        let mut got = MouseState::default();
        let get = slot::<extern "system" fn(*const Reading, *mut MouseState) -> bool, _>(r, 0x80);
        assert!(get(r, &mut got));
        assert_eq!(got, sample);
        assert!(!get(r, std::ptr::null_mut()));
        release(r);
        host.lock().unwrap().mouse = None;
        hub.poll();
        assert_eq!(current(hub, MOUSE_KIND, MOUSE), Err(DEVICE_DISCONNECTED));
        assert_eq!(*log.lock().unwrap(), [(MOUSE, STATUS_CONNECTED, 0), (MOUSE, 0, STATUS_CONNECTED)]);
    }
}

#[test]
fn mouse_motion_turns_the_right_stick() {
    let config = LookConfig { on: true, sens: 0.1, floor: 0.25, invert_y: false };
    let mut look = MouseLook::default();
    let at = |x, y, buttons| Some(MouseState { position_x: x, position_y: y, buttons, ..Default::default() });
    // The first sample only sets the reference.
    assert_eq!(look.pad(at(100, 100, 0), &config), PadState::default());
    // Right and up: stick right and up, past the floor; left button: right trigger.
    let p = look.pad(at(120, 90, 0b01), &config);
    assert!(p.right_x > 0.25 && p.right_y > 0.25, "{p:?}");
    assert_eq!((p.right_trigger, p.left_trigger), (1.0, 0.0));
    // The mouse at rest: the stick eases back to the middle.
    for _ in 0..20 { look.pad(at(120, 90, 0), &config); }
    let p = look.pad(at(120, 90, 0b10), &config);
    assert_eq!((p.right_x, p.right_y, p.left_trigger), (0.0, 0.0, 1.0));
    // No mouse (window not focused): nothing, and no jump when it comes back.
    assert_eq!(look.pad(None, &config), PadState::default());
    assert_eq!(look.pad(at(500, 500, 0), &config), PadState::default());
    // Switched off.
    let off = LookConfig { on: false, ..config };
    assert_eq!(MouseLook::default().pad(at(0, 0, 1), &off), PadState::default());
}

#[test]
fn mouse_motion_and_buttons_are_suppressed_while_settings_menu_is_open() {
    let mut mouse = MouseState::default();
    let active = apply_mouse_sample(&mut mouse, (12, -5), 0b11, false);
    assert_eq!(active, MouseState { position_x: 12, position_y: -5, buttons: 0b11, ..Default::default() });

    // Opening the F1 menu drops motion deltas and clears buttons while keeping position.
    let paused = apply_mouse_sample(&mut mouse, (40, 25), 0b01, true);
    assert_eq!(paused, MouseState { position_x: 12, position_y: -5, buttons: 0, ..Default::default() });

    // Closing the F1 menu resumes cleanly from the preserved position with no jump.
    let resumed = apply_mouse_sample(&mut mouse, (3, 4), 0b10, false);
    assert_eq!(resumed, MouseState { position_x: 15, position_y: -1, buttons: 0b10, ..Default::default() });
}

#[test]
fn pads_connect_report_and_disconnect() {
    let (hub, host) = fake();
    let log = Log::default();
    register(hub, GAMEPAD_KIND, 2, &log);
    // Blocking enumeration ran before registration returned: with no
    // host pad the keyboard's stand-in is the only one.
    assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);

    host.lock().unwrap().pads[1] = Some(PadState {
        buttons: A,
        left_x: 0.5,
        ..Default::default()
    });
    hub.poll();
    assert_eq!(
        log.lock().unwrap()[1..],
        [(1, STATUS_CONNECTED, 0), (FALLBACK, 0, STATUS_CONNECTED)]
    );

    let first = current(hub, GAMEPAD_KIND, 1).unwrap();
    assert_eq!(pad(first).buttons, A);
    assert_eq!(pad(first).left_x, 0.5);
    // No change, no new reading.
    hub.poll();
    let again = current(hub, GAMEPAD_KIND, 1).unwrap();
    assert_eq!(again, first);
    release(again);

    std::thread::sleep(Duration::from_millis(2));
    host.lock().unwrap().pads[1].as_mut().unwrap().buttons = B;
    hub.poll();
    let second = current(hub, GAMEPAD_KIND, 1).unwrap();
    assert_eq!(pad(second).buttons, B);
    let (t1, s1) = stamp(first);
    let (t2, s2) = stamp(second);
    assert!(t2 > t1 && s2 == s1 + 1);
    assert!(t2 <= now());

    // The title's edge check: previous of current, and back again.
    assert_eq!(walk(hub, 0x30, second), Ok(first));
    assert_eq!(walk(hub, 0x28, first), Ok(second));
    assert_eq!(walk(hub, 0x28, second), Err(READING_NOT_FOUND));
    assert_eq!(walk(hub, 0x30, first), Err(READING_NOT_FOUND));
    for r in [first, first, second, second] {
        release(r);
    }

    host.lock().unwrap().pads[1] = None;
    hub.poll();
    assert_eq!(
        log.lock().unwrap()[3..],
        [(1, 0, STATUS_CONNECTED), (FALLBACK, STATUS_CONNECTED, 0)]
    );
    assert_eq!(current(hub, GAMEPAD_KIND, 1), Err(DEVICE_DISCONNECTED));
    // The stand-in is back, at rest.
    let rest = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
    assert_eq!(pad(rest), PadState::default());
    release(rest);
}

/// A pad a receiver answers for while it is switched off comes back as a
/// success and an all-zero state. It is not a device the title can use:
/// counting it as one takes the keyboard's stand-in pad away, and the
/// title then waits for input from a pad nobody can press.
#[test]
fn an_all_zero_pad_is_not_a_device_the_title_can_use() {
    let (hub, host) = fake();
    let log = Log::default();
    register(hub, GAMEPAD_KIND, 2, &log);
    assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);

    // The receiver answers, the pad is off: still only the stand-in.
    host.lock().unwrap().pads[0] = Some(PadState::default());
    hub.poll();
    assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);

    // Its first input makes it a device.
    host.lock().unwrap().pads[0] = Some(PadState {
        buttons: A,
        ..Default::default()
    });
    hub.poll();
    assert_eq!(
        log.lock().unwrap()[1..],
        [(0, STATUS_CONNECTED, 0), (FALLBACK, 0, STATUS_CONNECTED)]
    );

    // At rest it stays connected: it has shown it is there.
    host.lock().unwrap().pads[0] = Some(PadState::default());
    hub.poll();
    assert_eq!(log.lock().unwrap().len(), 3);

    // The receiver stops answering: it goes, the stand-in returns.
    host.lock().unwrap().pads[0] = None;
    hub.poll();
    assert_eq!(
        log.lock().unwrap()[3..],
        [(0, 0, STATUS_CONNECTED), (FALLBACK, STATUS_CONNECTED, 0)]
    );
}

#[cfg(windows)]
#[test]
fn controller_prompts_unless_mouse_and_keyboard_is_on() {
    use super::{Controls, pads_only_for};
    assert!(pads_only_for(Controls::Auto, false), "AUTO with MOUSE AND KEYBOARD off");
    assert!(!pads_only_for(Controls::Auto, true), "AUTO with MOUSE AND KEYBOARD on");
    for mnk in [false, true] {
        assert!(pads_only_for(Controls::Gamepad, mnk));
        assert!(pads_only_for(Controls::DualSense, mnk));
        assert!(!pads_only_for(Controls::Keyboard, mnk));
    }
}

#[test]
fn keys_feed_the_keyboard_and_the_stand_in_pad() {
    let (hub, host) = fake();
    let log = Log::default();
    register(hub, KEYBOARD_KIND, 2, &log);
    assert_eq!(*log.lock().unwrap(), [(KEYBOARD, STATUS_CONNECTED, 0)]);

    let keys = vec![key(b'W'), key(0x0D), key(b'L'), key(b'C')];
    host.lock().unwrap().keys = keys.clone();
    hub.poll();
    let r = current(hub, KEYBOARD_KIND, KEYBOARD).unwrap();
    let count = slot::<extern "system" fn(*const Reading) -> u32, _>(r, 0x70);
    let state =
        slot::<extern "system" fn(*const Reading, u32, *mut KeyState) -> u32, _>(r, 0x78);
    assert_eq!(count(r), 4);
    let mut got = [KeyState::default(); 8];
    assert_eq!(state(r, 8, got.as_mut_ptr()), 4);
    assert_eq!(got[..4], keys[..]);
    release(r);

    let r = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
    assert_eq!(
        pad(r),
        PadState {
            buttons: A,
            left_y: 1.0,
            right_x: 1.0,
            right_trigger: 1.0,
            ..Default::default()
        }
    );
    release(r);
    // A keyboard reading is no gamepad reading.
    assert_eq!(current(hub, GAMEPAD_KIND, KEYBOARD), Err(READING_NOT_FOUND));
}

/// The platform refuses a reading-callback registration (measured on the
/// host's GameInput.dll: E_NOTIMPL, the token cleared), so a title that
/// checks the HRESULT falls back to polling instead of waiting for
/// callbacks this runtime never calls.
#[test]
fn a_reading_callback_registration_is_refused_like_the_platform_does() {
    let (hub, _host) = fake();
    type Register = extern "system" fn(
        This,
        *const c_void,
        u32,
        f32,
        *mut c_void,
        *const c_void,
        *mut u64,
    ) -> HRESULT;
    let register = slot::<Register, _>(&hub.object, 0x40);
    let mut token = 0xdead_beef_u64;
    assert_eq!(
        register(
            &hub.object,
            std::ptr::null(),
            0,
            0.0,
            std::ptr::null_mut(),
            std::ptr::null(),
            &mut token
        ),
        E_NOTIMPL
    );
    assert_eq!(token, 0, "the token is cleared");
}

#[test]
fn the_stand_in_pad_reads_letters_by_their_place() {
    // An AZERTY keyboard: the key above S is marked Z, the one left of S is Q.
    let at = |scan_code, virtual_key| KeyState { scan_code, virtual_key, ..Default::default() };
    let pad = fallback(&[at(0x11, b'Z'), at(0x1E, b'Q')]);
    assert_eq!((pad.left_x, pad.left_y, pad.left_trigger), (-1.0, 1.0, 0.0));
    // Its key marked W is in the bottom row, where the left trigger is; the one marked A is
    // the left shoulder's.
    let pad = fallback(&[at(0x2C, b'W'), at(0x10, b'A')]);
    assert_eq!((pad.left_x, pad.left_y, pad.left_trigger), (0.0, 0.0, 1.0));
    assert_eq!(pad.buttons, LEFT_SHOULDER);
    // A letter in none of the pad's places presses nothing (Dvorak's S, right of L).
    assert_eq!(fallback(&[at(0x27, b'S')]), PadState::default());
    // Keys that are no letters are the same on every layout.
    assert_eq!(fallback(&[at(0x1C, 0x0D)]).buttons, A);
}

#[test]
fn a_host_pad_feeds_the_one_pad_which_never_goes() {
    let (hub, host) = fake_with(true);
    let log = Log::default();
    register(hub, GAMEPAD_KIND, 2, &log);
    assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);
    let pad = |hub: &Hub| match &hub.state().slots[FALLBACK].history.back().unwrap().value {
        Value::Pad(p) => *p,
        _ => unreachable!(),
    };
    host.lock().unwrap().keys = vec![key(b'D')];
    hub.poll();
    assert_eq!(pad(hub).left_x, 1.0);
    // A pad is switched on, in any slot: its input arrives, beside the
    // keyboard's, and no device comes or goes.
    host.lock().unwrap().pads[2] = Some(PadState { buttons: A, left_y: -0.5, ..Default::default() });
    hub.poll();
    let p = pad(hub);
    assert_eq!((p.buttons, p.left_x, p.left_y), (A, 1.0, -0.5));
    let device: *const Device = &hub.devices[FALLBACK];
    set_rumble(device, &[1.0, 0.0, 0.0, 0.0]);
    assert_eq!(host.lock().unwrap().rumble, [(2, u16::MAX, 0)]);
    // And off again.
    host.lock().unwrap().pads[2] = None;
    host.lock().unwrap().keys.clear();
    hub.poll();
    assert_eq!(pad(hub), PadState::default());
    assert_eq!(log.lock().unwrap().len(), 1);
    assert!(!hub.state().slots[2].connected);
}

#[test]
fn async_enumeration_waits_for_the_poll_and_unregistering_stops_callbacks() {
    let (hub, host) = fake();
    let log = Log::default();
    let token = register(hub, GAMEPAD_KIND, ASYNC_ENUMERATION, &log);
    assert!(log.lock().unwrap().is_empty());
    hub.poll();
    assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);

    let unregister = slot::<extern "system" fn(This, u64, u64) -> bool, _>(&hub.object, 0x68);
    assert!(unregister(&hub.object, token, 5000));
    host.lock().unwrap().pads[0] = Some(PadState::default());
    hub.poll();
    assert_eq!(log.lock().unwrap().len(), 1);
}

#[test]
fn unregistering_waits_for_a_running_callback() {
    use std::sync::atomic::AtomicBool;
    static INSIDE: AtomicBool = AtomicBool::new(false);
    static LEAVE: AtomicBool = AtomicBool::new(false);
    static FROM_INSIDE: AtomicU32 = AtomicU32::new(0);
    extern "system" fn slow(
        token: u64,
        context: *mut c_void,
        _: *const Device,
        _: u64,
        _: u32,
        _: u32,
    ) {
        // From inside its own callback, unregistering fails at once.
        let unregister = slot::<extern "system" fn(This, u64, u64) -> bool, _>(context, 0x68);
        if !unregister(context.cast(), token, 0) {
            FROM_INSIDE.fetch_add(1, Ordering::SeqCst);
        }
        INSIDE.store(true, Ordering::SeqCst);
        while !LEAVE.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let (hub, host) = fake();
    type Register = extern "system" fn(
        This,
        *const Device,
        u32,
        u32,
        u32,
        *mut c_void,
        Option<DeviceCallback>,
        *mut u64,
    ) -> HRESULT;
    let register = slot::<Register, _>(&hub.object, 0x48);
    let mut token = 0;
    let context = (&raw const hub.object).cast_mut().cast();
    assert_eq!(
        register(&hub.object, std::ptr::null(), GAMEPAD_KIND, 1, 0, context, Some(slow), &mut token),
        S_OK
    );
    // A pad with input is a device: the registration's callback runs
    // when it connects.
    host.lock().unwrap().pads[1] = Some(PadState {
        buttons: A,
        ..Default::default()
    });
    let poller = std::thread::spawn(|| hub.poll());
    while !INSIDE.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(1));
    }
    let unregister = slot::<extern "system" fn(This, u64, u64) -> bool, _>(&hub.object, 0x68);
    assert!(!unregister(&hub.object, token, 5000), "times out while it runs");
    let leave = std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(50));
        LEAVE.store(true, Ordering::SeqCst);
    });
    let start = Instant::now();
    assert!(unregister(&hub.object, token, u64::MAX), "waits for it");
    assert!(start.elapsed() >= Duration::from_millis(40));
    assert_eq!(FROM_INSIDE.load(Ordering::SeqCst), 1);
    poller.join().unwrap();
    leave.join().unwrap();
}

#[test]
fn devices_are_found_by_id_and_rumble_reaches_the_host() {
    let (hub, host) = fake();
    host.lock().unwrap().pads[2] = Some(PadState::default());
    hub.poll();
    let device = &hub.devices[2] as *const Device;
    let info = slot::<extern "system" fn(*const Device) -> *const u8, _>(device, 0x18);
    // SAFETY: the info has the id at +0x20.
    let id = unsafe { *(info(device).add(0x20) as *const [u8; 32]) };
    assert_ne!(id, [0; 32]);

    type Find = extern "system" fn(This, *const [u8; 32], Out) -> HRESULT;
    let find = slot::<Find, _>(&hub.object, 0x80);
    let mut out = std::ptr::null();
    assert_eq!(find(&hub.object, &id, &mut out), S_OK);
    assert_eq!(out, device.cast());
    assert_eq!(find(&hub.object, &[1; 32], &mut out), DEVICE_NOT_FOUND);
    assert!(out.is_null());

    type Rumble = extern "system" fn(*const Device, *const [f32; 4]);
    let rumble = slot::<Rumble, _>(device, 0x50);
    rumble(device, &[0.5, 1.0, 1.0, 1.0]);
    rumble(&hub.devices[FALLBACK], &[1.0; 4]);
    rumble(device, std::ptr::null());
    assert_eq!(host.lock().unwrap().rumble, [(2, 32767, 65535), (2, 0, 0)]);
}

/// RegisterSystemButtonCallback (slot 0x50) takes six arguments: the button
/// filter comes before the context and the callback. It used to share the
/// five-argument keyboard-layout handler, so its fifth argument (the
/// title's callback) was taken for the token out: the token was written
/// over the title's callback instead of into the title's token.
#[test]
fn a_system_button_registration_writes_its_token_and_not_the_callback() {
    let (hub, _host) = fake();
    type Register = extern "system" fn(
        This,
        *const Device,
        u32,
        *mut c_void,
        *const c_void,
        *mut u64,
    ) -> HRESULT;
    let register = slot::<Register, _>(&hub.object, 0x50);
    // What a title's callback code would be: writable, so the old
    // handler's stray write is observable here instead of fatal.
    let callback = [0xa5u8; 8];
    let mut token = 0;
    let hr = register(
        &hub.object,
        std::ptr::null(),
        1,
        std::ptr::null_mut(),
        callback.as_ptr().cast(),
        &mut token,
    );
    assert_eq!(hr, S_OK);
    assert_ne!(token, 0, "the token out is written");
    assert_eq!(callback, [0xa5u8; 8], "the callback is not written over");
}

#[test]
fn shooter_keys_and_overlay_merge_into_pads() {
    let (hub, host) = fake_with(true);
    host.lock().unwrap().keys = vec![key(0x20), key(b'R'), key(0xA0), key(0xA2)];
    host.lock().unwrap().overlay = PadState {
        buttons: RIGHT_STICK,
        left_trigger: 1.0,
        right_trigger: 1.0,
        ..Default::default()
    };
    hub.poll();
    let r = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
    assert_eq!(
        pad(r),
        PadState {
            buttons: A | B | LEFT_STICK | RIGHT_STICK,
            left_trigger: 1.0,
            right_trigger: 1.0,
            ..Default::default()
        }
    );
    release(r);

    // Multi-pad mode also merges overlay onto the active first pad.
    let (hub2, host2) = fake_with(false);
    host2.lock().unwrap().pads[1] = Some(PadState {
        buttons: X,
        ..Default::default()
    });
    host2.lock().unwrap().overlay = PadState {
        right_trigger: 1.0,
        ..Default::default()
    };
    hub2.poll();
    let r2 = current(hub2, GAMEPAD_KIND, 1).unwrap();
    assert_eq!(pad(r2).buttons, X);
    assert_eq!(pad(r2).right_trigger, 1.0);
    release(r2);
}

#[test]
fn mouse_delta_shares_across_blending_cameras_in_same_tick() {
    CAPTURED.store(false, Ordering::SeqCst);
    RAW_DX.store(12, Ordering::SeqCst);
    RAW_DY.store(-7, Ordering::SeqCst);
    assert_eq!(take_mouse_delta_at(0x1000, 10_000), (0, 0));

    CAPTURED.store(true, Ordering::SeqCst);
    RAW_DX.store(24, Ordering::SeqCst);
    RAW_DY.store(-9, Ordering::SeqCst);
    assert_eq!(take_mouse_delta_at(0x1000, 20_000), (24, -9));
    // Second camera blending in the same tick gets the same delta.
    assert_eq!(take_mouse_delta_at(0x2000, 20_500), (24, -9));
    // Next frame for camera 1 consumes fresh delta (now 0).
    assert_eq!(take_mouse_delta_at(0x1000, 36_000), (0, 0));
    CAPTURED.store(false, Ordering::SeqCst);
}

#[test]
fn menu_and_pause_states_release_and_recapture_mouse() {
    assert!(should_capture_mouse(true, true, true, false));
    assert!(!should_capture_mouse(true, true, true, true));
    assert!(!should_capture_mouse(true, true, false, false));
    assert!(!should_capture_mouse(true, false, true, false));
    assert!(!should_capture_mouse(false, true, true, false));
}

#[test]
fn radial_wheel_cursor_selects_sectors_clamps_and_holds_steady() {
    let mut ws = WheelState::default();
    let ctx = |now_us| WheelStepCtx {
        now_us,
        ..Default::default()
    };
    // Opening frame initializes wheel state and ignores pre-open mouse deltas.
    assert_eq!(
        step_radial_wheel(&mut ws, true, 120, -80, 0.008, ctx(1_000)),
        RadialWheelOut::default()
    );
    assert!(ws.active && ws.cursor_initialized);

    // Small tremor inside deadzone stays neutral.
    assert_eq!(
        step_radial_wheel(&mut ws, true, 10, 0, 0.008, ctx(17_000)),
        RadialWheelOut::default()
    );

    // Moving right deflects to >= 0.90 on right_x.
    let out = step_radial_wheel(&mut ws, true, 80, 0, 0.008, ctx(33_000));
    assert!(
        out.right_x >= 0.90
            && out.right_y.abs() < 1e-5
            && out.lt_override.is_none()
            && out.rt_override.is_none(),
        "got {out:?}"
    );

    // Holding mouse still preserves the selected sector.
    let held = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(49_000));
    assert_eq!(held, out);

    // Overshooting far right clamps to unit disk so moving up-left switches without wind-up lag.
    let _ = step_radial_wheel(&mut ws, true, 500, 0, 0.008, ctx(65_000));
    assert!((ws.cx - 1.0).abs() < 1e-5);
    let up_left = step_radial_wheel(&mut ws, true, -160, -160, 0.008, ctx(81_000));
    assert!(
        up_left.right_x < 0.0 && up_left.right_y > 0.7,
        "expected upper-left switch, got {up_left:?}"
    );

    // Closing resets state completely.
    assert_eq!(
        step_radial_wheel(&mut ws, false, 50, 50, 0.008, ctx(97_000)),
        RadialWheelOut::default()
    );
    assert!(!ws.active && !ws.cursor_initialized && ws.cx == 0.0 && ws.cy == 0.0);
}

#[test]
fn radial_wheel_scroll_down_pulses_rt_and_up_pulses_lt_with_invert() {
    let mut ws = WheelState::default();
    let ctx = |now_us| WheelStepCtx {
        now_us,
        ..Default::default()
    };
    let _ = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(10_000));

    // Scroll down (delta < 0) -> RT (1.0), then Gap (0.0), then Idle (None).
    queue_wheel_scroll(&mut ws, -120, false);
    let p1 = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(20_000));
    assert_eq!((p1.lt_override, p1.rt_override), (None, Some(1.0)));
    assert_eq!(
        step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(50_000)).rt_override,
        Some(1.0)
    );
    // After >= 45ms -> Gap(0.0)
    assert_eq!(
        step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(70_000)).rt_override,
        Some(0.0)
    );
    // After >= 45ms gap -> Idle(None)
    let idle = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(120_000));
    assert_eq!((idle.lt_override, idle.rt_override), (None, None));

    // Scroll up (delta > 0) -> LT (1.0), invertible with invert=true -> RT (1.0).
    queue_wheel_scroll(&mut ws, 120, false);
    let up = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(130_000));
    assert_eq!((up.lt_override, up.rt_override), (Some(1.0), None));
    assert_eq!(
        step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(180_000)).lt_override,
        Some(0.0)
    );
    assert_eq!(
        step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(230_000)).lt_override,
        None
    );

    queue_wheel_scroll(&mut ws, -120, true);
    let inv = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(240_000));
    assert_eq!((inv.lt_override, inv.rt_override), (Some(1.0), None));
}

#[test]
fn radial_wheel_scroll_inserts_pre_release_when_trigger_held_by_throttle() {
    let mut ws = WheelState::default();
    let ctx_held = |now_us, engine_time_ms, pad_delivered_ts| WheelStepCtx {
        now_us,
        engine_time_ms: Some(engine_time_ms),
        pad_delivered_ts,
        base_lt: 0.0,
        base_rt: 1.0, // e.g. W held while driving
    };
    // Idle while W is held: no trigger override, throttle stays untouched.
    let idle = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(10_000, 100, 10_000));
    assert_eq!((idle.lt_override, idle.rt_override), (None, None));

    // Scroll down 2 notches while W is still held: PreRelease(0.0) -> Pulse(1.0) -> Gap(0.0) -> Pulse(1.0) -> Gap(0.0) -> Idle(None).
    queue_wheel_scroll(&mut ws, -240, false);
    let pre = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(20_000, 100, 10_000));
    assert_eq!(pre.rt_override, Some(0.0));
    // Still holding PreRelease until game both reads it and steps sim frame.
    let pre_wait = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(28_000, 100, 20_000));
    assert_eq!(pre_wait.rt_override, Some(0.0));

    // Game read PreRelease (ts=20_000) and sim frame advanced (100 -> 116): Pulse(1.0) begins.
    let pulse1 = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(36_000, 116, 20_000));
    assert_eq!(pulse1.rt_override, Some(1.0));
    // Before 45ms, even with sim advance + delivery, Pulse holds 1.0.
    let pulse1_early = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(60_000, 133, 36_000));
    assert_eq!(pulse1_early.rt_override, Some(1.0));
    // At 15 FPS (>= 45ms elapsed, e.g. 85ms, but sim frame still 116 or not delivered yet): Pulse STILL holds!
    let pulse1_slow = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(85_000, 116, 36_000));
    assert_eq!(pulse1_slow.rt_override, Some(1.0));
    // Once >= 45ms AND sim frame advanced AND delivered: Gap(0.0).
    let gap1 = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(90_000, 166, 36_000));
    assert_eq!(gap1.rt_override, Some(0.0));

    // Second notch skips PreRelease because Gap already held RT at 0.0.
    let pulse2 = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(140_000, 216, 90_000));
    assert_eq!(pulse2.rt_override, Some(1.0));
    let gap2 = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(190_000, 266, 140_000));
    assert_eq!(gap2.rt_override, Some(0.0));
    let done = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(240_000, 316, 190_000));
    assert_eq!(done.rt_override, None);
}

#[test]
fn radial_wheel_scroll_before_first_poll_does_not_pollute_cursor() {
    // Simulates `on_mouse_wheel` firing before first `step_radial_wheel` poll.
    let mut ws = WheelState {
        active: true,
        ..Default::default()
    };
    queue_wheel_scroll(&mut ws, -120, false);

    // Pre-open camera deltas (500, -300) must be discarded while queued scroll still pulses RT.
    let first = step_radial_wheel(
        &mut ws,
        true,
        500,
        -300,
        0.008,
        WheelStepCtx {
            now_us: 10_000,
            ..Default::default()
        },
    );
    assert_eq!(first.right_x, 0.0);
    assert_eq!(first.right_y, 0.0);
    assert_eq!(first.rt_override, Some(1.0));
    assert_eq!((ws.cx, ws.cy), (0.0, 0.0));
    assert!(ws.cursor_initialized);
}

#[test]
fn driver_vs_passenger_seat_remaps_throttle_pitch_and_mouse_buttons() {
    let keys = vec![key(b'W'), key(b'F'), key(0x20), key(0xA0), key(0xA2)];
    // On foot / passenger: W drives left_y, LShift/LCtrl press L3/R3.
    let on_foot = fallback_for_seat(&keys, VehicleSeat::None);
    assert_eq!(on_foot.left_y, 1.0);
    assert_eq!(on_foot.right_trigger, 0.0);
    assert_eq!(on_foot.buttons, A | LEFT_STICK | RIGHT_STICK);

    let passenger = fallback_for_seat(&keys, VehicleSeat::Passenger);
    assert_eq!(passenger, on_foot);

    // Driver: W/S -> RT/LT, disconnected from left_y; LShift/LCtrl -> left_y (+1/-1) with L3/R3 suppressed; F -> L3 horn kept.
    let driver = fallback_for_seat(&[key(b'W'), key(b'F'), key(0x20)], VehicleSeat::Driver);
    assert_eq!(driver.right_trigger, 1.0);
    assert_eq!(driver.left_trigger, 0.0);
    assert_eq!(driver.left_y, 0.0);
    assert_eq!(driver.buttons, A | LEFT_STICK);

    let driver_brake = fallback_for_seat(&[key(b'S'), key(0xA2)], VehicleSeat::Driver);
    assert_eq!(driver_brake.left_trigger, 1.0);
    assert_eq!(driver_brake.left_y, -1.0);
    assert_eq!(driver_brake.buttons, 0); // LCtrl -> R3 suppressed

    let driver_pitch = fallback_for_seat(&[key(0xA0), key(0xA1), key(0xA3)], VehicleSeat::Driver);
    assert_eq!(driver_pitch.left_y, 1.0);
    assert_eq!(driver_pitch.buttons, 0); // LShift/RShift -> L3 & RCtrl -> R3 suppressed

    // Driver mouse buttons when wheel closed: RMB -> LB, LMB -> RB, MMB -> R3.
    assert_eq!(
        overlay_mouse_mapping(VehicleSeat::Driver, false, true, true, true),
        (LEFT_SHOULDER | RIGHT_SHOULDER | RIGHT_STICK, 0.0, 0.0)
    );
    // Driver mouse buttons when wheel open: LB/RB and LT/RT stay unmapped.
    assert_eq!(
        overlay_mouse_mapping(VehicleSeat::Driver, true, true, true, false),
        (0, 0.0, 0.0)
    );
    // Passenger / None / AircraftPilot keep RMB -> LT, LMB -> RT.
    assert_eq!(
        overlay_mouse_mapping(VehicleSeat::Passenger, false, true, true, false),
        (0, 1.0, 1.0)
    );
    assert_eq!(
        overlay_mouse_mapping(VehicleSeat::None, false, true, false, true),
        (RIGHT_STICK, 0.0, 1.0)
    );
    assert_eq!(
        overlay_mouse_mapping(VehicleSeat::AircraftPilot, false, true, true, true),
        (RIGHT_STICK, 1.0, 1.0)
    );

    // AircraftPilot keeps stock VIctory flight mapping: W/S -> left_y pitch, Z/C -> LT/RT, Shift/Ctrl -> L3/R3.
    let pilot = fallback_for_seat(&keys, VehicleSeat::AircraftPilot);
    assert_eq!(pilot, on_foot);
    let pilot_pitch_down = fallback_for_seat(
        &[key(b'S'), key(b'Z'), key(b'C')],
        VehicleSeat::AircraftPilot,
    );
    assert_eq!(pilot_pitch_down.left_y, -1.0);
    assert_eq!(pilot_pitch_down.left_trigger, 1.0);
    assert_eq!(pilot_pitch_down.right_trigger, 1.0);
}

#[test]
fn state_poll_applies_trigger_overrides_over_held_throttle() {
    let (hub, host) = fake_with(true);
    {
        let mut h = host.lock().unwrap();
        h.seat = VehicleSeat::Driver;
        h.keys = vec![key(b'W')];
        h.rt_override = Some(0.0);
        h.lt_override = Some(1.0);
    }
    hub.poll();
    let r = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
    let p = pad(r);
    assert_eq!(p.right_trigger, 0.0);
    assert_eq!(p.left_trigger, 1.0);
    assert_eq!(p.left_y, 0.0);
    release(r);
}

#[test]
fn effective_base_triggers_matches_one_pad_and_multi_pad_poll_rules() {
    let keys = vec![key(b'W')];
    let pad0 = PadState::default();
    let pads_with_real = [Some(pad0), None, None, None];
    let no_pads = [None, None, None, None];

    // one_pad=true merges keyboard driver W -> rt=1.0 even with a real pad idle.
    assert_eq!(
        effective_base_triggers(true, &pads_with_real, &keys, VehicleSeat::Driver, 0.0, 0.0),
        (0.0, 1.0)
    );
    // one_pad=false with a real pad uses the real pad (0.0), avoiding false PreRelease stalls.
    assert_eq!(
        effective_base_triggers(false, &pads_with_real, &keys, VehicleSeat::Driver, 0.0, 0.0),
        (0.0, 0.0)
    );
    // one_pad=false with no real pad uses fallback_for_seat (W -> rt=1.0).
    assert_eq!(
        effective_base_triggers(false, &no_pads, &keys, VehicleSeat::Driver, 0.0, 0.0),
        (0.0, 1.0)
    );
}

#[test]
fn padtape_live_parses_commands_auto_neutralizes_and_advances_on_done() {
    let dir = std::env::temp_dir().join(format!("victory-padtape-live-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let tape = dir.join("pilot.padtape");
    let cmd = dir.join("pilot.padtape.cmd");
    let ack = dir.join("pilot.padtape.cmd.ack");
    let _ = std::fs::remove_file(&cmd);
    let _ = std::fs::remove_file(&ack);

    assert_eq!(padtape::parse_live_command("done"), Some(padtape::LiveCommand::Done));
    assert_eq!(padtape::parse_live_command("1 500 0x4 NaN 0 0 0 0 0"), None);
    let parsed = padtape::parse_live_command("7 800 0x20 1.5 -0.2 -2.0 0.75 0.5 -0.25").unwrap();
    assert_eq!(
        parsed,
        padtape::LiveCommand::Hold {
            seq: 7,
            duration_ms: 800,
            pad: PadState {
                buttons: 0x20,
                left_trigger: 1.0,
                right_trigger: 0.0,
                left_x: -1.0,
                left_y: 0.75,
                right_x: 0.5,
                right_y: -0.25,
            },
        }
    );

    let script = "0 0 0 0 0 0 0 0 0\nlive\n0 0 4 0 0 0 0 0 0\n";
    let mut replay = padtape::Replay::new(script, tape.as_os_str());
    let p0 = replay.advance(0);
    assert_eq!(p0[0], Some(PadState::default()));

    // Issue a 500ms forward walk command and verify ack + auto-neutral.
    std::fs::write(&cmd, "1 500 0 0 0 0.0 0.8 0.25 0.0").unwrap();
    let p1 = replay.advance(50);
    assert_eq!(p1[0].unwrap().left_y, 0.8);
    assert_eq!(p1[0].unwrap().right_x, 0.25);
    assert_eq!(std::fs::read_to_string(&ack).unwrap(), "1");

    // Still active before 550ms.
    let p2 = replay.advance(500);
    assert_eq!(p2[0].unwrap().left_y, 0.8);

    // Auto-neutralized at 550ms without needing a second command.
    let p3 = replay.advance(550);
    assert_eq!(p3[0], Some(PadState::default()));

    // Transition out of live into the trailing scripted step on `done`.
    std::fs::write(&cmd, "done").unwrap();
    let p4 = replay.advance(600);
    assert_eq!(p4[0].unwrap().buttons, 0x4);
    assert!(!cmd.exists());

    // `play <file>` splices an external recorded macro and shifts trailing steps after it.
    let macro_file = dir.join("spawn_test.padtape");
    let rx_half = 0.5_f32.to_bits();
    std::fs::write(
        &macro_file,
        format!("0 0 0 0 0 0 0 {rx_half:x} 0\n190 0 0 0 0 0 0 0 0\n"),
    )
    .unwrap();
    let mut replay2 = padtape::Replay::new(script, tape.as_os_str());
    let _ = replay2.advance(0);
    std::fs::write(&cmd, format!("play {}", macro_file.display())).unwrap();
    let pm0 = replay2.advance(100);
    assert_eq!(pm0[0].unwrap().right_x, 0.5);
    assert_eq!(std::fs::read_to_string(&ack).unwrap(), "play");
    // Macro neutralizes at 100 + 0x190 (= 500ms); trailing button 0x4 runs at 100 + 0x190 + 100 (= 600ms).
    let pm1 = replay2.advance(500);
    assert_eq!(pm1[0], Some(PadState::default()));
    let pm2 = replay2.advance(600);
    assert_eq!(pm2[0].unwrap().buttons, 0x4);

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[test]
fn skip_xinput_allows_xbox_pad_coexistence_under_native_mnk() {
    // Native mouse & keyboard (VICTORY_MNK=1, default VICTORY_NATIVE_MOUSE=1): XInput stays active.
    assert!(!skip_xinput(Controls::Auto, true, true));
    assert!(!skip_xinput(Controls::Gamepad, true, true));
    // Legacy non-native MNK emulator (VICTORY_MNK=1, VICTORY_NATIVE_MOUSE=0): XInput skipped.
    assert!(skip_xinput(Controls::Auto, true, false));
    assert!(skip_xinput(Controls::Gamepad, true, false));
    // MNK disabled: XInput active in Auto/Gamepad regardless of native_mouse flag.
    assert!(!skip_xinput(Controls::Auto, false, false));
    assert!(!skip_xinput(Controls::Auto, false, true));
    // Explicit DualSense-only or Keyboard-only always skips XInput.
    assert!(skip_xinput(Controls::DualSense, false, true));
    assert!(skip_xinput(Controls::DualSense, true, true));
    assert!(skip_xinput(Controls::Keyboard, false, true));
    assert!(skip_xinput(Controls::Keyboard, true, true));
}

#[test]
fn script_mute_json_parser_checks_top_level_boolean() {
    use super::script_mute::parse_input_muted;

    assert_eq!(parse_input_muted(r#"{"input_muted":true}"#), Some(true));
    assert_eq!(
        parse_input_muted(r#"{"p_nw":true, "input_muted" : true , "v_model":5}"#),
        Some(true)
    );
    assert_eq!(parse_input_muted(r#"{"input_muted":false}"#), Some(false));
    assert_eq!(parse_input_muted(r#"{"input_muted":"true"}"#), Some(false));
    assert_eq!(parse_input_muted(r#"{"not_input_muted":true}"#), Some(false));
    assert_eq!(parse_input_muted(r#"{"input_muted":true_story}"#), Some(false));
    // Nested objects and escaped string literals must not trigger top-level mute.
    assert_eq!(parse_input_muted(r#"{"nested":{"input_muted":true}}"#), Some(false));
    assert_eq!(parse_input_muted(r#"{"label":"\"input_muted\":true"}"#), Some(false));
    // Last top-level occurrence wins.
    assert_eq!(
        parse_input_muted(r#"{"input_muted":true,"input_muted":false}"#),
        Some(false)
    );
    assert_eq!(
        parse_input_muted(r#"{"input_muted":false,"input_muted":true}"#),
        Some(true)
    );
    // Truncated/unbalanced JSON returns None so mid-write reads preserve prior state and retry.
    assert_eq!(parse_input_muted(r#"{"input_muted""#), None);
    assert_eq!(parse_input_muted(r#"{"input_muted":tru"#), None);
    assert_eq!(parse_input_muted(r#"""#), None);
    assert_eq!(parse_input_muted(""), None);
}

#[cfg(windows)]
#[test]
fn private_menu_owns_input_only_in_its_title_process() {
    // This process normally owns one title. Isolate the one-time binding
    // from other tests and deliberately supply a conflicting legacy path.
    const CHILD: &str = "VICTORY_TEST_BUILTIN_WATCHER";
    let Some(root) = std::env::var_os(CHILD) else {
        let home = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "modules::gameinput::tests::private_menu_owns_input_only_in_its_title_process"])
            .env(CHILD, home.path())
            .env("VICTORY_SCRIPT_RUNTIME_DIR", home.path().join("legacy"))
            .output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    };
    let root = std::path::PathBuf::from(root);
    let folder = root.join("scripts/.data");
    let state = folder.join("menu.json");
    std::fs::create_dir_all(&folder).unwrap();
    assert_eq!(victory_gpu::hotkeys::host(), (0x75, 0x77));
    super::bind_trainer_storage(&root).unwrap();
    assert!(super::bind_trainer_storage(&root).is_err());
    assert_eq!(victory_gpu::hotkeys::host(), (0x71, 0x7a));
    let settle = || std::thread::sleep(std::time::Duration::from_millis(32));
    settle();
    std::fs::write(&state, r#"{"input_muted":true}"#).unwrap();
    assert!(super::script_mute::update(false));
    assert!(super::trainer_menu_muted());
    std::fs::write(&state, r#"{"input_muted":false}"#).unwrap();
    settle();
    assert!(super::script_mute::update(true));
    assert!(super::script_mute::in_release_grace());
    assert!(!super::script_mute::update(false));
    assert!(!super::trainer_menu_muted());
}

#[test]
fn script_mute_watcher_tracks_mtime_and_release_grace() {
    use super::script_mute::Watcher;
    use std::time::{Duration, Instant, SystemTime};

    let dir = std::env::temp_dir().join(format!(
        "victory-script-mute-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("script_state.json");

    // A stale file predating watcher startup is ignored so crashes never lock out input.
    std::fs::write(&file, r#"{"input_muted":true}"#).unwrap();
    let stale_cutoff = SystemTime::now() + Duration::from_secs(60);
    let t0 = Instant::now();
    let mut stale_watcher = Watcher::new(stale_cutoff);
    assert!(!stale_watcher.poll(&dir, t0, false));

    // A fresh file written during the run mutes immediately.
    let fresh_cutoff = SystemTime::now() - Duration::from_secs(5);
    let mut watcher = Watcher::new(fresh_cutoff);
    // A truncated mid-write JSON preserves the prior muted state instead of falsely unmuting.
    std::fs::write(&file, r#"{"input_muted":true}"#).unwrap();
    let t_trunc0 = t0 + Duration::from_millis(10);
    let _ = t_trunc0;
    assert!(watcher.poll(&dir, t0, true));
    assert!(!watcher.in_grace());
    std::fs::write(&file, r#"{"input_muted":tru"#).unwrap();
    let t0b = t0 + Duration::from_millis(20);
    assert!(watcher.poll(&dir, t0b, true));
    assert!(!watcher.in_grace());

    // Flipping back to false enters release-grace while the close key is still held.
    std::fs::write(&file, r#"{"input_muted":false}"#).unwrap();
    let t1 = t0b + Duration::from_millis(20);
    assert!(watcher.poll(&dir, t1, true));
    assert!(watcher.in_grace());

    // Still muted on next tick while close button/key remains held.
    let t2 = t1 + Duration::from_millis(20);
    assert!(watcher.poll(&dir, t2, true));
    assert!(watcher.in_grace());

    // Releases immediately once no button/key is held.
    let t3 = t2 + Duration::from_millis(10);
    assert!(!watcher.poll(&dir, t3, false));
    assert!(!watcher.in_grace());

    // Even if a button stays held continuously, grace expires after the ceiling.
    std::fs::write(&file, r#"{"input_muted":true}"#).unwrap();
    let t4 = t3 + Duration::from_millis(20);
    assert!(watcher.poll(&dir, t4, true));
    std::fs::write(&file, r#"{"input_muted":false}"#).unwrap();
    let t5 = t4 + Duration::from_millis(20);
    assert!(watcher.poll(&dir, t5, true));
    let t6 = t5 + Duration::from_millis(250);
    assert!(!watcher.poll(&dir, t6, true));

    let _ = std::fs::remove_dir_all(&dir);
}
