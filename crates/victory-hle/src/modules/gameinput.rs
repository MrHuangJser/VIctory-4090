//! `gameinput.dll`: input devices from the host. Gamepads come from XInput
//! (host slots 0-3) and, while XInput lists none (or, with
//! `VICTORY_DUALSENSE=1`, in the slots it leaves empty), from HID
//! ([`playstation`]: DualShock 4, DualSense, DualSense Edge; [`generic`]:
//! any other HID joystick or gamepad; `stadia`: Google's Stadia controller);
//! while none is
//! connected, the keyboard drives one
//! stand-in gamepad (`FALLBACK_BUTTONS`). The keyboard is a device of its own
//! too. A poll thread turns host state into readings (a new one per change)
//! and runs device callbacks on connect and disconnect.
#![allow(non_snake_case)]
// Title code calls these through the objects, passing pointers the real API
// would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use victory_core::pad::{PadControl, fallback_key};

use super::xasync::{E_INVALIDARG, E_NOTIMPL};
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleExport, HleModule};

// PS5 pads (DualSense, DualSense Edge) read straight from HID, USB or Bluetooth (from AnyXboxX's VIctory copy);
// PS4 pads (DualShock 4) and rumble from FrancescoGelosoEterea/VIscosity (d8db7a0).
#[cfg(any(windows, test))]
mod playstation;
// Any other HID pad (no-name USB pads and the like), after VIscosity (d8db7a0).
#[cfg(any(windows, test))]
mod generic;

/// `victory pads`: the pads XInput lists, then what each generic HID pad
/// sends for `seconds` (its button numbers, for `VICTORY_PAD_BUTTONS`).
#[cfg(windows)]
pub fn monitor_pads(seconds: u64) {
    use windows_sys::Win32::UI::Input::XboxController::{XINPUT_STATE, XInputGetState};
    let xinput: Vec<String> = (0..PADS as u32)
        .filter(|&slot| {
            let mut state = XINPUT_STATE::default();
            // SAFETY: room for the state.
            unsafe { XInputGetState(slot, &mut state) == 0 }
        })
        .map(|slot| slot.to_string())
        .collect();
    if xinput.is_empty() {
        println!("XInput pads: none.");
    } else {
        println!("XInput pads (read first) in slots {}.", xinput.join(", "));
    }
    if !generic::enabled() {
        println!("Generic HID pads: off (VICTORY_GENERIC_PADS=0).");
        return;
    }
    generic::monitor(seconds);
}
// Stadia controllers read straight from HID (Bluetooth or USB).
#[cfg(windows)]
mod stadia;

/// Stops the motors of the PlayStation pads read over HID, before the
/// process ends (XInput pads stop by themselves when it does).
pub(crate) fn stop_rumble() {
    #[cfg(windows)]
    if playstation::stop_rumble() {
        // Their readers send it with their next report.
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// The documented errors.
pub const DEVICE_DISCONNECTED: HRESULT = 0x838A_0001_u32 as i32;
pub const DEVICE_NOT_FOUND: HRESULT = 0x838A_0002_u32 as i32;
pub const READING_NOT_FOUND: HRESULT = 0x838A_0003_u32 as i32;
pub const REFERENCE_TOO_OLD: HRESULT = 0x838A_0004_u32 as i32;
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;

/// Input kinds (bits) our devices have.
const KEYBOARD_KIND: u32 = 0x10;
const MOUSE_KIND: u32 = 0x20;
const GAMEPAD_KIND: u32 = 0x4_0000;
/// Device status of a connected device: connected, input enabled.
const STATUS_CONNECTED: u32 = 0x3;
const ASYNC_ENUMERATION: u32 = 1;

/// Gamepad buttons; the title maps each bit to one of its pad buttons.
const MENU: u32 = 0x1;
const VIEW: u32 = 0x2;
const A: u32 = 0x4;
const B: u32 = 0x8;
const X: u32 = 0x10;
const Y: u32 = 0x20;
const UP: u32 = 0x40;
const DOWN: u32 = 0x80;
const LEFT: u32 = 0x100;
const RIGHT: u32 = 0x200;
const LEFT_SHOULDER: u32 = 0x400;
const RIGHT_SHOULDER: u32 = 0x800;
const LEFT_STICK: u32 = 0x1000;
const RIGHT_STICK: u32 = 0x2000;

#[cfg(windows)]
#[path = "mnk.rs"]
pub(super) mod mnk;

/// Devices: host pad slots, the keyboard's stand-in pad, the keyboard, and the mouse.
const PADS: usize = 4;
const FALLBACK: usize = PADS;
const KEYBOARD: usize = PADS + 1;
const MOUSE: usize = PADS + 2;
const DEVICES: usize = PADS + 3;

/// Readings kept per device for next/previous lookups.
const HISTORY: usize = 256;
const POLL: Duration = Duration::from_millis(8);

/// The keyboard's stand-in gamepad (key, button); README lists it.
/// Sticks: W/A/S/D left, I/J/K/L right; triggers Z and C. The letters are
/// where a US keyboard has them ([`pad_key`]): the same keys under the
/// fingers on every layout (Z/Q/S/D on AZERTY).
/// Extra shooter bindings append Space (A), R (B), LShift/RShift (L3), LCtrl/RCtrl (R3).
const FALLBACK_BUTTONS: [(u8, u32); 20] = [
    (fallback_key(PadControl::Menu), MENU),
    (fallback_key(PadControl::View), VIEW),
    (fallback_key(PadControl::A), A),
    (fallback_key(PadControl::B), B),
    (fallback_key(PadControl::X), X),
    (fallback_key(PadControl::Y), Y),
    (fallback_key(PadControl::Up), UP),
    (fallback_key(PadControl::Down), DOWN),
    (fallback_key(PadControl::Left), LEFT),
    (fallback_key(PadControl::Right), RIGHT),
    (fallback_key(PadControl::LeftShoulder), LEFT_SHOULDER),
    (fallback_key(PadControl::RightShoulder), RIGHT_SHOULDER),
    (fallback_key(PadControl::LeftStick), LEFT_STICK),
    (fallback_key(PadControl::RightStick), RIGHT_STICK),
    (0x20, A),           // Space
    (b'R', B),           // Reload / Back
    (0xA0, LEFT_STICK),  // LShift
    (0xA1, LEFT_STICK),  // RShift
    (0xA2, RIGHT_STICK), // LCtrl
    (0xA3, RIGHT_STICK), // RCtrl
];

/// Where the stand-in pad's letters are on the keyboard: scan code (set 1)
/// and the letter a US layout prints there.
const LETTER_POSITIONS: [(u32, u8); 17] = [
    (0x10, b'Q'),
    (0x11, b'W'),
    (0x12, b'E'),
    (0x13, b'R'),
    (0x15, b'Y'),
    (0x17, b'I'),
    (0x1E, b'A'),
    (0x1F, b'S'),
    (0x20, b'D'),
    (0x21, b'F'),
    (0x23, b'H'),
    (0x24, b'J'),
    (0x25, b'K'),
    (0x26, b'L'),
    (0x2C, b'Z'),
    (0x2D, b'X'),
    (0x2E, b'C'),
];

/// The scan code of the stand-in pad's letter `vk` on a US layout.
fn letter_position(vk: u8) -> Option<u32> {
    LETTER_POSITIONS.iter().find(|(_, letter)| *letter == vk).map(|&(scan, _)| scan)
}

/// Which of the stand-in pad's keys `key` is. A letter key counts by where
/// it is, not by what the layout prints on it: with the virtual key, an
/// AZERTY keyboard had forward on the key marked W, in the bottom row. Other
/// keys (Esc, Enter, the arrows) are the same key on every layout. 0: a
/// letter key in none of the pad's places.
fn pad_key(key: &KeyState) -> u8 {
    match LETTER_POSITIONS.iter().find(|(scan, _)| *scan == key.scan_code) {
        Some(&(_, letter)) => letter,
        None if key.virtual_key.is_ascii_uppercase() => 0,
        None => key.virtual_key,
    }
}

/// A gamepad reading: triggers 0 to 1, sticks -1 to 1 (up positive).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PadState {
    buttons: u32,
    left_trigger: f32,
    right_trigger: f32,
    left_x: f32,
    left_y: f32,
    right_x: f32,
    right_y: f32,
}

/// The pads' readings written to a file, and played back from one, for test
/// runs nobody sits at: `VICTORY_INPUT_RECORD=<file>` writes every change of
/// a pad's reading with the milliseconds since the first poll;
/// `VICTORY_INPUT_REPLAY=<file>` gives the title those readings at those
/// times instead of the pads'. A line is `ms slot -` (no pad) or
/// `ms slot buttons lt rt lx ly rx ry`, all in hex (the floats' bits). In a
/// replayed file:
/// - a line `wait` holds the readings until the file `<file>.go` exists; the
///   times after it count from that moment;
/// - a line `live` accepts live bounded gamepad commands from `<file>.cmd`
///   (`<seq> <duration_ms> <buttons_hex> <lt> <rt> <lx> <ly> <rx> <ry>` in
///   decimal floats, acknowledged via `<file>.cmd.ack`, auto-neutralizing
///   slot 0 after `duration_ms`), advancing past `live` once `<file>.cmd`
///   contains `done`.
mod padtape {
    use super::{PADS, PadState};
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;

    type Pads = [Option<PadState>; PADS];

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub(super) enum Step {
        Wait,
        Live,
        Sample(u64, usize, Option<PadState>),
    }

    #[derive(Clone, Debug, PartialEq)]
    pub(super) enum LiveCommand {
        Done,
        Play(PathBuf),
        Hold { seq: u64, duration_ms: u64, pad: PadState },
    }

    struct Record {
        file: std::fs::File,
        last: Option<Pads>,
    }

    pub(super) struct Replay {
        steps: Vec<Step>,
        at: usize,
        now: Pads,
        /// The milliseconds the times of the steps count from.
        from: u64,
        go: PathBuf,
        cmd: PathBuf,
        ack: PathBuf,
        asked: u64,
        cmd_seq: u64,
        live_until_ms: Option<u64>,
    }

    fn start() -> Instant {
        static START: OnceLock<Instant> = OnceLock::new();
        *START.get_or_init(Instant::now)
    }

    fn line(text: &str) -> Option<(u64, usize, Option<PadState>)> {
        let mut words = text.split_whitespace();
        let ms = u64::from_str_radix(words.next()?, 16).ok()?;
        let slot = usize::from_str_radix(words.next()?, 16).ok().filter(|&s| s < PADS)?;
        let rest: Vec<u32> = words.map_while(|w| u32::from_str_radix(w, 16).ok()).collect();
        let pad = (rest.len() == 7).then(|| PadState {
            buttons: rest[0],
            left_trigger: f32::from_bits(rest[1]),
            right_trigger: f32::from_bits(rest[2]),
            left_x: f32::from_bits(rest[3]),
            left_y: f32::from_bits(rest[4]),
            right_x: f32::from_bits(rest[5]),
            right_y: f32::from_bits(rest[6]),
        });
        Some((ms, slot, pad))
    }

    pub(super) fn parse_step(text: &str) -> Option<Step> {
        match text.trim() {
            "wait" => Some(Step::Wait),
            "live" => Some(Step::Live),
            other => line(other).map(|(ms, slot, pad)| Step::Sample(ms, slot, pad)),
        }
    }

    pub(super) fn parse_live_command(text: &str) -> Option<LiveCommand> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.eq_ignore_ascii_case("done") {
            return Some(LiveCommand::Done);
        }
        if let Some(rest) = trimmed.strip_prefix("play ").or_else(|| trimmed.strip_prefix("PLAY ")) {
            let p = rest.trim().trim_matches('"');
            return (!p.is_empty()).then(|| LiveCommand::Play(PathBuf::from(p)));
        }
        let mut words = trimmed.split_whitespace();
        let seq = words.next()?.parse::<u64>().ok()?;
        let duration_ms = words.next()?.parse::<u64>().ok()?;
        let buttons_str = words.next()?;
        let buttons = u32::from_str_radix(
            buttons_str.strip_prefix("0x").or_else(|| buttons_str.strip_prefix("0X")).unwrap_or(buttons_str),
            16,
        )
        .ok()?;
        let parse_f = |w: Option<&str>, lo: f32, hi: f32| -> Option<f32> {
            let v = w?.parse::<f32>().ok()?;
            v.is_finite().then(|| v.clamp(lo, hi))
        };
        let left_trigger = parse_f(words.next(), 0.0, 1.0)?;
        let right_trigger = parse_f(words.next(), 0.0, 1.0)?;
        let left_x = parse_f(words.next(), -1.0, 1.0)?;
        let left_y = parse_f(words.next(), -1.0, 1.0)?;
        let right_x = parse_f(words.next(), -1.0, 1.0)?;
        let right_y = parse_f(words.next(), -1.0, 1.0)?;
        Some(LiveCommand::Hold {
            seq,
            duration_ms,
            pad: PadState { buttons, left_trigger, right_trigger, left_x, left_y, right_x, right_y },
        })
    }

    impl Replay {
        pub(super) fn new(text: &str, path: &std::ffi::OsStr) -> Self {
            let steps: Vec<Step> = text.lines().filter_map(parse_step).collect();
            let mut go = path.to_os_string();
            go.push(".go");
            let mut cmd = path.to_os_string();
            cmd.push(".cmd");
            let mut ack = path.to_os_string();
            ack.push(".cmd.ack");
            Self {
                steps,
                at: 0,
                now: [None; PADS],
                from: 0,
                go: go.into(),
                cmd: cmd.into(),
                ack: ack.into(),
                asked: 0,
                cmd_seq: 0,
                live_until_ms: None,
            }
        }

        pub(super) fn advance(&mut self, ms: u64) -> Pads {
            while let Some(&step) = self.steps.get(self.at) {
                match step {
                    Step::Wait => {
                        // Asked four times a second at most.
                        if ms < self.asked.saturating_add(250) {
                            break;
                        }
                        self.asked = ms;
                        if !self.go.exists() {
                            break;
                        }
                        self.from = ms;
                    }
                    Step::Live => {
                        if self.live_until_ms.is_some_and(|until| ms >= until) {
                            self.now[0] = Some(PadState::default());
                            self.live_until_ms = None;
                        }
                        if ms >= self.asked.saturating_add(25) {
                            self.asked = ms;
                            if let Ok(text) = std::fs::read_to_string(&self.cmd)
                                && let Some(command) = parse_live_command(&text)
                            {
                                match command {
                                    LiveCommand::Done => {
                                        let _ = std::fs::remove_file(&self.cmd);
                                        self.now[0] = Some(PadState::default());
                                        self.live_until_ms = None;
                                        self.from = ms;
                                        self.at += 1;
                                        continue;
                                    }
                                    LiveCommand::Play(macro_path) => {
                                        let _ = std::fs::remove_file(&self.cmd);
                                        self.now[0] = Some(PadState::default());
                                        self.live_until_ms = None;
                                        if let Ok(macro_text) = std::fs::read_to_string(&macro_path) {
                                            let mut spliced: Vec<Step> = Vec::new();
                                            let mut last_at = 0u64;
                                            for step in macro_text.lines().filter_map(parse_step) {
                                                if let Step::Sample(at, slot, pad) = step {
                                                    last_at = last_at.max(at);
                                                    spliced.push(Step::Sample(at, slot, pad));
                                                }
                                            }
                                            // Shift any trailing scripted steps after the macro's end so
                                            // the macro completes cleanly before trailing orbit/walk steps run.
                                            let tail_offset = last_at.saturating_add(100);
                                            for step in &mut self.steps[self.at + 1..] {
                                                if let Step::Sample(at, _, _) = step {
                                                    *at = at.saturating_add(tail_offset);
                                                }
                                            }
                                            let insert_at = self.at + 1;
                                            self.steps.splice(insert_at..insert_at, spliced);
                                        }
                                        let _ = std::fs::write(&self.ack, "play");
                                        self.from = ms;
                                        self.at += 1;
                                        continue;
                                    }
                                    LiveCommand::Hold { seq, duration_ms, pad } if seq > self.cmd_seq => {
                                        self.cmd_seq = seq;
                                        self.now[0] = Some(pad);
                                        self.live_until_ms =
                                            (duration_ms > 0).then(|| ms.saturating_add(duration_ms));
                                        let _ = std::fs::write(&self.ack, seq.to_string());
                                    }
                                    LiveCommand::Hold { .. } => {}
                                }
                            }
                        }
                        break;
                    }
                    Step::Sample(at, slot, pad) => {
                        if at > ms.saturating_sub(self.from) {
                            break;
                        }
                        self.now[slot] = pad;
                    }
                }
                self.at += 1;
            }
            self.now
        }
    }

    pub(super) fn replaying() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| {
            std::env::var_os("VICTORY_INPUT_REPLAY").is_some_and(|v| !v.is_empty())
        })
    }

    pub(super) fn apply(pads: &mut Pads) {
        static REPLAY: OnceLock<Option<Mutex<Replay>>> = OnceLock::new();
        let ms = start().elapsed().as_millis() as u64;
        let replay = REPLAY.get_or_init(|| {
            let path = std::env::var_os("VICTORY_INPUT_REPLAY").filter(|v| !v.is_empty())?;
            let text = std::fs::read_to_string(&path).ok()?;
            let replay = Replay::new(&text, &path);
            println!("input          replayed from a file: {} steps", replay.steps.len());
            Some(Mutex::new(replay))
        });
        if let Some(replay) = replay {
            let mut r = replay.lock().unwrap_or_else(|e| e.into_inner());
            *pads = r.advance(ms);
        }
    }

    /// Records the effective gamepad readings (including merged MNK / keyboard-mouse
    /// fallback pad on slot 0 when no physical controller is active) whenever
    /// `VICTORY_INPUT_RECORD=<file>` is set and replay is inactive.
    pub(super) fn record(pads: Pads) {
        if replaying() {
            return;
        }
        static RECORD: OnceLock<Option<Mutex<Record>>> = OnceLock::new();
        let record = RECORD.get_or_init(|| {
            let path = std::env::var_os("VICTORY_INPUT_RECORD").filter(|v| !v.is_empty())?;
            let file = std::fs::File::create(path).ok()?;
            println!("input          recorded to a file");
            Some(Mutex::new(Record { file, last: None }))
        });
        if let Some(record) = record {
            let ms = start().elapsed().as_millis() as u64;
            let mut r = record.lock().unwrap_or_else(|e| e.into_inner());
            for slot in 0..PADS {
                if r.last.is_some_and(|last| last[slot] == pads[slot]) {
                    continue;
                }
                let _ = match pads[slot] {
                    None => writeln!(r.file, "{ms:x} {slot:x} -"),
                    Some(p) => writeln!(
                        r.file,
                        "{ms:x} {slot:x} {:x} {:x} {:x} {:x} {:x} {:x} {:x}",
                        p.buttons,
                        p.left_trigger.to_bits(),
                        p.right_trigger.to_bits(),
                        p.left_x.to_bits(),
                        p.left_y.to_bits(),
                        p.right_x.to_bits(),
                        p.right_y.to_bits(),
                    ),
                };
            }
            r.last = Some(pads);
        }
    }
}

/// One key held down: scan code (0xE0xx when extended), character, key.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct KeyState {
    scan_code: u32,
    code_point: u32,
    virtual_key: u8,
    dead_key: bool,
}

const _: () = assert!(size_of::<KeyState>() == 12 && size_of::<PadState>() == 28);

/// GameInput v0: cumulative motion; scroll axes are not sampled.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct MouseState {
    buttons: u32,
    position_x: i64,
    position_y: i64,
    wheel_x: i64,
    wheel_y: i64,
}
const _: () = assert!(size_of::<MouseState>() == 40);

/// Applies one captured mouse sample. While the F1 settings menu is open,
/// motion deltas are discarded and button bits are cleared while keeping the
/// virtual mouse connected at its last position (so closing the menu causes
/// no camera jump and no disconnect/reconnect churn).
fn apply_mouse_sample(
    mouse: &mut MouseState,
    (dx, dy): (i64, i64),
    buttons: u32,
    menu_open: bool,
) -> MouseState {
    if menu_open {
        mouse.buttons = 0;
    } else {
        mouse.position_x += dx;
        mouse.position_y += dy;
        mouse.buttons = buttons;
    }
    *mouse
}

#[cfg(windows)]
use crate::mousehook::VehicleSeat;
#[cfg(not(windows))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum VehicleSeat {
    #[default]
    None,
    Driver,
    AircraftPilot,
    Passenger,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PadOverlay {
    pad: PadState,
    lt_override: Option<f32>,
    rt_override: Option<f32>,
    seat: VehicleSeat,
}

/// Host input, or a fake in tests.
trait Source: Send {
    fn mouse(&mut self) -> Option<MouseState> { None }
    /// The pad in host slot `slot`, `None` when the slot is empty.
    fn pad(&mut self, slot: usize) -> Option<PadState>;
    /// Extra pad overlay (mouse triggers & radial wheel while captured).
    fn pad_overlay(&mut self) -> PadState {
        PadState::default()
    }
    /// Extended overlay carrying radial-wheel trigger overrides and current vehicle seat.
    fn overlay(&mut self, _pads: &[Option<PadState>; PADS], _keys: &[KeyState]) -> PadOverlay {
        PadOverlay {
            pad: self.pad_overlay(),
            ..Default::default()
        }
    }
    /// Keys held down; none while the title's window lacks focus.
    fn keys(&mut self) -> Vec<KeyState>;
    /// Motor speeds: low frequency (left), high frequency (right).
    fn rumble(&mut self, slot: usize, low: u16, high: u16);
}

fn fallback_for_seat(keys: &[KeyState], seat: VehicleSeat) -> PadState {
    // The legacy sampler recenters the cursor; raw-input aiming owns it in native mode.
    #[cfg(windows)]
    if !native_mouse_enabled() && let Some(state) = mnk::sample() {
        return state;
    }
    let on_key = |vk: u8| -> f32 {
        if keys.iter().any(|k| pad_key(k) == vk) {
            1.0
        } else {
            0.0
        }
    };
    let on = |control| on_key(fallback_key(control));
    let driving = seat == VehicleSeat::Driver;
    let buttons = FALLBACK_BUTTONS
        .iter()
        .filter(|&&(vk, _)| {
            !(driving && matches!(vk, 0xA0..=0xA3)) && on_key(vk) != 0.0
        })
        .fold(0, |all, (_, bit)| all | bit);
    let (left_trigger, right_trigger, left_y) = if driving {
        (
            on(PadControl::LeftTrigger).max(on(PadControl::LeftStickDown)),
            on(PadControl::RightTrigger).max(on(PadControl::LeftStickUp)),
            on_key(0xA0) - on_key(0xA2),
        )
    } else {
        (
            on(PadControl::LeftTrigger),
            on(PadControl::RightTrigger),
            on(PadControl::LeftStickUp) - on(PadControl::LeftStickDown),
        )
    };
    PadState {
        buttons,
        left_trigger,
        right_trigger,
        left_x: on(PadControl::LeftStickRight) - on(PadControl::LeftStickLeft),
        left_y,
        right_x: on(PadControl::RightStickRight) - on(PadControl::RightStickLeft),
        right_y: on(PadControl::RightStickUp) - on(PadControl::RightStickDown),
    }
}

/// Mouse look for a title that reads only the gamepad: the captured mouse's
/// motion becomes the stand-in pad's right stick, its left and right buttons
/// the right and left triggers. Needs `VICTORY_MOUSE_CAPTURE=1`.
/// `VICTORY_MOUSE_STICK=0` turns it off; `VICTORY_MOUSE_SENS` is the stick
/// per pixel moved in one poll (default 0.06), `VICTORY_MOUSE_FLOOR` the
/// least push once the mouse moves, above the title's dead zone (default
/// 0.25); `VICTORY_MOUSE_INVERT_Y=1` inverts up and down.
struct LookConfig {
    on: bool,
    sens: f32,
    floor: f32,
    invert_y: bool,
}

static LOOK: LazyLock<LookConfig> = LazyLock::new(|| {
    let num = |name: &str, default: f32| {
        std::env::var(name).ok().and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| v.is_finite()).unwrap_or(default)
    };
    LookConfig {
        on: std::env::var_os("VICTORY_MOUSE_STICK").is_none_or(|v| v != "0"),
        sens: num("VICTORY_MOUSE_SENS", 0.06).max(0.0),
        floor: num("VICTORY_MOUSE_FLOOR", 0.25).clamp(0.0, 0.95),
        invert_y: std::env::var_os("VICTORY_MOUSE_INVERT_Y").is_some_and(|v| v == "1"),
    }
});

#[derive(Default)]
struct MouseLook {
    last: Option<(i64, i64)>,
    x: f32,
    y: f32,
}

impl MouseLook {
    fn pad(&mut self, mouse: Option<MouseState>, config: &LookConfig) -> PadState {
        let Some(m) = mouse.filter(|_| config.on) else {
            *self = Self::default();
            return PadState::default();
        };
        let (dx, dy) = self.last.map_or((0, 0), |(x, y)| (m.position_x - x, m.position_y - y));
        self.last = Some((m.position_x, m.position_y));
        // Polls come every 8 ms and the host's samples do not line up with
        // them: eased, a poll without motion between two with it does not
        // drop the stick to the middle.
        let ease = |held: f32, wanted: f32| held * 0.6 + wanted * 0.4;
        let up = if config.invert_y { 1.0 } else { -1.0 };
        self.x = ease(self.x, dx as f32 * config.sens);
        self.y = ease(self.y, dy as f32 * config.sens * up);
        let shape = |v: f32| {
            if v.abs() < 0.01 { 0.0 } else { v.signum() * (config.floor + (1.0 - config.floor) * v.abs().min(1.0)) }
        };
        let held = |bit: u32| if m.buttons & bit != 0 { 1.0 } else { 0.0 };
        PadState {
            right_x: shape(self.x),
            right_y: shape(self.y),
            right_trigger: held(0b01),
            left_trigger: held(0b10),
            ..Default::default()
        }
    }
}

#[cfg(test)]
fn fallback(keys: &[KeyState]) -> PadState {
    fallback_for_seat(keys, VehicleSeat::None)
}

fn apply_trigger_overrides(mut pad: PadState, lt: Option<f32>, rt: Option<f32>) -> PadState {
    if let Some(v) = lt {
        pad.left_trigger = v;
    }
    if let Some(v) = rt {
        pad.right_trigger = v;
    }
    pad
}

fn effective_base_triggers(
    one_pad: bool,
    pads: &[Option<PadState>; PADS],
    keys: &[KeyState],
    seat: VehicleSeat,
    overlay_lt: f32,
    overlay_rt: f32,
) -> (f32, f32) {
    let base = if one_pad {
        pads.iter()
            .flatten()
            .fold(fallback_for_seat(keys, seat), |a, b| merged(a, *b))
    } else if let Some(first_pad) = pads.iter().flatten().next().copied() {
        first_pad
    } else {
        fallback_for_seat(keys, seat)
    };
    (
        base.left_trigger.max(overlay_lt),
        base.right_trigger.max(overlay_rt),
    )
}

/// Two pads as one: buttons of both, and of each axis and trigger the one
/// pushed further.
fn merged(a: PadState, b: PadState) -> PadState {
    let further = |x: f32, y: f32| if y.abs() > x.abs() { y } else { x };
    PadState {
        buttons: a.buttons | b.buttons,
        left_trigger: further(a.left_trigger, b.left_trigger),
        right_trigger: further(a.right_trigger, b.right_trigger),
        left_x: further(a.left_x, b.left_x),
        left_y: further(a.left_y, b.left_y),
        right_x: further(a.right_x, b.right_x),
        right_y: further(a.right_y, b.right_y),
    }
}

/// Whether the title sees one pad that is always there, fed by the keyboard
/// and by every host pad (on by default; `VICTORY_ONE_PAD=0` shows each host
/// pad as a device of its own, and the stand-in only while there is none).
/// The title keeps to the pad it started with: with the stand-in taken away
/// when a pad was switched on, it showed its controller-disconnected screen
/// until the pad was off again. It also keeps a pad the host lists twice (its
/// own slot and a remapper's) from being two players.
fn one_pad() -> bool {
    std::env::var_os("VICTORY_ONE_PAD").is_none_or(|v| v != "0")
}

#[repr(C)]
struct Table<const N: usize>([*const (); N]);
// SAFETY: function addresses only.
unsafe impl<const N: usize> Sync for Table<N> {}

/// The input object; one per hub.
#[repr(C)]
pub struct Object {
    vtable: &'static Table<30>,
    hub: *const Hub,
}

#[repr(C)]
pub struct Device {
    vtable: &'static Table<29>,
    hub: *const Hub,
    index: usize,
    info: DeviceInfo,
}

/// What a device says about itself. The title reads `id` (+0x20); the rest
/// follows the public layout and is zero where we have nothing to say.
#[repr(C)]
#[derive(Default)]
#[allow(dead_code)] // read by title code
struct DeviceInfo {
    size: u32,
    vendor: u16,
    product: u16,
    revision: u16,
    interface: u8,
    collection: u8,
    usage: [u16; 2],
    versions: [u16; 8],
    id: [u8; 32],
    root_id: [u8; 32],
    family: i32,
    capabilities: u32,
    supported_input: u32,
    rumble_motors: u32,
    /// Counts and optional detail pointers.
    rest: [u64; 26],
}

const _: () = assert!(std::mem::offset_of!(DeviceInfo, id) == 0x20);

fn kind(index: usize) -> u32 {
    if index == MOUSE { return MOUSE_KIND; }
    if index == KEYBOARD {
        KEYBOARD_KIND
    } else {
        GAMEPAD_KIND
    }
}

/// Whether `id` is one of our devices' (`APP_LOCAL_DEVICE_ID`), for
/// `XUserFindForDevice`.
pub(crate) fn is_device_id(id: &[u8; 32]) -> bool {
    (0..DEVICES).any(|i| Device::new(i).info.id == *id)
}

/// A device id of ours, for other modules' tests.
#[cfg(test)]
pub(crate) fn a_device_id() -> [u8; 32] {
    Device::new(0).info.id
}

impl Device {
    fn new(index: usize) -> Device {
        let mut id = [0; 32];
        id[..7].copy_from_slice(b"victory");
        id[31] = index as u8 + 1;
        let info = DeviceInfo {
            size: size_of::<DeviceInfo>() as u32,
            id,
            root_id: id,
            supported_input: kind(index),
            // Low and high frequency.
            rumble_motors: if index <= FALLBACK { 0x3 } else { 0 },
            ..Default::default()
        };
        Device {
            vtable: &DEVICE,
            hub: std::ptr::null(),
            index,
            info,
        }
    }

    fn hub(&self) -> &'static Hub {
        // SAFETY: set by `Hub::new`; hubs are never freed.
        unsafe { &*self.hub }
    }
}

#[derive(PartialEq)]
enum Value {
    Mouse(MouseState),
    Pad(PadState),
    Keys(Vec<KeyState>),
}

#[repr(C)]
pub struct Reading {
    vtable: &'static Table<33>,
    refs: AtomicU32,
    device: *const Device,
    sequence: u64,
    timestamp: u64,
    value: Value,
}

impl Reading {
    fn kind(&self) -> u32 {
        match self.value {
            Value::Mouse(_) => MOUSE_KIND,
            Value::Pad(_) => GAMEPAD_KIND,
            Value::Keys(_) => KEYBOARD_KIND,
        }
    }
}

/// A counted reference to a reading.
struct Ref(NonNull<Reading>);

impl Ref {
    fn new(reading: Reading) -> Ref {
        Ref(NonNull::from(Box::leak(Box::new(reading))))
    }

    /// Another reference, for the title.
    fn share(&self) -> *const Reading {
        reading_add_ref(self.0.as_ptr());
        self.0.as_ptr()
    }
}

impl Deref for Ref {
    type Target = Reading;
    fn deref(&self) -> &Reading {
        // SAFETY: we hold a reference, so it is alive.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for Ref {
    fn drop(&mut self) {
        reading_release(self.0.as_ptr());
    }
}

type DeviceCallback = extern "system" fn(u64, *mut c_void, *const Device, u64, u32, u32);

#[derive(Clone, Copy)]
struct Registration {
    token: u64,
    /// One device's address, or 0 for any.
    device: usize,
    kind: u32,
    status: u32,
    context: usize,
    callback: DeviceCallback,
}

impl Registration {
    fn matches(&self, devices: &[Device; DEVICES], index: usize) -> bool {
        kind(index) & self.kind != 0
            && (self.device == 0 || self.device == &devices[index] as *const Device as usize)
    }

    fn event(&self, device: usize, timestamp: u64, current: u32, previous: u32) -> Event {
        Event {
            registration: *self,
            device,
            timestamp,
            current,
            previous,
        }
    }
}

struct Event {
    registration: Registration,
    device: usize,
    timestamp: u64,
    current: u32,
    previous: u32,
}

#[derive(Default)]
struct Slot {
    connected: bool,
    sequence: u64,
    history: VecDeque<Ref>,
}

struct State {
    slots: [Slot; DEVICES],
    callbacks: Vec<Registration>,
    /// Asynchronous enumerations, delivered by the next poll.
    pending: Vec<Event>,
    /// Device callbacks running now: token and thread.
    running: Vec<(u64, ThreadId)>,
    look: MouseLook,
    /// Host pads that have shown input. Some wireless receivers answer for a
    /// pad that is switched off with a success and an all-zero state: that is
    /// not a device the title can use, and counting it as one would take the
    /// keyboard's stand-in pad away.
    shown_input: [bool; PADS],
}

pub struct Hub {
    object: Object,
    devices: [Device; DEVICES],
    /// Apart from the state: XInput can be slow, and the title reads
    /// readings every frame.
    source: Mutex<Box<dyn Source>>,
    /// The title sees one pad ([`one_pad`]).
    one_pad: bool,
    state: Mutex<State>,
    /// A device callback returned.
    returned: Condvar,
}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// SAFETY: the back pointers are set before the hub is shared and never
// change; what changes sits behind the mutex or is atomic.
unsafe impl Send for Hub {}
// SAFETY: as above.
unsafe impl Sync for Hub {}

static START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Microseconds, the clock of every timestamp we hand out.
fn now() -> u64 {
    START.elapsed().as_micros() as u64
}

impl Hub {
    fn new(source: Box<dyn Source>, one_pad: bool) -> &'static Hub {
        let hub = Box::into_raw(Box::new(Hub {
            object: Object {
                vtable: &INPUT,
                hub: std::ptr::null(),
            },
            devices: std::array::from_fn(Device::new),
            source: Mutex::new(source),
            one_pad,
            state: Mutex::new(State {
                slots: Default::default(),
                callbacks: Vec::new(),
                pending: Vec::new(),
                running: Vec::new(),
                look: MouseLook::default(),
                shown_input: [false; PADS],
            }),
            returned: Condvar::new(),
        }));
        // SAFETY: just allocated and never freed; nothing else sees it yet.
        unsafe {
            (*hub).object.hub = hub;
            for device in &mut (*hub).devices {
                device.hub = hub;
            }
            &*hub
        }
    }

    /// A hub over the host's input, polled from now on.
    fn start(source: Box<dyn Source>) -> &'static Hub {
        let hub = Hub::new(source, one_pad());
        hub.poll();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(POLL);
                hub.poll();
            }
        });
        hub
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Reads the host once; device callbacks run on the calling thread.
    fn poll(&self) {
        let (pads, keys, mouse, overlay) = {
            let mut source = lock(&self.source);
            let mut pads: [_; PADS] = std::array::from_fn(|slot| source.pad(slot));
            padtape::apply(&mut pads);
            let (keys, mouse, overlay) = if padtape::replaying() {
                (Vec::new(), None, PadOverlay::default())
            } else {
                let keys = source.keys();
                let mouse = source.mouse();
                let overlay = source.overlay(&pads, &keys);
                (keys, mouse, overlay)
            };
            (pads, keys, mouse, overlay)
        };
        let events = self
            .state()
            .poll(&self.devices, self.one_pad, pads, keys, mouse, overlay);
        self.deliver(events);
    }

    /// Runs callbacks, never under our lock: they call back into us. One
    /// unregistered since the event was taken does not run, and
    /// `UnregisterCallback` waits for one that runs.
    fn deliver(&self, events: Vec<Event>) {
        let me = std::thread::current().id();
        for e in events {
            let r = e.registration;
            {
                let mut state = self.state();
                if !state.callbacks.iter().any(|c| c.token == r.token) {
                    continue;
                }
                state.running.push((r.token, me));
            }
            (r.callback)(
                r.token,
                r.context as *mut c_void,
                &self.devices[e.device],
                e.timestamp,
                e.current,
                e.previous,
            );
            let mut state = self.state();
            if let Some(i) = state.running.iter().position(|&x| x == (r.token, me)) {
                state.running.swap_remove(i);
            }
            self.returned.notify_all();
        }
    }

    fn index(&self, device: *const Device) -> Option<usize> {
        self.devices.iter().position(|d| std::ptr::eq(d, device))
    }
}

impl State {
    fn poll(
        &mut self,
        devices: &[Device; DEVICES],
        one_pad: bool,
        pads: [Option<PadState>; PADS],
        keys: Vec<KeyState>,
        mouse: Option<MouseState>,
        overlay: PadOverlay,
    ) -> Vec<Event> {
        let now = now();
        let mut events = std::mem::take(&mut self.pending);
        // CONTROLS GAMEPAD (or DUALSENSE): no keyboard nor mouse device at all, so the title
        // shows its controller prompts (a keyboard with no keys down still turned them to keys).
        let pads_only = pads_only();
        let mouse = mouse.filter(|_| !pads_only);
        let look = if script_runtime_input_muted() {
            self.look.last = mouse.map(|m| (m.position_x, m.position_y));
            self.look.x = 0.0;
            self.look.y = 0.0;
            PadState::default()
        } else {
            self.look.pad(mouse, &LOOK)
        };
        self.update(devices, MOUSE, mouse.map(Value::Mouse), now, &mut events);
        // One source only: the keys' stand-in pad and that source merged.
        let base_fallback = fallback_for_seat(&keys, overlay.seat);
        if one_pad {
            let pad = pads
                .into_iter()
                .flatten()
                .fold(merged(merged(base_fallback, look), overlay.pad), merged);
            let pad = apply_trigger_overrides(pad, overlay.lt_override, overlay.rt_override);
            let pad = trainer::adjust(pad, overlay.seat);
            padtape::record([Some(pad), None, None, None]);
            self.update(devices, FALLBACK, Some(Value::Pad(pad)), now, &mut events);
            self.update(devices, KEYBOARD, (!pads_only).then_some(Value::Keys(keys)), now, &mut events);
            return events;
        }
        // Counted over the pads actually shown below: an all-zero pad is no
        // device, and must not keep the keyboard's stand-in pad away.
        let mut any_pad = false;
        let mut first_merged = false;
        let mut recorded_pads: [Option<PadState>; PADS] = [None; PADS];
        for (slot, pad) in pads.into_iter().enumerate() {
            // A pad that has never shown input is not a device: it neither
            // takes the keyboard's stand-in pad away nor shows up as a
            // connected device the title could wait on.
            let pad = match pad {
                Some(pad) => {
                    if pad != PadState::default() {
                        self.shown_input[slot] = true;
                    }
                    self.shown_input[slot].then_some(pad)
                }
                None => {
                    self.shown_input[slot] = false;
                    None
                }
            };
            any_pad |= pad.is_some();
            let pad = pad.map(|p| {
                if !first_merged {
                    first_merged = true;
                    apply_trigger_overrides(
                        merged(p, overlay.pad),
                        overlay.lt_override,
                        overlay.rt_override,
                    )
                } else {
                    p
                }
            });
            let pad = pad.map(|p| trainer::adjust(p, overlay.seat));
            recorded_pads[slot] = pad;
            self.update(devices, slot, pad.map(Value::Pad), now, &mut events);
        }
        let fallback_pad = (!any_pad).then(|| {
            apply_trigger_overrides(
                merged(merged(base_fallback, look), overlay.pad),
                overlay.lt_override,
                overlay.rt_override,
            )
        });
        let fallback_pad = fallback_pad.map(|p| trainer::adjust(p, overlay.seat));
        if let Some(fp) = fallback_pad {
            recorded_pads[0] = Some(fp);
        }
        padtape::record(recorded_pads);
        let fallback = fallback_pad.map(Value::Pad);
        self.update(devices, FALLBACK, fallback, now, &mut events);
        self.update(devices, KEYBOARD, (!pads_only).then_some(Value::Keys(keys)), now, &mut events);
        events
    }

    /// Records a device's state: a reading when it changed, callbacks when
    /// the device came or went.
    fn update(
        &mut self,
        devices: &[Device; DEVICES],
        index: usize,
        value: Option<Value>,
        now: u64,
        events: &mut Vec<Event>,
    ) {
        let slot = &mut self.slots[index];
        let was = slot.connected;
        slot.connected = value.is_some();
        if let Some(value) = value
            && (!was || slot.history.back().is_none_or(|r| r.value != value))
        {
            slot.sequence += 1;
            if slot.history.len() == HISTORY {
                slot.history.pop_front();
            }
            slot.history.push_back(Ref::new(Reading {
                vtable: &READING,
                refs: AtomicU32::new(1),
                device: &devices[index],
                sequence: slot.sequence,
                timestamp: now,
                value,
            }));
        }
        if was != slot.connected {
            tracing::info!(device = index, connected = !was, "input device");
            let (current, previous) = if was {
                (0, STATUS_CONNECTED)
            } else {
                (STATUS_CONNECTED, 0)
            };
            events.extend(
                self.callbacks
                    .iter()
                    .filter(|r| r.matches(devices, index) && r.status & STATUS_CONNECTED != 0)
                    .map(|r| r.event(index, now, current, previous)),
            );
        }
    }
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Controls {
    Auto,
    Keyboard,
    Gamepad,
    DualSense,
}

/// Whether XInput polling should be skipped for the active control mode.
///
/// XInput is suppressed only for explicit `DualSense`-only or `Keyboard`-only
/// modes, or when the legacy non-native MNK emulator (`mnk && !native_mouse`)
/// owns slot 0. Under native mouse & keyboard (`VICTORY_MNK=1` with default
/// `VICTORY_NATIVE_MOUSE=1`), Xbox XInput pads stay enabled so controller and
/// keyboard/mouse coexist seamlessly.
#[cfg(windows)]
pub(super) fn skip_xinput(controls: Controls, mnk_enabled: bool, native_mouse: bool) -> bool {
    matches!(controls, Controls::DualSense | Controls::Keyboard) || (mnk_enabled && !native_mouse)
}

#[cfg(windows)]
pub(super) fn controls() -> Controls {
    static MODE: LazyLock<Controls> = LazyLock::new(|| match std::env::var("VICTORY_CONTROLS").as_deref() {
        Ok("keyboard") => Controls::Keyboard,
        Ok("gamepad") => Controls::Gamepad,
        Ok("dualsense") => Controls::DualSense,
        _ => Controls::Auto,
    });
    *MODE
}

/// Whether the title sees pads only, with no keyboard nor mouse device, so it shows its
/// controller prompts from the start. True unless MOUSE AND KEYBOARD is on in F1
/// (`VICTORY_MNK=1`) or CONTROLS is KEYBOARD; GAMEPAD and DUALSENSE are pads only always.
#[cfg(windows)]
pub(crate) fn pads_only() -> bool {
    // The device tests feed keys and a mouse whatever the switches say.
    !cfg!(test) && pads_only_for(controls(), mnk_on())
}

/// [`pads_only`] for a CONTROLS mode and MOUSE AND KEYBOARD.
#[cfg(windows)]
fn pads_only_for(controls: Controls, mnk: bool) -> bool {
    match controls {
        Controls::Gamepad | Controls::DualSense => true,
        Controls::Keyboard => false,
        Controls::Auto => !mnk,
    }
}

/// MOUSE AND KEYBOARD in F1 (`VICTORY_MNK=1`).
#[cfg(windows)]
fn mnk_on() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| std::env::var_os("VICTORY_MNK").is_some_and(|v| v == "1"));
    *ON
}
#[cfg(not(windows))]
pub(crate) fn pads_only() -> bool {
    false
}

#[cfg(windows)]
fn host() -> Box<dyn Source> {
    Box::new(host::Host::default())
}

#[cfg(not(windows))]
fn host() -> Box<dyn Source> {
    struct Nothing;
    impl Source for Nothing {
        fn pad(&mut self, _: usize) -> Option<PadState> {
            None
        }
        fn keys(&mut self) -> Vec<KeyState> {
            Vec::new()
        }
        fn rumble(&mut self, _: usize, _: u16, _: u16) {}
    }
    Box::new(Nothing)
}

static HUB: LazyLock<&'static Hub> = LazyLock::new(|| Hub::start(host()));

type This = *const Object;
type Out = *mut *const c_void;

/// The DLL's only export (ordinal 1): the input object, static and shared.
pub extern "system" fn GameInputCreate(out: *mut This) -> HRESULT {
    tracing::info!("GameInputCreate");
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes room for a pointer.
    unsafe { out.write(&HUB.object) };
    S_OK
}

fn hub(this: This) -> &'static Hub {
    // SAFETY: `this` is a hub's object; hubs are never freed.
    unsafe { &*(*this).hub }
}

/// Clears a COM out pointer and returns `hr`.
fn fail(out: Out, hr: HRESULT) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a pointer.
        unsafe { out.write(std::ptr::null()) };
    }
    hr
}

/// Gives the title a reference to `reading`, or fails as with none.
fn hand(out: Out, reading: Option<&Ref>) -> HRESULT {
    match reading {
        _ if out.is_null() => E_INVALIDARG,
        Some(reading) => {
            // SAFETY: checked non-null; the title passes room for a pointer.
            unsafe { out.write(reading.share().cast()) };
            S_OK
        }
        None => fail(out, READING_NOT_FOUND),
    }
}

extern "system" fn no_interface(_: *const c_void, _iid: *const c_void, out: Out) -> HRESULT {
    tracing::warn!("input QueryInterface not implemented");
    fail(out, E_NOINTERFACE)
}
/// The input object and devices live as long as the process.
extern "system" fn add_ref(_: *const c_void) -> u32 {
    1
}

extern "system" fn timestamp(_: This) -> u64 {
    now()
}

extern "system" fn current_reading(
    this: This,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    let hub = hub(this);
    let state = hub.state();
    let newest = |i: usize| {
        state.slots[i]
            .history
            .back()
            .filter(|r| r.kind() & kind != 0)
    };
    let found = if device.is_null() {
        (0..DEVICES)
            .filter(|&i| state.slots[i].connected)
            .filter_map(newest)
            .max_by_key(|r| r.timestamp)
    } else {
        match hub.index(device) {
            None => return fail(out, E_INVALIDARG),
            Some(i) if !state.slots[i].connected => return fail(out, DEVICE_DISCONNECTED),
            Some(i) => newest(i),
        }
    };
    tracing::trace!(
        kind = format_args!("{kind:#x}"),
        device = ?hub.index(device),
        sequence = found.map(|r| r.sequence),
        "current reading"
    );
    hand(out, found)
}

/// The reading after (`forward`) or before `reference` on its device.
fn relative(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
    forward: bool,
) -> HRESULT {
    if reference.is_null() {
        return fail(out, E_INVALIDARG);
    }
    let hub = hub(this);
    // SAFETY: a reading we handed out and the title still holds.
    let reference = unsafe { &*reference };
    // shortcut: with no device given only the reference's device is walked,
    // not every device's readings in time order; the title walks
    // only keyboard readings (one device) and the current pad's previous one.
    let Some(index) = hub.index(reference.device) else {
        return fail(out, E_INVALIDARG);
    };
    if !device.is_null() && !std::ptr::eq(device, reference.device) {
        return fail(out, E_INVALIDARG);
    }
    let state = hub.state();
    let history = &state.slots[index].history;
    if history
        .front()
        .is_none_or(|oldest| reference.sequence < oldest.sequence)
    {
        return fail(out, REFERENCE_TOO_OLD);
    }
    let wanted = |r: &&Ref| r.kind() & kind != 0;
    let found = if forward {
        history
            .iter()
            .filter(|r| r.sequence > reference.sequence)
            .find(wanted)
    } else {
        history
            .iter()
            .rev()
            .filter(|r| r.sequence < reference.sequence)
            .find(wanted)
    };
    hand(out, found)
}
extern "system" fn next_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    relative(this, reference, kind, device, out, true)
}
extern "system" fn previous_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    relative(this, reference, kind, device, out, false)
}
/// The device's reading at `time`, among those still kept.
extern "system" fn temporal_reading(
    this: This,
    time: u64,
    device: *const Device,
    out: Out,
) -> HRESULT {
    let hub = hub(this);
    let Some(index) = hub.index(device) else {
        return fail(out, E_INVALIDARG);
    };
    let state = hub.state();
    let history = &state.slots[index].history;
    hand(out, history.iter().rev().find(|r| r.timestamp <= time))
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

fn token(out: *mut u64) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(NEXT_TOKEN.fetch_add(1, Ordering::Relaxed)) };
    }
    S_OK
}

/// Reading callbacks are not implemented here, and the title polls instead of
/// registering one. The platform refuses the registration too (measured on
/// the host's GameInput.dll: E_NOTIMPL with the token cleared), so a title
/// that checks the HRESULT falls back to polling instead of waiting for
/// callbacks this runtime would never call.
extern "system" fn register_reading(
    _: This,
    _device: *const c_void,
    _kind: u32,
    _threshold: f32,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(0) };
    }
    E_NOTIMPL
}

/// Device callbacks run on our poll thread when a device comes or goes.
/// Enumeration reports the devices already there: blocking on the caller's
/// thread before we return (the title registers holding a lock its callback
/// takes again), asynchronous on the next poll.
extern "system" fn register_device(
    this: This,
    device: *const Device,
    kind: u32,
    status: u32,
    enumeration: u32,
    context: *mut c_void,
    callback: Option<DeviceCallback>,
    out: *mut u64,
) -> HRESULT {
    let Some(callback) = callback else {
        return E_INVALIDARG;
    };
    let hub = hub(this);
    let registration = Registration {
        token: NEXT_TOKEN.fetch_add(1, Ordering::Relaxed),
        device: device as usize,
        kind,
        status,
        context: context as usize,
        callback,
    };
    let mut found = Vec::new();
    {
        let mut state = hub.state();
        if enumeration != 0 && status & STATUS_CONNECTED != 0 {
            let now = now();
            found = (0..DEVICES)
                .filter(|&i| state.slots[i].connected && registration.matches(&hub.devices, i))
                .map(|i| registration.event(i, now, STATUS_CONNECTED, 0))
                .collect();
        }
        tracing::info!(
            kind = format_args!("{kind:#x}"),
            enumeration,
            devices = found.len(),
            "input device callback"
        );
        state.callbacks.push(registration);
        if enumeration == ASYNC_ENUMERATION {
            state.pending.append(&mut found);
        }
    }
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(registration.token) };
    }
    hub.deliver(found);
    S_OK
}
/// The system button callback (guide, share and the like): a registration and
/// its token; no callback ever runs. Its button filter comes between the
/// device and the context (six arguments), so it cannot share the
/// keyboard-layout handler below.
extern "system" fn register_button(
    _: This,
    _device: *const c_void,
    _button: u32,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    token(out)
}

/// Keyboard layout callbacks: a registration and its token; the layout never
/// changes here.
extern "system" fn register_layout(
    _: This,
    _device: *const c_void,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    token(out)
}

fn forget(this: This, token: u64) {
    let mut state = hub(this).state();
    state.callbacks.retain(|r| r.token != token);
    state.pending.retain(|e| e.registration.token != token);
}
extern "system" fn stop_callback(this: This, token: u64) {
    forget(this, token);
}
/// Stops the callback, then waits up to `timeout` µs for a call of it that
/// is running; false on time-out, or from inside that callback (it cannot
/// wait for itself), as documented. Either way it is never called again.
extern "system" fn unregister_callback(this: This, token: u64, timeout: u64) -> bool {
    forget(this, token);
    let hub = hub(this);
    let me = std::thread::current().id();
    let deadline = Instant::now().checked_add(Duration::from_micros(timeout));
    let mut state = hub.state();
    loop {
        let running = state.running.iter().filter(|r| r.0 == token);
        if running.clone().any(|r| r.1 == me) {
            return false;
        }
        if running.count() == 0 {
            return true;
        }
        state = match deadline {
            None => hub.returned.wait(state).unwrap_or_else(PoisonError::into_inner),
            Some(deadline) => {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                let waited = hub.returned.wait_timeout(state, left);
                waited.unwrap_or_else(PoisonError::into_inner).0
            }
        };
    }
}

/// Dispatcher and aggregate device: no title of ours asks for them.
extern "system" fn create_dispatcher(_: This, out: Out) -> HRESULT {
    tracing::warn!("input dispatcher not implemented");
    fail(out, E_NOTIMPL)
}
extern "system" fn create_aggregate(_: This, _kind: u32, out: Out) -> HRESULT {
    tracing::warn!("aggregate input device not implemented");
    fail(out, E_NOTIMPL)
}
extern "system" fn find_by_id(this: This, id: *const [u8; 32], out: Out) -> HRESULT {
    if id.is_null() || out.is_null() {
        return fail(out, E_INVALIDARG);
    }
    // SAFETY: checked non-null; the title passes a device id.
    let id = unsafe { &*id };
    match hub(this).devices.iter().find(|d| d.info.id == *id
        && (d.index != MOUSE || hub(this).state().slots[MOUSE].connected)) {
        Some(device) => {
            // SAFETY: checked non-null.
            unsafe { out.write((device as *const Device).cast()) };
            S_OK
        }
        None => fail(out, DEVICE_NOT_FOUND),
    }
}
/// Lookup by object, platform handle or platform string: our devices have
/// none of these.
extern "system" fn find_device(_: This, _value: *const c_void, out: Out) -> HRESULT {
    fail(out, DEVICE_NOT_FOUND)
}
extern "system" fn enable_oem_device(
    _: This,
    _vendor: u16,
    _product: u16,
    _interface: u8,
    _collection: u8,
) -> HRESULT {
    S_OK
}
extern "system" fn set_focus_policy(_: This, _policy: u32) {}

static INPUT: Table<30> = Table([
    no_interface as *const (),        // 0x00
    add_ref as *const (),             // 0x08 AddRef
    add_ref as *const (),             // 0x10 Release
    timestamp as *const (),           // 0x18
    current_reading as *const (),     // 0x20
    next_reading as *const (),        // 0x28
    previous_reading as *const (),    // 0x30
    temporal_reading as *const (),    // 0x38
    register_reading as *const (),    // 0x40
    register_device as *const (),     // 0x48
    register_button as *const (),     // 0x50 guide button
    register_layout as *const (),     // 0x58 keyboard layout
    stop_callback as *const (),       // 0x60
    unregister_callback as *const (), // 0x68
    create_dispatcher as *const (),   // 0x70
    create_aggregate as *const (),    // 0x78
    find_by_id as *const (),          // 0x80
    find_device as *const (),         // 0x88 by object
    find_device as *const (),         // 0x90 by platform handle
    find_device as *const (),         // 0x98 by platform string
    enable_oem_device as *const (),   // 0xa0
    set_focus_policy as *const (),    // 0xa8
    beyond_input::<0xb0> as *const (),
    beyond_input::<0xb8> as *const (),
    beyond_input::<0xc0> as *const (),
    beyond_input::<0xc8> as *const (),
    beyond_input::<0xd0> as *const (),
    beyond_input::<0xd8> as *const (),
    beyond_input::<0xe0> as *const (),
    beyond_input::<0xe8> as *const (),
]);

extern "system" fn device_info(this: *const Device) -> *const DeviceInfo {
    // SAFETY: one of our devices.
    unsafe { &(*this).info }
}
extern "system" fn device_status(this: *const Device) -> u32 {
    // SAFETY: one of our devices.
    let device = unsafe { &*this };
    if device.hub().state().slots[device.index].connected {
        STATUS_CONNECTED
    } else {
        0
    }
}
// shortcut: trigger motors are dropped (XInput has none). The host API that
// drives them without a redistributable is Windows.Gaming.Input (WinRT
// `Gamepad.Vibration`), which needs WinRT bindings this crate lacks outside
// diagnostics builds; the title sends trigger levels in slot 0x50.
/// `GameInputBatteryState`: four rates and capacities, then the status.
#[repr(C)]
struct BatteryState {
    charge_rate: f32,
    max_charge_rate: f32,
    remaining_capacity: f32,
    full_charge_capacity: f32,
    status: i32,
}

/// `GetBatteryState`: XInput does not say, so the status is
/// `GameInputBatteryUnknown` with no figures.
extern "system" fn battery_state(_: *const Device, out: *mut BatteryState) {
    const UNKNOWN: i32 = -1;
    if !out.is_null() {
        // SAFETY: the title passes room for the structure.
        unsafe {
            out.write(BatteryState {
                charge_rate: 0.0,
                max_charge_rate: 0.0,
                remaining_capacity: 0.0,
                full_charge_capacity: 0.0,
                status: UNKNOWN,
            });
        }
    }
}

/// `IsForceFeedbackMotorPoweredOn`: no force-feedback motors are reported.
extern "system" fn motor_powered_on(_: *const Device, _motor: u32) -> bool {
    false
}

/// `AcquireExclusiveRawDeviceAccess`: raw device access is not offered.
extern "system" fn exclusive_raw_access(_: *const Device, _timeout_us: u64) -> bool {
    false
}

extern "system" fn set_rumble(this: *const Device, params: *const [f32; 4]) {
    // SAFETY: one of our devices.
    let device = unsafe { &*this };
    let one_pad = device.hub().one_pad;
    if device.index >= PADS && !(one_pad && device.index == FALLBACK) {
        return;
    }
    let [low, high, ..] = if params.is_null() {
        [0.0; 4]
    } else {
        // SAFETY: checked non-null; four motor levels.
        unsafe { *params }
    };
    let speed = |level: f32| (level.clamp(0.0, 1.0) * f32::from(u16::MAX)) as u16;
    let mut source = lock(&device.hub().source);
    if one_pad {
        // The one pad is every host pad.
        for slot in 0..PADS {
            if source.pad(slot).is_some() {
                source.rumble(slot, speed(low), speed(high));
            }
        }
    } else {
        source.rumble(device.index, speed(low), speed(high));
    }
}
extern "system" fn unsupported<const SLOT: usize>(_: *const c_void) -> HRESULT {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input device method not implemented"
    );
    E_NOTIMPL
}

/// Past the methods we know, so that a method a newer title adds logs
/// instead of jumping into whatever follows the table. The input object's.
extern "system" fn beyond_input<const SLOT: usize>(_: *const c_void) -> HRESULT {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input object method not implemented"
    );
    E_NOTIMPL
}

/// The same for a device's.
extern "system" fn beyond_device<const SLOT: usize>(_: *const c_void) -> HRESULT {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input device method not implemented"
    );
    E_NOTIMPL
}

/// The same for a reading's. Its methods return a bool, a count, a value or
/// nothing, never a result code, so this answers 0 like the unwritten ones.
extern "system" fn beyond_reading<const SLOT: usize>(_: *const c_void) -> usize {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input reading method not implemented"
    );
    0
}

static DEVICE: Table<29> = Table([
    no_interface as *const (),        // 0x00
    add_ref as *const (),             // 0x08 AddRef
    add_ref as *const (),             // 0x10 Release
    device_info as *const (),         // 0x18
    device_status as *const (),       // 0x20
    battery_state as *const (),       // 0x28 battery
    unsupported::<0x30> as *const (), // force feedback
    motor_powered_on as *const (),    // 0x38 force feedback motor powered on
    unsupported::<0x40> as *const (), //
    unsupported::<0x48> as *const (), // haptics
    set_rumble as *const (),          // 0x50
    unsupported::<0x58> as *const (), // input synchronization
    unsupported::<0x60> as *const (), //
    unsupported::<0x68> as *const (), // power off
    unsupported::<0x70> as *const (), // raw device access
    unsupported::<0x78> as *const (), //
    unsupported::<0x80> as *const (), //
    unsupported::<0x88> as *const (), //
    unsupported::<0x90> as *const (), //
    unsupported::<0x98> as *const (), //
    exclusive_raw_access as *const (), // 0xa0 exclusive raw device access
    beyond_device::<0xa8> as *const (),
    beyond_device::<0xb0> as *const (),
    beyond_device::<0xb8> as *const (),
    beyond_device::<0xc0> as *const (),
    beyond_device::<0xc8> as *const (),
    beyond_device::<0xd0> as *const (),
    beyond_device::<0xd8> as *const (),
    beyond_device::<0xe0> as *const (),
]);

fn reading<'a>(this: *const Reading) -> &'a Reading {
    // SAFETY: a reading we handed out and the title still holds.
    unsafe { &*this }
}
extern "system" fn reading_add_ref(this: *const Reading) -> u32 {
    reading(this).refs.fetch_add(1, Ordering::Relaxed) + 1
}
extern "system" fn reading_release(this: *const Reading) -> u32 {
    let left = reading(this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: the last reference is gone; `Ref::new` boxed it.
        drop(unsafe { Box::from_raw(this.cast_mut()) });
    }
    left
}
extern "system" fn input_kind(this: *const Reading) -> u32 {
    reading(this).kind()
}
extern "system" fn sequence_number(this: *const Reading, kind: u32) -> u64 {
    let reading = reading(this);
    if reading.kind() & kind != 0 {
        reading.sequence
    } else {
        0
    }
}
extern "system" fn reading_timestamp(this: *const Reading) -> u64 {
    reading(this).timestamp
}
extern "system" fn reading_device(this: *const Reading, out: *mut *const Device) {
    if !out.is_null() {
        // SAFETY: checked non-null; devices need no reference.
        unsafe { out.write(reading(this).device) };
    }
}
extern "system" fn key_count(this: *const Reading) -> u32 {
    match &reading(this).value {
        Value::Keys(keys) => keys.len() as u32,
        _ => 0,
    }
}
extern "system" fn key_state(this: *const Reading, count: u32, out: *mut KeyState) -> u32 {
    let Value::Keys(keys) = &reading(this).value else {
        return 0;
    };
    if out.is_null() {
        return 0;
    }
    let n = keys.len().min(count as usize);
    // SAFETY: the title passes room for `count` keys.
    unsafe { std::ptr::copy_nonoverlapping(keys.as_ptr(), out, n) };
    n as u32
}
extern "system" fn gamepad_state(this: *const Reading, out: *mut PadState) -> bool {
    let r = reading(this);
    match &r.value {
        Value::Pad(state) if !out.is_null() => {
            // SAFETY: checked non-null.
            unsafe { out.write(*state) };
            PAD_DELIVERED_TS.fetch_max(r.timestamp, Ordering::Relaxed);
            true
        }
        _ => false,
    }
}
extern "system" fn mouse_state(this: *const Reading, out: *mut MouseState) -> bool {
    if let Value::Mouse(state) = &reading(this).value && !out.is_null() {
        // SAFETY: the caller supplies room for one v0 mouse state.
        unsafe { out.write(*state) };
        return true;
    }
    false
}
/// `GetRawReport`: no raw reports; the out pointer is cleared so a title
/// never reads a stale one.
extern "system" fn raw_report(_: *const c_void, out: *mut *mut c_void) -> bool {
    if !out.is_null() {
        // SAFETY: the title passes room for a pointer or null.
        unsafe { out.write(std::ptr::null_mut()) };
    }
    false
}

/// Kinds our devices do not have: no count, no state.
extern "system" fn nothing(_: *const c_void) -> usize {
    0
}

static READING: Table<33> = Table([
    no_interface as *const (),      // 0x00
    reading_add_ref as *const (),   // 0x08
    reading_release as *const (),   // 0x10
    input_kind as *const (),        // 0x18
    sequence_number as *const (),   // 0x20
    reading_timestamp as *const (), // 0x28
    reading_device as *const (),    // 0x30
    raw_report as *const (),        // 0x38 raw report
    nothing as *const (),           // 0x40 controller axes, buttons, switches
    nothing as *const (),           // 0x48
    nothing as *const (),           // 0x50
    nothing as *const (),           // 0x58
    nothing as *const (),           // 0x60
    nothing as *const (),           // 0x68
    key_count as *const (),         // 0x70
    key_state as *const (),         // 0x78
    mouse_state as *const (),       // 0x80 mouse
    nothing as *const (),           // 0x88 touch
    nothing as *const (),           // 0x90
    nothing as *const (),           // 0x98 motion
    nothing as *const (),           // 0xa0 arcade stick
    nothing as *const (),           // 0xa8 flight stick
    gamepad_state as *const (),     // 0xb0
    nothing as *const (),           // 0xb8 racing wheel
    nothing as *const (),           // 0xc0 UI navigation
    beyond_reading::<0xc8> as *const (),
    beyond_reading::<0xd0> as *const (),
    beyond_reading::<0xd8> as *const (),
    beyond_reading::<0xe0> as *const (),
    beyond_reading::<0xe8> as *const (),
    beyond_reading::<0xf0> as *const (),
    beyond_reading::<0xf8> as *const (),
    beyond_reading::<0x100> as *const (),
]);

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "gameinput",
        dlls: &["gameinput.dll"],
        // Titles import it by ordinal only.
        exports: vec![HleExport {
            name: "#1",
            address: GameInputCreate as *const () as usize,
        }],
    }
}

/// Native mouse capture & radian-hook shared state (`#[cfg(windows)]` + tests).
const DEFAULT_MOUSE_SENS: f32 = 0.0015;
const MIN_MOUSE_SENS: f32 = 0.00005;
const MAX_MOUSE_SENS: f32 = 0.05;
const DEFAULT_WHEEL_SENS: f32 = 0.008;
const MIN_WHEEL_SENS: f32 = 0.0005;
const MAX_WHEEL_SENS: f32 = 0.1;
const WHEEL_DEADZONE: f32 = 0.28;
const WHEEL_MIN_DEFLECTION: f32 = 0.90;
const WHEEL_MIN_PHASE_US: u64 = 45_000;
const WHEEL_STALL_CAP_US: u64 = 500_000;

/// The native mouse path: only with MOUSE AND KEYBOARD on in F1 (`VICTORY_MNK=1`), as the
/// rest of the keyboard and mouse input; `VICTORY_NATIVE_MOUSE=0` turns it off even then.
static NATIVE_MOUSE_ON: LazyLock<bool> = LazyLock::new(|| {
    std::env::var_os("VICTORY_MNK").is_some_and(|v| v == "1")
        && std::env::var_os("VICTORY_NATIVE_MOUSE").is_none_or(|v| v != "0")
});
static MOUSE_INVERT_Y: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("VICTORY_MOUSE_INVERT_Y").is_some_and(|v| v == "1"));
static WHEEL_SCROLL_INVERT: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("VICTORY_WHEEL_SCROLL_INVERT").is_some_and(|v| v == "1"));
static MOUSE_SENS_BITS: LazyLock<AtomicU32> = LazyLock::new(|| {
    let sens = std::env::var("VICTORY_MOUSE_SENS")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_MOUSE_SENS)
        .clamp(MIN_MOUSE_SENS, MAX_MOUSE_SENS);
    AtomicU32::new(sens.to_bits())
});
static WHEEL_SENS_BITS: LazyLock<AtomicU32> = LazyLock::new(|| {
    let sens = std::env::var("VICTORY_WHEEL_SENS")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_WHEEL_SENS)
        .clamp(MIN_WHEEL_SENS, MAX_WHEEL_SENS);
    AtomicU32::new(sens.to_bits())
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum WheelPhase {
    #[default]
    Idle,
    PreRelease {
        rt: bool,
        start_us: u64,
        start_engine_ms: Option<u32>,
    },
    Pulse {
        rt: bool,
        start_us: u64,
        start_engine_ms: Option<u32>,
    },
    Gap {
        rt: bool,
        start_us: u64,
        start_engine_ms: Option<u32>,
    },
}

#[derive(Clone, Copy, Debug, Default)]
struct WheelState {
    active: bool,
    cursor_initialized: bool,
    cx: f32,
    cy: f32,
    wheel_rem: i32,
    scroll_steps: i32,
    phase: WheelPhase,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct RadialWheelOut {
    right_x: f32,
    right_y: f32,
    lt_override: Option<f32>,
    rt_override: Option<f32>,
}

#[derive(Clone, Copy, Debug, Default)]
struct WheelStepCtx {
    now_us: u64,
    engine_time_ms: Option<u32>,
    pad_delivered_ts: u64,
    base_lt: f32,
    base_rt: f32,
}

static WHEEL_STATE: Mutex<WheelState> = Mutex::new(WheelState {
    active: false,
    cursor_initialized: false,
    cx: 0.0,
    cy: 0.0,
    wheel_rem: 0,
    scroll_steps: 0,
    phase: WheelPhase::Idle,
});

static PAD_DELIVERED_TS: AtomicU64 = AtomicU64::new(0);
static USER_WANT_CAPTURE: AtomicBool = AtomicBool::new(true);
static CAPTURED: AtomicBool = AtomicBool::new(false);
static SWALLOW_LMB: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static GAME_HWND: AtomicUsize = AtomicUsize::new(0);
static RAW_DX: AtomicI32 = AtomicI32::new(0);
static RAW_DY: AtomicI32 = AtomicI32::new(0);
static BLEND_LATCH: Mutex<(usize, u64, i32, i32)> = Mutex::new((0, 0, 0, 0));

fn should_capture_mouse(enabled: bool, user_wants: bool, focused: bool, in_menu: bool) -> bool {
    enabled && user_wants && focused && !in_menu
}

pub fn native_mouse_enabled() -> bool {
    *NATIVE_MOUSE_ON
}

pub fn mouse_captured() -> bool {
    CAPTURED.load(Ordering::Relaxed)
}

pub fn mouse_sensitivity() -> f32 {
    f32::from_bits(MOUSE_SENS_BITS.load(Ordering::Relaxed))
}

pub fn wheel_sensitivity() -> f32 {
    f32::from_bits(WHEEL_SENS_BITS.load(Ordering::Relaxed))
}

pub fn mouse_invert_y() -> bool {
    *MOUSE_INVERT_Y
}

pub fn wheel_scroll_invert() -> bool {
    *WHEEL_SCROLL_INVERT
}

pub fn adjust_mouse_sensitivity(factor: f32) -> f32 {
    let current = mouse_sensitivity();
    let next = (current * factor).clamp(MIN_MOUSE_SENS, MAX_MOUSE_SENS);
    MOUSE_SENS_BITS.store(next.to_bits(), Ordering::Relaxed);
    tracing::info!(sensitivity = format_args!("{next:.5}"), "native mouse sensitivity updated");
    next
}

fn overlay_mouse_mapping(
    seat: VehicleSeat,
    wheel_active: bool,
    lmb: bool,
    rmb: bool,
    mmb: bool,
) -> (u32, f32, f32) {
    let mmb_btn = if mmb { RIGHT_STICK } else { 0 };
    if seat == VehicleSeat::Driver {
        if wheel_active {
            (mmb_btn, 0.0, 0.0)
        } else {
            let mut buttons = mmb_btn;
            if rmb {
                buttons |= LEFT_SHOULDER;
            }
            if lmb {
                buttons |= RIGHT_SHOULDER;
            }
            (buttons, 0.0, 0.0)
        }
    } else {
        (
            mmb_btn,
            if rmb { 1.0 } else { 0.0 },
            if lmb { 1.0 } else { 0.0 },
        )
    }
}

fn phase_ready(
    start_us: u64,
    start_engine_ms: Option<u32>,
    ctx: WheelStepCtx,
    min_with_engine_us: u64,
    fallback_us: u64,
) -> bool {
    let elapsed_us = ctx.now_us.saturating_sub(start_us);
    if elapsed_us >= WHEEL_STALL_CAP_US {
        return true;
    }
    match (start_engine_ms, ctx.engine_time_ms) {
        (Some(start_ms), Some(cur_ms)) => {
            elapsed_us >= min_with_engine_us
                && cur_ms != start_ms
                && ctx.pad_delivered_ts >= start_us
        }
        _ => elapsed_us >= fallback_us,
    }
}

fn trigger_override(rt: bool, value: f32) -> (Option<f32>, Option<f32>) {
    if rt {
        (None, Some(value))
    } else {
        (Some(value), None)
    }
}

fn step_radial_wheel(
    ws: &mut WheelState,
    wheel_active: bool,
    dx: i32,
    dy: i32,
    sens: f32,
    ctx: WheelStepCtx,
) -> RadialWheelOut {
    if !wheel_active {
        *ws = WheelState::default();
        return RadialWheelOut::default();
    }
    let (rx, ry) = if !ws.cursor_initialized {
        ws.active = true;
        ws.cursor_initialized = true;
        ws.cx = 0.0;
        ws.cy = 0.0;
        (0.0, 0.0)
    } else {
        ws.cx += (dx as f32) * sens;
        ws.cy += -(dy as f32) * sens;
        let r = ws.cx.hypot(ws.cy);
        if r > 1.0 {
            ws.cx /= r;
            ws.cy /= r;
        }
        let r = ws.cx.hypot(ws.cy);
        if r < WHEEL_DEADZONE {
            (0.0, 0.0)
        } else {
            let out = r.clamp(WHEEL_MIN_DEFLECTION, 1.0);
            (ws.cx / r * out, ws.cy / r * out)
        }
    };

    let begin_notch = |rt: bool, already_zero: bool| -> (WheelPhase, (Option<f32>, Option<f32>)) {
        let trigger_down = if already_zero {
            false
        } else if rt {
            ctx.base_rt >= 0.5
        } else {
            ctx.base_lt >= 0.5
        };
        if trigger_down {
            (
                WheelPhase::PreRelease {
                    rt,
                    start_us: ctx.now_us,
                    start_engine_ms: ctx.engine_time_ms,
                },
                trigger_override(rt, 0.0),
            )
        } else {
            (
                WheelPhase::Pulse {
                    rt,
                    start_us: ctx.now_us,
                    start_engine_ms: ctx.engine_time_ms,
                },
                trigger_override(rt, 1.0),
            )
        }
    };

    let (lt_override, rt_override) = match ws.phase {
        WheelPhase::Idle => {
            if ws.scroll_steps != 0 {
                let rt = ws.scroll_steps < 0;
                if rt {
                    ws.scroll_steps += 1;
                } else {
                    ws.scroll_steps -= 1;
                }
                let (next_phase, ov) = begin_notch(rt, false);
                ws.phase = next_phase;
                ov
            } else {
                (None, None)
            }
        }
        WheelPhase::PreRelease {
            rt,
            start_us,
            start_engine_ms,
        } => {
            if phase_ready(start_us, start_engine_ms, ctx, 0, WHEEL_MIN_PHASE_US) {
                ws.phase = WheelPhase::Pulse {
                    rt,
                    start_us: ctx.now_us,
                    start_engine_ms: ctx.engine_time_ms,
                };
                trigger_override(rt, 1.0)
            } else {
                trigger_override(rt, 0.0)
            }
        }
        WheelPhase::Pulse {
            rt,
            start_us,
            start_engine_ms,
        } => {
            if phase_ready(
                start_us,
                start_engine_ms,
                ctx,
                WHEEL_MIN_PHASE_US,
                WHEEL_MIN_PHASE_US,
            ) {
                ws.phase = WheelPhase::Gap {
                    rt,
                    start_us: ctx.now_us,
                    start_engine_ms: ctx.engine_time_ms,
                };
                trigger_override(rt, 0.0)
            } else {
                trigger_override(rt, 1.0)
            }
        }
        WheelPhase::Gap {
            rt,
            start_us,
            start_engine_ms,
        } => {
            if phase_ready(
                start_us,
                start_engine_ms,
                ctx,
                WHEEL_MIN_PHASE_US,
                WHEEL_MIN_PHASE_US,
            ) {
                if ws.scroll_steps != 0 {
                    let next_rt = ws.scroll_steps < 0;
                    if next_rt {
                        ws.scroll_steps += 1;
                    } else {
                        ws.scroll_steps -= 1;
                    }
                    let (next_phase, ov) = begin_notch(next_rt, next_rt == rt);
                    ws.phase = next_phase;
                    ov
                } else {
                    ws.phase = WheelPhase::Idle;
                    (None, None)
                }
            } else {
                trigger_override(rt, 0.0)
            }
        }
    };

    RadialWheelOut {
        right_x: rx,
        right_y: ry,
        lt_override,
        rt_override,
    }
}

fn queue_wheel_scroll(ws: &mut WheelState, delta: i16, invert: bool) {
    if !ws.active || delta == 0 {
        return;
    }
    let signed = if invert {
        -i32::from(delta)
    } else {
        i32::from(delta)
    };
    ws.wheel_rem += signed;
    let notches = ws.wheel_rem / 120;
    if notches != 0 {
        ws.wheel_rem %= 120;
        ws.scroll_steps = (ws.scroll_steps + notches).clamp(-6, 6);
    }
}

/// Called once, before the title or its input polling starts. The private
/// bundle owns the watcher even if a raw CLI also inherited a legacy path.
#[cfg(windows)]
pub fn bind_trainer_storage(root: &std::path::Path) -> Result<(), &'static str> {
    script_mute::bind(root)?;
    victory_gpu::hotkeys::reserve_trainer_keys();
    Ok(())
}

/// Independent of the host panel's own capture state.
#[cfg(windows)]
pub fn trainer_menu_muted() -> bool {
    script_mute::is_muted()
}

/// True while either overlay has requested gameplay input muting.
pub(crate) fn script_runtime_input_muted() -> bool {
    trainer::muted() || script_mute::is_muted()
}

#[path = "trainer.rs"]
pub mod trainer;

/// Built-in or explicit legacy CLI input mute watcher.
///
/// When an external script runtime is active, a script can set the top-level
/// boolean `"input_muted": true` in its persisted JSON storage under
/// `<VICTORY_SCRIPT_RUNTIME_DIR>\scripts\.data\*.json` while an overlay menu
/// is open. `victory-hle` then delivers neutral pad/key/mouse state to the
/// title (keeping connected pads alive so the title never shows a "controller
/// disconnected" prompt) while the overlay continues reading raw host input.
///
/// When neither runtime is active, every call takes a single
/// `OnceLock` check with zero filesystem I/O. Files whose modification time
/// predates watcher initialization are ignored so a stale `"input_muted": true`
/// left behind by a crashed run can never lock out input on the next launch.
mod script_mute {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant, SystemTime};

    const ENV_DIR: &str = "VICTORY_SCRIPT_RUNTIME_DIR";
    const POLL_INTERVAL: Duration = Duration::from_millis(16);
    const RELEASE_GRACE: Duration = Duration::from_millis(220);
    const MAX_JSON_BYTES: u64 = 64 * 1024;

    #[cfg(windows)]
    static DATA_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    static ACTIVE: AtomicBool = AtomicBool::new(false);
    #[cfg(windows)]
    static IN_GRACE: AtomicBool = AtomicBool::new(false);
    #[cfg(windows)]
    static WATCHER: OnceLock<Mutex<Watcher>> = OnceLock::new();

    #[derive(Debug)]
    struct CachedFile {
        path: PathBuf,
        mtime: Option<SystemTime>,
        len: u64,
        muted: bool,
    }

    pub(super) struct Watcher {
        min_mtime: SystemTime,
        last_poll: Option<Instant>,
        files: Vec<CachedFile>,
        raw_muted: bool,
        grace_until: Option<Instant>,
    }

    impl Watcher {
        pub(super) fn new(min_mtime: SystemTime) -> Self {
            Self {
                min_mtime,
                last_poll: None,
                files: Vec::new(),
                raw_muted: false,
                grace_until: None,
            }
        }

        /// Polls `dir` at most once every [`POLL_INTERVAL`], updates release-grace
        /// state, and returns whether gameplay input should be muted on this tick.
        pub(super) fn poll(
            &mut self,
            dir: &Path,
            now: Instant,
            any_button_or_key_held: bool,
        ) -> bool {
            let mut just_entered_grace = false;
            let should_scan = self
                .last_poll
                .is_none_or(|prev| now.duration_since(prev) >= POLL_INTERVAL);
            if should_scan {
                self.last_poll = Some(now);
                let prev_raw = self.raw_muted;
                self.raw_muted = self.scan_dir(dir);
                if prev_raw && !self.raw_muted {
                    self.grace_until = Some(now + RELEASE_GRACE);
                    just_entered_grace = true;
                } else if self.raw_muted {
                    self.grace_until = None;
                }
            }
            if self.raw_muted {
                return true;
            }
            if !just_entered_grace
                && let Some(until) = self.grace_until
                && (!any_button_or_key_held || now >= until)
            {
                self.grace_until = None;
            }
            self.grace_until.is_some()
        }

        #[cfg(any(windows, test))]
        pub(super) fn in_grace(&self) -> bool {
            !self.raw_muted && self.grace_until.is_some()
        }

        fn scan_dir(&mut self, dir: &Path) -> bool {
            let entries = match std::fs::read_dir(dir) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    self.files.clear();
                    return false;
                }
                // Transient I/O / sharing errors: keep last known state and retry next tick.
                Err(_) => return self.raw_muted,
            };
            let mut next_files = Vec::new();
            let mut any_muted = false;
            for entry in entries.flatten() {
                let path = entry.path();
                if !path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("json"))
                {
                    continue;
                }
                let prev = self.files.iter().find(|f| f.path == path);
                let Ok(meta) = entry.metadata() else {
                    if let Some(p) = prev {
                        any_muted |= p.muted;
                        next_files.push(CachedFile {
                            path,
                            mtime: p.mtime,
                            len: p.len,
                            muted: p.muted,
                        });
                    }
                    continue;
                };
                if !meta.is_file() || meta.len() > MAX_JSON_BYTES {
                    continue;
                }
                let mtime = meta.modified().ok();
                let len = meta.len();
                let fresh = mtime.is_some_and(|t| t >= self.min_mtime);
                let cached = if let Some(p) = prev
                    && p.mtime == mtime
                    && p.len == len
                {
                    CachedFile {
                        path,
                        mtime,
                        len,
                        muted: if fresh { p.muted } else { false },
                    }
                } else if !fresh {
                    CachedFile {
                        path,
                        mtime,
                        len,
                        muted: false,
                    }
                } else {
                    match std::fs::read_to_string(&path)
                        .ok()
                        .and_then(|text| parse_input_muted(&text))
                    {
                        Some(muted) => CachedFile {
                            path,
                            mtime,
                            len,
                            muted,
                        },
                        // Preserve prior state if the writer briefly holds/truncates the file.
                        None => CachedFile {
                            path,
                            mtime: prev.and_then(|p| p.mtime),
                            len: prev.map_or(0, |p| p.len),
                            muted: prev.is_some_and(|p| p.muted),
                        },
                    }
                };
                any_muted |= cached.muted;
                next_files.push(cached);
            }
            self.files = next_files;
            any_muted
        }
    }

    /// Parses a complete JSON object and returns whether its top-level
    /// `"input_muted"` field is boolean `true` (last occurrence wins per RFC 8259).
    /// Returns `None` for truncated or unbalanced JSON so mid-write reads retry.
    pub(super) fn parse_input_muted(text: &str) -> Option<bool> {
        let bytes = text.as_bytes();
        let len = bytes.len();
        let mut i = 0;
        let mut depth: i32 = 0;
        let mut saw_root_object = false;
        let mut expecting_key = false;
        let mut result: Option<bool> = None;

        let skip_ws = |idx: &mut usize| {
            while *idx < len && bytes[*idx].is_ascii_whitespace() {
                *idx += 1;
            }
        };

        while i < len {
            skip_ws(&mut i);
            if i >= len {
                break;
            }
            match bytes[i] {
                b'{' => {
                    if depth == 0 {
                        saw_root_object = true;
                    }
                    depth += 1;
                    expecting_key = depth == 1;
                    i += 1;
                }
                b'}' => {
                    if depth == 0 {
                        return None;
                    }
                    depth -= 1;
                    expecting_key = false;
                    i += 1;
                }
                b'[' => {
                    depth += 1;
                    expecting_key = false;
                    i += 1;
                }
                b']' => {
                    if depth == 0 {
                        return None;
                    }
                    depth -= 1;
                    expecting_key = false;
                    i += 1;
                }
                b',' => {
                    expecting_key = depth == 1;
                    i += 1;
                }
                b'"' => {
                    let start = i + 1;
                    i += 1;
                    let mut escaped = false;
                    let mut closed = false;
                    while i < len {
                        let b = bytes[i];
                        i += 1;
                        if escaped {
                            escaped = false;
                        } else if b == b'\\' {
                            escaped = true;
                        } else if b == b'"' {
                            closed = true;
                            break;
                        }
                    }
                    if !closed {
                        return None;
                    }
                    if depth == 1 && expecting_key {
                        let end = i - 1;
                        let is_target = &bytes[start..end] == b"input_muted";
                        expecting_key = false;
                        skip_ws(&mut i);
                        if i < len && bytes[i] == b':' {
                            i += 1;
                            skip_ws(&mut i);
                            if is_target {
                                if bytes[i..].starts_with(b"true")
                                    && bytes.get(i + 4).is_none_or(|b| {
                                        matches!(b, b',' | b'}' | b' ' | b'\t' | b'\r' | b'\n')
                                    })
                                {
                                    result = Some(true);
                                    i += 4;
                                } else {
                                    result = Some(false);
                                }
                            }
                        }
                    }
                }
                _ => {
                    i += 1;
                }
            }
        }
        if !saw_root_object || depth != 0 {
            return None;
        }
        Some(result.unwrap_or(false))
    }

    #[cfg(windows)]
    pub(super) fn bind(root: &Path) -> Result<(), &'static str> {
        DATA_DIR.set(Some(root.join("scripts").join(".data")))
            .map_err(|_| "input watcher already initialised")?;
        WATCHER.get_or_init(|| Mutex::new(Watcher::new(SystemTime::now())));
        Ok(())
    }

    #[cfg(windows)]
    fn data_dir() -> Option<&'static Path> {
        DATA_DIR
            .get_or_init(|| {
                let raw = std::env::var_os(ENV_DIR)?;
                let trimmed = raw.to_string_lossy();
                let trimmed = trimmed.trim();
                if trimmed.is_empty() {
                    return None;
                }
                let raw_dir = PathBuf::from(trimmed);
                let dir = std::path::absolute(&raw_dir).unwrap_or(raw_dir);
                Some(dir.join("scripts").join(".data"))
            })
            .as_deref()
    }

    pub(super) fn is_muted() -> bool {
        ACTIVE.load(Ordering::Relaxed)
    }

    #[cfg(windows)]
    pub(super) fn in_release_grace() -> bool {
        IN_GRACE.load(Ordering::Relaxed)
    }

    #[cfg(windows)]
    pub(super) fn update(any_button_or_key_held: bool) -> bool {
        let Some(dir) = data_dir() else {
            return false;
        };
        let watcher = WATCHER.get_or_init(|| Mutex::new(Watcher::new(SystemTime::now())));
        let mut w = super::lock(watcher);
        let muted = w.poll(dir, Instant::now(), any_button_or_key_held);
        let grace = w.in_grace();
        drop(w);
        ACTIVE.store(muted, Ordering::Relaxed);
        IN_GRACE.store(grace, Ordering::Relaxed);
        muted
    }
}

pub fn on_mouse_wheel(delta: i16) {
    #[cfg(windows)]
    let radial = crate::mousehook::is_radial_wheel_active();
    #[cfg(not(windows))]
    let radial = false;
    if !mouse_captured() || !radial || script_runtime_input_muted() {
        return;
    }
    let mut ws = lock(&WHEEL_STATE);
    if !ws.active {
        ws.active = true;
    }
    queue_wheel_scroll(&mut ws, delta, wheel_scroll_invert());
}

/// Drains `(dx, dy)` mouse counts once per frame tick while still sharing the
/// exact same frame delta if a second blending camera reads a different
/// `LookInputBlock` within 1.5 ms.
pub fn take_mouse_delta_for_block(block_addr: usize) -> (i32, i32) {
    take_mouse_delta_at(block_addr, now())
}

fn take_mouse_delta_at(block_addr: usize, now_us: u64) -> (i32, i32) {
    if !mouse_captured() || script_runtime_input_muted() {
        RAW_DX.store(0, Ordering::Relaxed);
        RAW_DY.store(0, Ordering::Relaxed);
        return (0, 0);
    }
    #[cfg(windows)]
    if crate::mousehook::is_radial_wheel_active() {
        return (0, 0);
    }
    {
        let mut ws = lock(&WHEEL_STATE);
        if ws.active {
            *ws = WheelState::default();
            RAW_DX.store(0, Ordering::Relaxed);
            RAW_DY.store(0, Ordering::Relaxed);
            *lock(&BLEND_LATCH) = (0, 0, 0, 0);
            return (0, 0);
        }
    }
    let mut latch = lock(&BLEND_LATCH);
    let (last_block, last_us, last_dx, last_dy) = *latch;
    if block_addr != 0
        && last_block != 0
        && block_addr != last_block
        && now_us.saturating_sub(last_us) < 1_500
    {
        return (last_dx, last_dy);
    }
    let dx = RAW_DX.swap(0, Ordering::AcqRel);
    let dy = RAW_DY.swap(0, Ordering::AcqRel);
    *latch = (block_addr, now_us, dx, dy);
    (dx, dy)
}

#[cfg(windows)]
pub fn register_raw_mouse(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::Input::{RAWINPUTDEVICE, RegisterRawInputDevices};
    if !native_mouse_enabled() || hwnd.is_null() {
        return;
    }
    GAME_HWND.store(hwnd as usize, Ordering::Relaxed);
    let rid = RAWINPUTDEVICE {
        usUsagePage: 0x01,
        usUsage: 0x02,
        dwFlags: 0,
        hwndTarget: hwnd,
    };
    // SAFETY: valid single RAWINPUTDEVICE entry pointing to `hwnd`.
    let ok = unsafe { RegisterRawInputDevices(&rid, 1, size_of::<RAWINPUTDEVICE>() as u32) };
    if ok == 0 {
        tracing::warn!(
            error = %std::io::Error::last_os_error(),
            "RegisterRawInputDevices(mouse) failed"
        );
    } else {
        tracing::info!("registered raw mouse input on title window");
    }
}

#[cfg(windows)]
fn notify_window_cursor(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HTCLIENT, PostMessageW, WM_MOUSEMOVE, WM_SETCURSOR,
    };
    if hwnd.is_null() {
        return;
    }
    // SAFETY: triggers the title window thread to re-run `WM_SETCURSOR` immediately.
    unsafe {
        let _ = PostMessageW(
            hwnd,
            WM_SETCURSOR,
            hwnd as usize,
            (HTCLIENT as isize) | ((WM_MOUSEMOVE as isize) << 16),
        );
    }
}

#[cfg(windows)]
pub fn refresh_cursor_clip(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::WindowsAndMessaging::{ClipCursor, GetClientRect};
    if !mouse_captured() || hwnd.is_null() {
        return;
    }
    let mut rect = RECT::default();
    // SAFETY: `hwnd` is a live title window handle.
    if unsafe { GetClientRect(hwnd, &mut rect) } == 0 {
        return;
    }
    let mut tl = POINT {
        x: rect.left,
        y: rect.top,
    };
    let mut br = POINT {
        x: rect.right,
        y: rect.bottom,
    };
    // SAFETY: valid window and POINT outputs.
    unsafe {
        if ClientToScreen(hwnd, &mut tl) == 0 || ClientToScreen(hwnd, &mut br) == 0 {
            return;
        }
    }
    if br.x - tl.x > 4 && br.y - tl.y > 4 {
        tl.x += 1;
        tl.y += 1;
        br.x -= 1;
        br.y -= 1;
    }
    let clip = RECT {
        left: tl.x,
        top: tl.y,
        right: br.x,
        bottom: br.y,
    };
    // SAFETY: valid screen rectangle.
    unsafe { ClipCursor(&clip) };
}

#[cfg(windows)]
pub fn apply_effective_capture(
    hwnd: windows_sys::Win32::Foundation::HWND,
    capture: bool,
    swallow_lmb: bool,
) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
    use windows_sys::Win32::UI::WindowsAndMessaging::ClipCursor;
    let capture = capture && native_mouse_enabled();
    let prev = CAPTURED.swap(capture, Ordering::SeqCst);
    if prev == capture {
        return;
    }
    RAW_DX.store(0, Ordering::Relaxed);
    RAW_DY.store(0, Ordering::Relaxed);
    let target_hwnd = if !hwnd.is_null() {
        GAME_HWND.store(hwnd as usize, Ordering::Relaxed);
        hwnd
    } else {
        GAME_HWND.load(Ordering::Relaxed) as windows_sys::Win32::Foundation::HWND
    };
    if capture {
        // SAFETY: plain virtual key query so exiting menu/clicking in cannot misfire.
        let lmb_down = unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON)) } < 0;
        SWALLOW_LMB.store(swallow_lmb || lmb_down, Ordering::Relaxed);
        refresh_cursor_clip(target_hwnd);
        notify_window_cursor(target_hwnd);
        tracing::info!("native mouse capture ACTIVE");
    } else {
        SWALLOW_LMB.store(false, Ordering::Relaxed);
        *lock(&WHEEL_STATE) = WheelState::default();
        // SAFETY: releases desktop cursor clip immediately.
        unsafe { ClipCursor(std::ptr::null()) };
        notify_window_cursor(target_hwnd);
        tracing::info!("native mouse capture RELEASED");
    }
}

#[cfg(windows)]
pub fn on_client_lbutton_down(hwnd: windows_sys::Win32::Foundation::HWND) -> bool {
    if !native_mouse_enabled() {
        return false;
    }
    if !hwnd.is_null() {
        GAME_HWND.store(hwnd as usize, Ordering::Relaxed);
    }
    USER_WANT_CAPTURE.store(true, Ordering::SeqCst);
    if crate::mousehook::is_menu_or_paused() || script_runtime_input_muted() {
        apply_effective_capture(hwnd, false, false);
        return false;
    }
    if !mouse_captured() {
        apply_effective_capture(hwnd, true, true);
        return true;
    }
    false
}

#[cfg(windows)]
pub fn toggle_user_mouse_capture(hwnd: windows_sys::Win32::Foundation::HWND) {
    if !native_mouse_enabled() {
        return;
    }
    let next = !USER_WANT_CAPTURE.load(Ordering::SeqCst);
    USER_WANT_CAPTURE.store(next, Ordering::SeqCst);
    let in_menu = crate::mousehook::is_menu_or_paused();
    apply_effective_capture(hwnd, should_capture_mouse(true, next, true, in_menu), false);
    tracing::info!(user_enabled = next, in_menu, "native mouse F9 toggle");
}

#[cfg(windows)]
pub fn on_window_unfocused(destroyed_hwnd: windows_sys::Win32::Foundation::HWND) {
    if !destroyed_hwnd.is_null() {
        let _ = GAME_HWND.compare_exchange(
            destroyed_hwnd as usize,
            0,
            Ordering::SeqCst,
            Ordering::Relaxed,
        );
    }
    apply_effective_capture(std::ptr::null_mut(), false, false);
}

#[cfg(windows)]
pub fn on_lbutton_up() {
    SWALLOW_LMB.store(false, Ordering::Relaxed);
}

#[cfg(windows)]
pub fn on_raw_input(hwnd: windows_sys::Win32::Foundation::HWND, lparam: isize) {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::Input::{
        GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTHEADER, RID_INPUT,
        RIM_TYPEMOUSE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, GetCursorPos, SetCursorPos};
    if !mouse_captured() || script_runtime_input_muted() {
        return;
    }
    let mut buf = [0u64; 8];
    let mut size = size_of_val(&buf) as u32;
    let handle = lparam as HRAWINPUT;
    // SAFETY: stack buffer large enough for standard `RAWINPUT` (48 bytes on x64).
    let read = unsafe {
        GetRawInputData(
            handle,
            RID_INPUT,
            buf.as_mut_ptr().cast(),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if read == u32::MAX || (read as usize) < size_of::<RAWINPUTHEADER>() {
        return;
    }
    // SAFETY: `buf` is 8-byte aligned and contains at least `RAWINPUTHEADER`.
    let raw = unsafe { &*(buf.as_ptr() as *const RAWINPUT) };
    if raw.header.dwType != RIM_TYPEMOUSE {
        return;
    }
    // SAFETY: `dwType == RIM_TYPEMOUSE`.
    let mouse = unsafe { &raw.data.mouse };
    if (mouse.usFlags & MOUSE_MOVE_ABSOLUTE) == 0 {
        RAW_DX.fetch_add(mouse.lLastX, Ordering::Relaxed);
        RAW_DY.fetch_add(mouse.lLastY, Ordering::Relaxed);
    } else if !hwnd.is_null() {
        let mut rect = RECT::default();
        let mut cur = POINT::default();
        // SAFETY: queries window center and cursor screen position for absolute-pointer fallback.
        unsafe {
            if GetClientRect(hwnd, &mut rect) != 0 && GetCursorPos(&mut cur) != 0 {
                let mut center = POINT {
                    x: (rect.right - rect.left) / 2,
                    y: (rect.bottom - rect.top) / 2,
                };
                if ClientToScreen(hwnd, &mut center) != 0 {
                    RAW_DX.fetch_add(cur.x - center.x, Ordering::Relaxed);
                    RAW_DY.fetch_add(cur.y - center.y, Ordering::Relaxed);
                    SetCursorPos(center.x, center.y);
                }
            }
        }
    }
}

/// Host input: XInput pads, the keyboard while our process has focus.
#[cfg(windows)]
mod host {
    use std::time::{Duration, Instant};

    use windows_sys::Win32::System::Power::{
        ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
    };
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, MAPVK_VK_TO_VSC_EX, MapVirtualKeyW, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
    };
    use windows_sys::Win32::UI::Input::XboxController::{
        XINPUT_GAMEPAD, XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_BACK,
        XINPUT_GAMEPAD_DPAD_DOWN, XINPUT_GAMEPAD_DPAD_LEFT, XINPUT_GAMEPAD_DPAD_RIGHT,
        XINPUT_GAMEPAD_DPAD_UP, XINPUT_GAMEPAD_LEFT_SHOULDER, XINPUT_GAMEPAD_LEFT_THUMB,
        XINPUT_GAMEPAD_LEFT_THUMB_DEADZONE, XINPUT_GAMEPAD_RIGHT_SHOULDER,
        XINPUT_GAMEPAD_RIGHT_THUMB, XINPUT_GAMEPAD_RIGHT_THUMB_DEADZONE, XINPUT_GAMEPAD_START,
        XINPUT_GAMEPAD_TRIGGER_THRESHOLD, XINPUT_GAMEPAD_X, XINPUT_GAMEPAD_Y, XINPUT_STATE,
        XINPUT_VIBRATION, XInputGetState, XInputSetState,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };

    use super::*;

    /// Asking XInput about an empty slot is slow; look again this often.
    const EMPTY_SLOT_RECHECK: Duration = Duration::from_secs(1);

    type GetState = unsafe extern "system" fn(u32, *mut XINPUT_STATE) -> u32;
    type SetState = unsafe extern "system" fn(u32, *const XINPUT_VIBRATION) -> u32;

    fn gameinput_shim() -> Option<(GetState, SetState)> {
        use windows_sys::Win32::Foundation::FreeLibrary;
        use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
        static API: std::sync::OnceLock<Option<(GetState, SetState)>> = std::sync::OnceLock::new();
        *API.get_or_init(|| {
            if !std::env::var_os("VICTORY_GAMEPAD_SHIM").is_some_and(|v| v == "1") {
                return None;
            }
            // Load only the installed GameInput DLL. Keep it loaded for the
            // lifetime of the cached, ABI-compatible XInput function pointers.
            unsafe {
                let module = LoadLibraryW(windows_sys::w!(r"C:\Program Files\Microsoft GameInput\x64\XInput1_3.dll"));
                if module.is_null() {
                    return None;
                }
                match (GetProcAddress(module, c"XInputGetState".as_ptr().cast()),
                       GetProcAddress(module, c"XInputSetState".as_ptr().cast())) {
                    (Some(get), Some(set)) => Some((
                        std::mem::transmute::<unsafe extern "system" fn() -> isize, GetState>(get),
                        std::mem::transmute::<unsafe extern "system" fn() -> isize, SetState>(set),
                    )),
                    _ => {
                        FreeLibrary(module);
                        None
                    }
                }
            }
        })
    }

    const BUTTONS: [(u16, u32); 14] = [
        (XINPUT_GAMEPAD_START, MENU),
        (XINPUT_GAMEPAD_BACK, VIEW),
        (XINPUT_GAMEPAD_A, A),
        (XINPUT_GAMEPAD_B, B),
        (XINPUT_GAMEPAD_X, X),
        (XINPUT_GAMEPAD_Y, Y),
        (XINPUT_GAMEPAD_DPAD_UP, UP),
        (XINPUT_GAMEPAD_DPAD_DOWN, DOWN),
        (XINPUT_GAMEPAD_DPAD_LEFT, LEFT),
        (XINPUT_GAMEPAD_DPAD_RIGHT, RIGHT),
        (XINPUT_GAMEPAD_LEFT_SHOULDER, LEFT_SHOULDER),
        (XINPUT_GAMEPAD_RIGHT_SHOULDER, RIGHT_SHOULDER),
        (XINPUT_GAMEPAD_LEFT_THUMB, LEFT_STICK),
        (XINPUT_GAMEPAD_RIGHT_THUMB, RIGHT_STICK),
    ];

    /// Raw values, no dead zone: titles apply their own.
    pub(super) fn convert(pad: &XINPUT_GAMEPAD) -> PadState {
        let stick = |v: i16| (f32::from(v) / 32767.0).max(-1.0);
        PadState {
            buttons: BUTTONS
                .iter()
                .filter(|(host, _)| pad.wButtons & host != 0)
                .fold(0, |all, (_, bit)| all | bit),
            left_trigger: f32::from(pad.bLeftTrigger) / 255.0,
            right_trigger: f32::from(pad.bRightTrigger) / 255.0,
            left_x: stick(pad.sThumbLX),
            left_y: stick(pad.sThumbLY),
            right_x: stick(pad.sThumbRX),
            right_y: stick(pad.sThumbRY),
        }
    }

    /// Button presses and analog input outside the XInput dead zones, in
    /// `PadState` units. This never changes the input the title receives.
    fn pad_active(pad: PadState) -> bool {
        let outside = |x: f32, y: f32, dead_zone: u16| {
            let radius = f32::from(dead_zone) / f32::from(i16::MAX);
            x * x + y * y > radius * radius
        };
        let trigger = f32::from(XINPUT_GAMEPAD_TRIGGER_THRESHOLD) / f32::from(u8::MAX);
        pad.buttons != 0
            || pad.left_trigger > trigger
            || pad.right_trigger > trigger
            || outside(pad.left_x, pad.left_y, XINPUT_GAMEPAD_LEFT_THUMB_DEADZONE)
            || outside(
                pad.right_x,
                pad.right_y,
                XINPUT_GAMEPAD_RIGHT_THUMB_DEADZONE,
            )
    }

    #[derive(Default)]
    struct PadActivity {
        last_reset: Option<Instant>,
    }

    impl PadActivity {
        /// Checks all physical pads once per poll, then returns slot zero
        /// with the scripted keys it would get anyway.
        fn first_pad(
            &mut self,
            pads: &[Option<PadState>; PADS],
            clock: impl FnOnce() -> Instant,
            is_foreground: impl FnOnce() -> bool,
            reset_idle: impl FnOnce(),
            scripted_keys: impl FnOnce() -> Vec<u8>,
        ) -> Option<PadState> {
            if pads.iter().flatten().copied().any(pad_active) {
                let now = clock();
                if self
                    .last_reset
                    .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(1))
                    && is_foreground()
                {
                    reset_idle();
                    self.last_reset = Some(now);
                }
            }
            let mut pad = pads[0]?;
            // Scripted keys also press the first pad's buttons: with a real
            // pad connected, the title's start screen sees no stand-in pad.
            for vk in scripted_keys() {
                if let Some(&(_, button)) = FALLBACK_BUTTONS.iter().find(|(key, _)| *key == vk) {
                    pad.buttons |= button;
                }
            }
            Some(pad)
        }
    }

    fn reset_idle_timers() {
        // SAFETY: supported flags combined without ES_CONTINUOUS, so this
        // only restarts the current display and system idle timers.
        unsafe { SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
    }

    #[derive(Default)]
    pub(super) struct Host {
        empty_until: [Option<Instant>; PADS],
        shim_slots: [bool; PADS],
        mouse: MouseState,
        /// The input snapshot for this poll and the HID connection owning each slot.
        pads: [Option<PadState>; PADS],
        hid_slots: [Option<u64>; PADS],
        pad_activity: PadActivity,
        script_muted: bool,
    }

    impl Host {
        fn xinput(&mut self, slot: usize) -> Option<PadState> {
            if super::skip_xinput(controls(), super::mnk::enabled(), super::native_mouse_enabled()) {
                return None;
            }
            if self.empty_until[slot].is_some_and(|until| Instant::now() < until) {
                return None;
            }
            let mut state = XINPUT_STATE::default();
            // SAFETY: room for the state.
            let through_shim = gameinput_shim()
                .is_some_and(|(get, _)| unsafe { get(slot as u32, &mut state) } == 0);
            self.shim_slots[slot] = through_shim;
            // `VICTORY_GAMEPAD_LOG=1`: say which path answered each slot, once per slot, so a pad
            // that does not work can be told apart from a pad that is not there. GameInput's own
            // XInput says 1167 for every slot when the system one does not see the pad at all.
            if std::env::var_os("VICTORY_GAMEPAD_LOG").is_some_and(|v| v == "1") {
                use std::sync::atomic::{AtomicU8, Ordering};
                static SAID: AtomicU8 = AtomicU8::new(0);
                if SAID.load(Ordering::Relaxed) & (1 << slot) == 0 {
                    let system = unsafe { XInputGetState(slot as u32, &mut state) };
                    SAID.fetch_or(1 << slot, Ordering::Relaxed);
                    if through_shim || system == 0 {
                        tracing::info!(
                            slot,
                            through = if through_shim { "Microsoft GameInput's XInput" } else { "the system XInput" },
                            buttons = format_args!("{:#x}", state.Gamepad.wButtons),
                            left_x = state.Gamepad.sThumbLX,
                            right_x = state.Gamepad.sThumbRX,
                            "VICTORY_GAMEPAD_LOG: a pad answered this slot"
                        );
                    } else {
                        tracing::info!(
                            slot,
                            system = system,
                            gameinput = "no pad in this slot either",
                            "VICTORY_GAMEPAD_LOG: no pad answered this slot"
                        );
                    }
                }
            }
            if !self.shim_slots[slot] && unsafe { XInputGetState(slot as u32, &mut state) } != 0 {
                self.empty_until[slot] = Some(Instant::now() + EMPTY_SLOT_RECHECK);
                return None;
            }
            self.empty_until[slot] = None;
            Some(convert(&state.Gamepad))
        }
    }

    impl Source for Host {
        fn mouse(&mut self) -> Option<MouseState> {
            let delta = crate::modules::lifecycle::captured_mouse_delta()?;
            let buttons = [0x01, 0x02, 0x04, 0x05, 0x06].into_iter().enumerate()
                // SAFETY: virtual-key state query.
                .fold(0, |bits, (i, vk)| bits | ((unsafe { GetAsyncKeyState(vk) } < 0) as u32) << i);
            Some(super::apply_mouse_sample(
                &mut self.mouse,
                delta,
                buttons,
                self.script_muted,
            ))
        }
        fn overlay(&mut self, pads: &[Option<PadState>; PADS], keys: &[KeyState]) -> PadOverlay {
            let focused = focused_window();
            if let Some(hwnd) = focused {
                super::GAME_HWND.store(hwnd as usize, Ordering::Relaxed);
            }
            let in_menu = crate::mousehook::is_menu_or_paused() || self.script_muted;
            let want = super::should_capture_mouse(
                super::native_mouse_enabled(),
                super::USER_WANT_CAPTURE.load(Ordering::Relaxed),
                focused.is_some(),
                in_menu,
            );
            super::apply_effective_capture(focused.unwrap_or(std::ptr::null_mut()), want, false);
            let seat = crate::mousehook::vehicle_seat();
            if self.script_muted || !super::mouse_captured() {
                return PadOverlay {
                    seat,
                    ..Default::default()
                };
            }
            let wheel_active = crate::mousehook::is_radial_wheel_active();
            // SAFETY: queries async button states for LMB/RMB/MMB.
            let (buttons, left_trigger, right_trigger) = unsafe {
                let lmb_down = GetAsyncKeyState(i32::from(VK_LBUTTON)) < 0;
                if !lmb_down {
                    super::on_lbutton_up();
                }
                let lmb = lmb_down && !super::SWALLOW_LMB.load(Ordering::Relaxed);
                let rmb = GetAsyncKeyState(i32::from(VK_RBUTTON)) < 0;
                let mmb = GetAsyncKeyState(i32::from(VK_MBUTTON)) < 0;
                super::overlay_mouse_mapping(seat, wheel_active, lmb, rmb, mmb)
            };
            let wheel = {
                let mut ws = super::lock(&super::WHEEL_STATE);
                if wheel_active || ws.active {
                    let dx = super::RAW_DX.swap(0, Ordering::AcqRel);
                    let dy = super::RAW_DY.swap(0, Ordering::AcqRel);
                    *super::lock(&super::BLEND_LATCH) = (0, 0, 0, 0);
                    let (base_lt, base_rt) = super::effective_base_triggers(
                        super::one_pad(),
                        pads,
                        keys,
                        seat,
                        left_trigger,
                        right_trigger,
                    );
                    let ctx = super::WheelStepCtx {
                        now_us: super::now(),
                        engine_time_ms: crate::mousehook::engine_time_ms(),
                        pad_delivered_ts: super::PAD_DELIVERED_TS.load(Ordering::Relaxed),
                        base_lt,
                        base_rt,
                    };
                    super::step_radial_wheel(
                        &mut ws,
                        wheel_active,
                        dx,
                        dy,
                        super::wheel_sensitivity(),
                        ctx,
                    )
                } else {
                    super::RadialWheelOut::default()
                }
            };
            PadOverlay {
                pad: PadState {
                    buttons,
                    left_trigger,
                    right_trigger,
                    right_x: wheel.right_x,
                    right_y: wheel.right_y,
                    ..Default::default()
                },
                lt_override: wheel.lt_override,
                rt_override: wheel.rt_override,
                seat,
            }
        }

        fn pad(&mut self, slot: usize) -> Option<PadState> {
            let keyboard_only = controls() == Controls::Keyboard;
            // XInput first; HID pads take the slots XInput leaves free: PlayStation pads (PS4
            // and PS5; `VICTORY_DUALSENSE`: 0 off, 1 both) and generic ones (no-name USB pads
            // and the like; `VICTORY_GENERIC_PADS=0` off), which follow `VICTORY_DUALSENSE`'s
            // 1 too. The F1 menu's DualSense source: both, no XInput.
            if slot == 0 {
                if !keyboard_only {
                    use super::playstation::Mode;
                    let dualsense_only = controls() == Controls::DualSense;
                    let skip = super::skip_xinput(controls(), super::mnk::enabled(), super::native_mouse_enabled());
                    let xinput = if skip { [None; PADS] } else { std::array::from_fn(|slot| self.xinput(slot)) };
                    let sony = if dualsense_only { Mode::Both } else { super::playstation::mode() };
                    let generic = super::generic::enabled();
                    let hid_mode = if sony == Mode::Off && generic { Mode::Auto } else { sony };
                    self.pads = super::playstation::slots(hid_mode, xinput, &mut self.hid_slots, || {
                        let mut pads =
                            if sony == Mode::Off { Vec::new() } else { super::playstation::pads() };
                        if generic {
                            pads.extend(super::generic::pads());
                        }
                        pads
                    });
                    // A Stadia controller takes the first slot XInput and the
                    // PlayStation pads leave empty (`VICTORY_HID_PADS=0`: not).
                    if let Some(stadia) = super::stadia::latest()
                        && let Some(free) = self.pads.iter_mut().find(|p| p.is_none())
                    {
                        *free = Some(stadia);
                    }
                } else {
                    self.pads = [None; PADS];
                }
                let any_held = super::script_mute::in_release_grace()
                    && (self
                        .pads
                        .iter()
                        .flatten()
                        .any(|p| p.buttons != 0 || p.left_trigger > 0.1 || p.right_trigger > 0.1)
                        || (focused()
                            && ([0x01_u8, 0x02, 0x04, 0x05, 0x06].into_iter().any(|vk| {
                                // SAFETY: plain virtual-key state query for mouse buttons.
                                let state = unsafe { GetAsyncKeyState(i32::from(vk)) };
                                state < 0
                            }) || (0x08..=0xFE_u8).any(|vk| {
                                !(0x10..=0x12).contains(&vk)
                                    // SAFETY: plain virtual-key state query.
                                    && unsafe { GetAsyncKeyState(i32::from(vk)) } < 0
                            }))));
                let chord = super::trainer::observe(&self.pads);
                // Poll even while the host panel owns capture, so F5 can
                // hand control back to the original in-game menu.
                self.script_muted = super::script_mute::update(any_held) || super::trainer::muted() || chord;
                if keyboard_only {
                    return None;
                }
                if self.script_muted {
                    return self.pads[0].map(|_| PadState::default());
                }
                return self.pad_activity.first_pad(
                    &self.pads,
                    Instant::now,
                    focused,
                    reset_idle_timers,
                    scripted,
                );
            }
            if keyboard_only {
                return None;
            }
            if self.script_muted {
                return self.pads[slot].map(|_| PadState::default());
            }
            self.pads[slot]
        }

        fn keys(&mut self) -> Vec<KeyState> {
            if self.script_muted || matches!(controls(), Controls::Gamepad | Controls::DualSense) {
                return Vec::new();
            }
            let mut down = scripted();
            let scripted_keys = down.len();
            if focused() {
                // Left/right modifier keys only, as devices report them; no
                // mouse buttons (below 0x08).
                let reserved = super::trainer::shortcut();
                let bundled = victory_gpu::hotkeys::trainer();
                let held: Vec<u8> = (0x08..=0xFE_u8)
                    .filter(|vk| !bundled || !matches!(*vk, 0x71 | 0x74 | 0x75 | 0x77 | 0x7a))
                    .filter(|vk| *vk != reserved && !(0x10..=0x12).contains(vk) && !down.contains(vk))
                    // SAFETY: plain queries.
                    .filter(|&vk| unsafe { GetAsyncKeyState(i32::from(vk)) } < 0)
                    .collect();
                down.extend(held);
            }
            down.into_iter()
                .enumerate()
                .map(|(i, vk)| KeyState {
                    // A scripted letter is the stand-in pad's key of that
                    // name, where a US layout has it (`pad_key`).
                    scan_code: (i < scripted_keys).then_some(vk).and_then(super::letter_position).unwrap_or_else(|| {
                        // SAFETY: plain query.
                        unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC_EX) }
                    }),
                    virtual_key: vk,
                    // shortcut: no characters (code point 0);
                    // the title reads scan codes and virtual keys only.
                    ..Default::default()
                })
                .collect()
        }

        fn rumble(&mut self, slot: usize, low: u16, high: u16) {
            let (low, high) = if self.script_muted || super::trainer::quiet() { (0, 0) } else { (low, high) };
            // A slot a HID pad has is one XInput left empty. Generic pads do not rumble.
            if let Some(id) = self.hid_slots[slot] {
                if id & super::generic::ID == 0 {
                    super::playstation::rumble(id, low, high);
                }
                return;
            }
            if matches!(controls(), Controls::Keyboard | Controls::DualSense) {
                return;
            }
            let speeds = XINPUT_VIBRATION {
                wLeftMotorSpeed: low,
                wRightMotorSpeed: high,
            };
            // SAFETY: a valid vibration; an empty slot just fails.
            unsafe {
                if self.shim_slots[slot] && let Some((_, set)) = gameinput_shim() {
                    set(slot as u32, &speeds);
                } else {
                    XInputSetState(slot as u32, &speeds);
                }
            }
        }
    }

    /// A scripted key's virtual key: a letter, a digit, or `Enter`, `Esc`,
    /// `Tab`, `Back`, `Up`, `Down`, `Left`, `Right`.
    fn key_code(name: &str) -> Option<u8> {
        Some(match name.trim() {
            "Enter" => 0x0D,
            "Esc" => 0x1B,
            "Tab" => 0x09,
            "Back" => 0x08,
            "Up" => 0x26,
            "Down" => 0x28,
            "Left" => 0x25,
            "Right" => 0x27,
            k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphanumeric() => k.as_bytes()[0].to_ascii_uppercase(),
            _ => return None,
        })
    }

    /// `VICTORY_KEYS_FROM=world`: scripted keys count from the world's first
    /// frame (the first of 500 draws or more, `victory_gpu::world_since`)
    /// instead of from when input starts, and none is pressed before it. A
    /// route then begins at the same place whatever the loading took.
    fn from_world() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| {
            let on = std::env::var("VICTORY_KEYS_FROM").is_ok_and(|v| v.trim().eq_ignore_ascii_case("world"));
            if on {
                tracing::info!("scripted keys count from the world's first frame (VICTORY_KEYS_FROM=world)");
            }
            on
        })
    }

    /// What `VICTORY_KEYS` times count from: when input started, or with
    /// [`from_world`] the world's first frame (none before it).
    fn script_base(start: Instant, world: Option<Instant>, from_world: bool) -> Option<Instant> {
        if from_world { world } else { Some(start) }
    }

    /// Debugging aid: `VICTORY_KEYS=<seconds>:<key>,...` holds each key for
    /// 0.2 s that long after input starts (`<from>-<to>:<key>`: all that
    /// time; with `VICTORY_KEYS_FROM=world`, after the world's first frame),
    /// with or without focus. Keys as [`key_code`] names them (the stand-in
    /// pad's table maps them to buttons). Also the keys of [`live`]
    /// (`VICTORY_KEYS_FILE`).
    fn scripted() -> Vec<u8> {
        static SCRIPT: LazyLock<(Instant, Vec<(Duration, Duration, u8)>)> = LazyLock::new(|| {
            let list = std::env::var("VICTORY_KEYS").unwrap_or_default();
            let keys = list.split(',').filter_map(|entry| {
                let (at, key) = entry.split_once(':')?;
                let vk = key_code(key)?;
                let time = |t: &str| Duration::try_from_secs_f64(t.trim().parse().ok()?).ok();
                let (from, to) = match at.split_once('-') {
                    Some((from, to)) => (time(from)?, time(to)?),
                    None => (time(at)?, time(at)? + Duration::from_millis(200)),
                };
                Some((from, to, vk))
            });
            (Instant::now(), keys.collect())
        });
        let (start, keys) = &*SCRIPT;
        let mut down: Vec<u8> = match script_base(*start, victory_gpu::world_since(), from_world()) {
            Some(base) => {
                let now = base.elapsed();
                keys.iter().filter(|&&(from, to, _)| (from..to).contains(&now)).map(|&(_, _, vk)| vk).collect()
            }
            None => Vec::new(),
        };
        for vk in live() {
            if !down.contains(&vk) {
                down.push(vk);
            }
        }
        down
    }

    /// A key [`live`] holds: from `from` for `hold`.
    struct LiveKey {
        from: Instant,
        hold: Duration,
        vk: u8,
    }

    /// One line of `VICTORY_KEYS_FILE`: `<key> [<hold s> [<after s>]]`, held
    /// 0.2 s by default, starting `after` seconds after it is read (0 by
    /// default). `None` for a line that says nothing of the kind.
    fn live_line(line: &str, read: Instant) -> Option<LiveKey> {
        let mut words = line.split_whitespace();
        let vk = key_code(words.next()?)?;
        let mut seconds = || words.next().and_then(|w| w.parse::<f64>().ok()).and_then(|s| Duration::try_from_secs_f64(s).ok());
        let hold = seconds().unwrap_or(Duration::from_millis(200)).min(Duration::from_secs(60));
        let after = seconds().unwrap_or_default().min(Duration::from_secs(600));
        Some(LiveKey { from: read + after, hold, vk })
    }

    /// Debugging aid for a driver outside the process:
    /// `VICTORY_KEYS_FILE=<file>`, a text file the driver appends lines to
    /// while the title runs, each `<key> [<hold seconds> [<after seconds>]]`
    /// (keys as [`key_code`] names them), e.g. `Enter`, `W 3` (walk ahead for
    /// three seconds) or `Enter 0.2 5`. A thread of ours reads what was
    /// appended every 50 ms; lines in the file before the run are skipped.
    /// With or without focus, as [`scripted`]; not held back by
    /// `VICTORY_KEYS_FROM` (a driver passes the menus this way). The keys
    /// held now.
    fn live() -> Vec<u8> {
        use std::io::{Read, Seek, SeekFrom};
        use std::sync::Mutex;
        static KEYS: Mutex<Vec<LiveKey>> = Mutex::new(Vec::new());
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            let Some(path) = std::env::var_os("VICTORY_KEYS_FILE") else { return };
            tracing::info!(file = %std::path::Path::new(&path).display(), "keys are read from a file as it grows (VICTORY_KEYS_FILE)");
            let _ = std::thread::Builder::new().name("victory-keys-file".into()).spawn(move || {
                // Skip what is there already.
                let mut at = std::fs::metadata(&path).map_or(0, |m| m.len());
                let mut rest = String::new();
                loop {
                    std::thread::sleep(Duration::from_millis(50));
                    let Ok(mut file) = std::fs::File::open(&path) else { continue };
                    let len = file.metadata().map_or(0, |m| m.len());
                    if len < at {
                        // Emptied or replaced: read it from the start.
                        at = 0;
                        rest.clear();
                    }
                    if len == at || file.seek(SeekFrom::Start(at)).is_err() {
                        continue;
                    }
                    let mut bytes = Vec::new();
                    let Ok(n) = file.read_to_end(&mut bytes) else { continue };
                    at += n as u64;
                    rest.push_str(&String::from_utf8_lossy(&bytes));
                    let read = Instant::now();
                    // Whole lines only; a line still being written waits.
                    let Some(end) = rest.rfind('\n') else { continue };
                    let lines: String = rest.drain(..=end).collect();
                    let mut keys = KEYS.lock().unwrap_or_else(|e| e.into_inner());
                    for line in lines.lines().filter(|l| !l.trim().is_empty()) {
                        match live_line(line, read) {
                            Some(key) => keys.push(key),
                            None => tracing::warn!(line, "VICTORY_KEYS_FILE: not a key line"),
                        }
                    }
                }
            });
        });
        let now = Instant::now();
        let mut keys = KEYS.lock().unwrap_or_else(|e| e.into_inner());
        keys.retain(|k| now < k.from + k.hold);
        keys.iter().filter(|k| k.from <= now).map(|k| k.vk).collect()
    }

    /// The foreground window is one of ours (the title's or our fallback).
    fn focused() -> bool {
        focused_window().is_some()
    }

    fn focused_window() -> Option<HWND> {
        let mut process = 0;
        // SAFETY: plain queries; a null window gives process 0.
        unsafe {
            let window = GetForegroundWindow();
            GetWindowThreadProcessId(window, &mut process);
            (process == GetCurrentProcessId()).then_some(window)
        }
    }

    #[cfg(test)]
    #[path = "../../../../tests/unit/modules/gameinput/host.rs"]
    mod tests;
}

#[cfg(test)]
#[path = "../../tests/unit/modules/gameinput.rs"]
mod tests;

/// Sizes and offsets as the GDK 2610 headers lay them out (a C++ probe
/// compiled against them).
#[cfg(test)]
#[path = "../../tests/unit/modules/gameinput/abi.rs"]
mod abi;

#[cfg(test)]
#[path = "../../tests/unit/modules/gameinput/raw.rs"]
mod raw;
