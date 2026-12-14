//! Night Drive's host controls live here, after pad merging. No script engine,
//! executable patch or process-memory read is needed. Zero word = disabled;
//! don't sample, allocate, read a file or take a lock on that path.

use super::{A, B, DOWN, LEFT, LEFT_SHOULDER, PADS, PadState, RIGHT, UP, VehicleSeat};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use victory_core::launcher_config::TrainerSettings;

static CONTROLS: AtomicU32 = AtomicU32::new(0);
static BUTTONS: AtomicU32 = AtomicU32::new(0);
static CAPTURE: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static SHORTCUT: AtomicU32 = AtomicU32::new(0);

pub fn configure(t: TrainerSettings) {
    let word = if t.enabled {
        u32::from_le_bytes([
            t.movement.clamp(25, 100),
            t.throttle.clamp(25, 100),
            t.look.clamp(25, 200),
            u8::from(t.quiet_pad) | (u8::from(t.free_look) << 1),
        ])
    } else {
        0
    };
    CONTROLS.store(word, Relaxed);
    #[cfg(windows)]
    {
        use victory_core::launcher_config::MenuKey;
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_F5, VK_HOME, VK_INSERT};
        let vk = match t.menu_key {
            MenuKey::F5 => VK_F5,
            MenuKey::Insert => VK_INSERT,
            MenuKey::Home => VK_HOME,
        };
        SHORTCUT.store(if t.enabled { u32::from(vk) } else { 0 }, Relaxed);
    }
    if word == 0 {
        BUTTONS.store(0, Relaxed);
        capture(false);
    }
}

pub fn capture(active: bool) {
    CAPTURE.store(active, Relaxed);
}
pub(super) fn muted() -> bool {
    CAPTURE.load(Relaxed)
}
pub(super) fn quiet() -> bool {
    CONTROLS.load(Relaxed) & (1 << 24) != 0
}
pub fn free_look() -> bool {
    CONTROLS.load(Relaxed) & (2 << 24) != 0
}

#[cfg(windows)]
pub(super) fn shortcut() -> u8 {
    SHORTCUT.load(Relaxed) as u8
}

#[cfg(windows)]
pub(super) fn observe(pads: &[Option<PadState>; PADS]) -> bool {
    if CONTROLS.load(Relaxed) == 0 {
        return false;
    }
    // Decode before merging. LB on one controller and Up on another must
    // never form a chord. Consume it even ahead of the UI thread's poll.
    let bits = pads.iter().flatten().fold(0, |bits, p| bits | decode(p.buttons));
    BUTTONS.store(bits, Relaxed);
    bits & MENU != 0
}

pub const MENU: u32 = 1;
pub const BACK: u32 = 2;
pub const PREV: u32 = 4;
pub const NEXT: u32 = 8;
pub const LESS: u32 = 16;
pub const MORE: u32 = 32;
pub const ACCEPT: u32 = 64;

pub fn buttons() -> u32 {
    BUTTONS.load(Relaxed)
}

fn decode(keys: u32) -> u32 {
    let mask = |key, action| if keys & key == key { action } else { 0 };
    mask(LEFT_SHOULDER | UP, MENU)
        | mask(B, BACK)
        | mask(UP, PREV)
        | mask(DOWN, NEXT)
        | mask(LEFT, LESS)
        | mask(RIGHT, MORE)
        | mask(A, ACCEPT)
}

#[inline]
pub(super) fn adjust(pad: PadState, seat: VehicleSeat) -> PadState {
    let word = CONTROLS.load(Relaxed);
    if word == 0 {
        return pad;
    }
    if muted() {
        return PadState::default();
    }
    scaled(pad, seat, word)
}

fn scaled(mut pad: PadState, seat: VehicleSeat, word: u32) -> PadState {
    let [move_pct, throttle, look, _] = word.to_le_bytes();
    match seat {
        VehicleSeat::None if move_pct != 100 => {
            let scale = f32::from(move_pct) / 100.0;
            pad.left_x *= scale;
            pad.left_y *= scale;
        }
        VehicleSeat::Driver => pad.right_trigger = pad.right_trigger.min(f32::from(throttle) / 100.0),
        _ => {}
    }
    if look != 100 {
        let scale = f32::from(look) / 100.0;
        pad.right_x = (pad.right_x * scale).clamp(-1.0, 1.0);
        pad.right_y = (pad.right_y * scale).clamp(-1.0, 1.0);
    }
    pad
}

#[cfg(test)]
#[path = "../../tests/unit/modules/trainer.rs"]
mod tests;
