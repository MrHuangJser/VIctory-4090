//! The in-game panel runs on its own native thread and never activates a
//! second input window. Its owner is the foreground title client. The panel
//! does not acquire a D3D device or touch a game's frame pacing. Focus loss,
//! shutdown and all error paths hand input back, even if the GUI has closed.

use super::draw::{Buffer, ThemeResources, px};
use super::layout::{Align, Face, Ink, Layout, Rect};
use super::*;
use std::cell::Cell;
use std::ptr::{null, null_mut};
use std::sync::{
    Arc,
    atomic::{
        AtomicBool,
        Ordering::{Acquire, Relaxed, Release},
    },
};
use std::time::{Duration, Instant};
use victory_hle::modules::gameinput::trainer as pad;
use windows_sys::Win32::{
    Foundation::{LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Gdi as gdi,
    System::LibraryLoader::GetModuleHandleW,
    UI::{HiDpi, Input::KeyboardAndMouse as keys, WindowsAndMessaging as wm},
};
use windows_sys::core::w;

const WIDTH: i32 = 390;
pub(super) const HEIGHT: i32 = 474;
const ROWS: usize = 8;
type State = (TrainerSettings, UiLanguage, usize, bool);
thread_local! {
    static PANEL: Cell<Option<State>> = const { Cell::new(None) };
}

pub(super) fn panel(
    v: &mut Layout,
    x: i32,
    y: i32,
    t: TrainerSettings,
    lang: UiLanguage,
    selected: usize,
    picture: bool,
) {
    let l = |zh, en| tr(lang, zh, en);
    v.fill(Rect(x, y, WIDTH, HEIGHT), Ink::Rail, 0);
    v.fill(Rect(x, y, WIDTH, 4), Ink::Mint, 0);
    v.label(Rect(x + 20, y + 15, 217, 36), l("输入与画面辅助", "Host controls"), Face::Subhead, Ink::Text);
    v.text(
        Rect(x + 209, y + 15, 160, 36),
        if pack::BUNDLED { format!("{:?}", t.menu_key) } else { format!("{:?}  /  LB + ↑", t.menu_key) },
        Face::Small,
        Ink::Accent,
        Align::End,
    );
    let on = |yes| if yes { l("开启", "On") } else { l("关闭", "Off") }.to_owned();
    let option = |n: Option<u8>, unit: &str| {
        if picture {
            n.map_or_else(|| l("默认", "Default").into(), |n| format!("{n}{unit}"))
        } else {
            l("不可用", "Unavailable").to_string()
        }
    };
    for (i, (name, value)) in [
        (l("步行输入强度", "Movement input"), format!("{}%", t.movement)),
        (l("驾驶油门上限", "Throttle limit"), format!("{}%", t.throttle)),
        (l("摇杆镜头灵敏度", "Stick sensitivity"), format!("{}%", t.look)),
        (l("关闭手柄震动", "Mute vibration"), on(t.quiet_pad)),
        (l("禁用镜头回正", "Prevent auto-centre"), on(t.free_look)),
        (l("场景亮度", "Scene gamma"), option(t.scene_gamma, "")),
        (l("动态模糊强度", "Motion blur scale"), option(t.blur_percent, "%")),
        (l("还原本局设置", "Restore session"), l("确认", "Confirm").into()),
    ]
    .into_iter()
    .enumerate()
    {
        let top = y + 61 + i as i32 * 43;
        if i == selected {
            v.fill(Rect(x + 12, top, WIDTH - 24, 40), Ink::Soft, 7);
        }
        v.label(Rect(x + 23, top, 229, 40), name, Face::Body, Ink::Text);
        v.text(Rect(x + 235, top, 132, 40), format!("‹   {value}   ›"), Face::Em, Ink::Accent, Align::End);
    }
    v.line(x + 16, y + 410, WIDTH - 32);
    v.label(
        Rect(x + 22, y + 415, WIDTH - 42, 24),
        l("↑ ↓ 选择     ← → 调整     Esc / B 关闭", "↑ ↓ Select    ← → Change    Esc / B Close"),
        Face::Small,
        Ink::Muted,
    );
    v.label(
        Rect(x + 22, y + 438, WIDTH - 42, 23),
        l("本局生效 · 退出后自动还原", "Session only · resets on exit"),
        Face::Small,
        Ink::Muted,
    );
}

unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if m == wm::WM_ERASEBKGND {
        return 1;
    }
    if m == wm::WM_PAINT {
        let mut paint = gdi::PAINTSTRUCT::default();
        // SAFETY: this window is owned and painted on the overlay thread.
        let (dc, dpi) = unsafe { (gdi::BeginPaint(h, &mut paint), HiDpi::GetDpiForWindow(h).max(96)) };
        if let Some((t, lang, row, picture)) = PANEL.get()
            && let Ok(bitmap) = Buffer::new(h, px(WIDTH, dpi), px(HEIGHT, dpi))
        {
            let mut view = Layout::new(WIDTH, HEIGHT, 0);
            panel(&mut view, 0, 0, t, lang, row, picture);
            bitmap.render(&view, &ThemeResources::new(dpi, true));
            bitmap.blit(dc);
        }
        // SAFETY: paired with BeginPaint above.
        unsafe {
            gdi::EndPaint(h, &paint);
        }
        return 0;
    }
    // SAFETY: pass on all unhandled messages.
    unsafe { wm::DefWindowProcW(h, m, w, l) }
}

fn new_window() -> Result<HWND> {
    let name = w!("VictorySessionPanel");
    // SAFETY: all UI resources belong exclusively to the trainer thread.
    unsafe {
        let instance = GetModuleHandleW(null());
        let class = wm::WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance,
            lpszClassName: name,
            ..Default::default()
        };
        wm::RegisterClassW(&class);
        let window = wm::CreateWindowExW(
            wm::WS_EX_NOACTIVATE | wm::WS_EX_TOOLWINDOW | wm::WS_EX_TRANSPARENT,
            name,
            name,
            wm::WS_POPUP,
            0,
            0,
            WIDTH,
            HEIGHT,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        ensure!(!window.is_null(), "creating trainer window");
        Ok(window)
    }
}

fn sample(menu: MenuKey) -> u32 {
    let shortcut = match menu {
        MenuKey::F5 => keys::VK_F5,
        MenuKey::Insert => keys::VK_INSERT,
        MenuKey::Home => keys::VK_HOME,
    };
    let mut out = pad::buttons();
    // In a full build the original menu exclusively owns LB + D-pad Up.
    if pack::BUNDLED {
        out &= !pad::MENU;
    }
    for (key, mask) in [
        (shortcut, pad::MENU),
        (keys::VK_ESCAPE, pad::BACK),
        (keys::VK_UP, pad::PREV),
        (keys::VK_DOWN, pad::NEXT),
        (keys::VK_LEFT, pad::LESS),
        (keys::VK_RIGHT, pad::MORE),
        (keys::VK_RETURN, pad::ACCEPT),
    ] {
        // SAFETY: called only for the focused title window, with virtual key constants.
        if unsafe { keys::GetAsyncKeyState(key as i32) } < 0 {
            out |= mask;
        }
    }
    out
}

fn cycle<T: Copy + PartialEq>(choices: &[T], value: T, next: bool) -> T {
    let i = idx(choices, value);
    choices[(i + if next { 1 } else { choices.len() - 1 }) % choices.len()]
}

fn change(t: &mut TrainerSettings, base: TrainerSettings, row: usize, next: bool) {
    match row {
        0 => t.movement = cycle(&INPUT, t.movement, next),
        1 => t.throttle = cycle(&INPUT, t.throttle, next),
        2 => t.look = cycle(&LOOK, t.look, next),
        3 => t.quiet_pad = !t.quiet_pad,
        4 => t.free_look = !t.free_look,
        5 => t.scene_gamma = cycle(&session::GAMMA, t.scene_gamma, next),
        6 => t.blur_percent = cycle(&session::BLUR, t.blur_percent, next),
        _ => *t = base,
    }
}

struct Overlay(HWND);
impl Drop for Overlay {
    fn drop(&mut self) {
        pad::configure(TrainerSettings::default());
        // SAFETY: only dropped on the window thread.
        unsafe {
            wm::DestroyWindow(self.0);
        }
    }
}

fn run(stop: &AtomicBool, base: TrainerSettings, lang: UiLanguage, mut pending: Option<PathBuf>) -> Result<()> {
    let link = session::child();
    if link.is_none() {
        pending = None;
    }
    let window = Overlay(new_window()?);
    let mut settings = base;
    let mut visible = false;
    let mut row = 0;
    let mut last = None;
    let mut release = None;
    let mut placed = None;
    pad::configure(settings);
    let picture = victory_game::settings::runtime::session_picture(base.scene_gamma, base.blur_percent);
    if let Some(shared) = link {
        shared.trainer.store(if picture { session::LOADED } else { session::HOST_ONLY }, Release);
    }
    let mut poll = Instant::now();
    while !stop.load(Relaxed) {
        if poll.elapsed() >= Duration::from_millis(500) {
            if let Some(root) = &pending
                && let Some(status) = pack::receipt(root)
            {
                pack::report(status);
                pending = None;
            }
            if let Some(shared) = link {
                shared.presented.store(victory_hle::streamline::measured_dlss_frames().unwrap_or(0), Release);
            }
            poll = Instant::now();
        }
        let mut msg = wm::MSG::default();
        let mut rect = RECT::default();
        let mut pid = 0;
        // SAFETY: process only messages for our own UI thread, and query
        // position/focus without trying to steal focus from another app.
        let focused = unsafe {
            while wm::PeekMessageW(&mut msg, null_mut(), 0, 0, wm::PM_REMOVE) != 0 {
                wm::TranslateMessage(&msg);
                wm::DispatchMessageW(&msg);
            }
            let fg = wm::GetForegroundWindow();
            wm::GetWindowThreadProcessId(fg, &mut pid);
            pid == std::process::id()
                && fg != window.0
                && wm::IsIconic(fg) == 0
                && wm::GetWindowRect(fg, &mut rect) != 0
        };
        let was = visible;
        let prev = (settings, lang, row);
        if let Some(shared) = link {
            session::unpack(&mut settings, shared.controls.load(Acquire));
        }
        let focused = focused && !victory_hle::modules::gameinput::trainer_menu_muted();
        let keys = if focused { sample(base.menu_key) } else { 0 };
        // Require a fresh edge after alt-tab. A held key on return is
        // neither a new request to open the panel nor an adjustment.
        let pressed = keys & !last.unwrap_or(keys);
        last = focused.then_some(keys);
        if !focused {
            visible = false;
            release = None;
        } else if pressed & pad::MENU != 0 {
            visible = !visible;
        } else if visible {
            if pressed & pad::BACK != 0 {
                visible = false;
            } else if pressed & pad::PREV != 0 {
                row = (row + ROWS - 1) % ROWS;
            } else if pressed & pad::NEXT != 0 {
                row = (row + 1) % ROWS;
            } else if pressed & (pad::LESS | pad::MORE | pad::ACCEPT) != 0 && (picture || !matches!(row, 5 | 6)) {
                change(&mut settings, base, row, pressed & pad::LESS == 0);
                if let Some(shared) = link {
                    shared.controls.store(session::pack(settings), Release);
                }
            }
        }
        if prev.0 != settings {
            pad::configure(settings);
        }
        if picture && (prev.0.scene_gamma != settings.scene_gamma || prev.0.blur_percent != settings.blur_percent)
        {
            victory_game::settings::runtime::session_picture(settings.scene_gamma, settings.blur_percent);
        }
        if was && !visible {
            // SAFETY: hide, never destroy, while the menu is reusable.
            unsafe {
                wm::ShowWindow(window.0, wm::SW_HIDE);
            }
            placed = None;
            if focused {
                release = Some(Instant::now());
            }
        }
        if keys == 0 || release.is_some_and(|at: Instant| at.elapsed() >= Duration::from_millis(220)) {
            release = None;
        }
        pad::capture(visible || release.is_some());
        if visible {
            // SAFETY: window is ours. NOACTIVATE is essential to preserve DLSS
            // foreground eligibility and continue reading the physical pad.
            unsafe {
                let dpi = HiDpi::GetDpiForWindow(window.0).max(96);
                let pos = (rect.left + px(28, dpi), rect.top + px(68, dpi), dpi);
                if !was || placed != Some(pos) || prev != (settings, lang, row) {
                    PANEL.set(Some((settings, lang, row, picture)));
                    wm::SetWindowPos(
                        window.0,
                        wm::HWND_TOPMOST,
                        pos.0,
                        pos.1,
                        px(WIDTH, dpi),
                        px(HEIGHT, dpi),
                        wm::SWP_SHOWWINDOW | wm::SWP_NOACTIVATE,
                    );
                    gdi::InvalidateRect(window.0, null(), 0);
                    placed = Some(pos);
                }
            }
        }
        std::thread::park_timeout(Duration::from_millis(if focused { 12 } else { 60 }));
    }
    Ok(())
}

pub(crate) struct Guard(Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>);
impl Drop for Guard {
    fn drop(&mut self) {
        self.0.store(true, Release);
        if let Some(worker) = self.1.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

pub(crate) fn start(menu_root: Option<PathBuf>) -> Option<Guard> {
    let enabled = std::env::var("VICTORY_TRAINER").is_ok_and(|s| s == "1");
    let link = session::child();
    if !enabled && (link.is_none() || std::env::var_os("VICTORY_FRAMEGEN").is_none()) {
        return None;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let handle = std::thread::Builder::new().name("victory-session".into()).spawn(move || {
        if enabled {
            let cfg = std::env::var_os("VICTORY_LIVE_CONFIG")
                .and_then(|p| LauncherConfig::load(Path::new(&p)).ok())
                .unwrap_or_default();
            let mut t = cfg.trainer;
            t.enabled = true;
            t.menu_key = panel_key(t.menu_key);
            if run(&flag, t, cfg.language, menu_root).is_err()
                && let Some(shared) = link
            {
                shared.trainer.store(session::FAILED, Release);
            }
        } else if let Some(shared) = link {
            while !flag.load(Acquire) {
                shared.presented.store(victory_hle::streamline::measured_dlss_frames().unwrap_or(0), Release);
                std::thread::park_timeout(Duration::from_millis(500));
            }
        }
    });
    match handle {
        Ok(handle) => Some(Guard(stop, Some(handle))),
        Err(e) => {
            if let Some(shared) = link {
                shared.trainer.store(session::FAILED, Release);
            }
            eprintln!("night session unavailable: {e}");
            None
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/launcher/trainer.rs"]
mod tests;
