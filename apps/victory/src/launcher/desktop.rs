//! Native HWND shell. Keep UI ownership on this STA, never borrow the App
//! across a synchronous window callback. Modal file dialogs/menu tracking can
//! pump messages. They only enqueue typed commands for the outer loop.
//! https://learn.microsoft.com/windows/desktop/hidpi/wm-dpichanged

use super::draw::{Buffer, ThemeResources, logical, native, px};
use super::layout::{Face, Ink, Layout, Role};
use super::*;
use std::cell::{Cell, RefCell};
use std::os::windows::ffi::OsStringExt;
use std::ptr::{null, null_mut};
use std::rc::Rc;
use windows_sys::Win32::{
    Foundation::{LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::{
        Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute},
        Gdi as gdi,
    },
    System::{
        Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
        LibraryLoader::GetModuleHandleW,
        Registry,
    },
    UI::{
        Controls::{self, Dialogs},
        HiDpi as dpi,
        Input::KeyboardAndMouse as keys,
        Shell, WindowsAndMessaging as wm,
    },
};
use windows_sys::core::w;

const WAKE: u32 = wm::WM_APP + 82;
const FIRST: u32 = 2100;
const CLASS: windows_sys::core::PCWSTR = w!("VictoryLauncherWindow");

struct Frame {
    view: Layout,
    theme: Rc<ThemeResources>,
    bitmap: Buffer,
}
enum Event {
    Click(Action, (i32, i32)),
    Text(Edit, String),
    Scroll(i32),
    Thumb(i32),
    Close,
    Tick,
    Refresh,
    Save,
}
thread_local! {
    static FRAME: RefCell<Option<Rc<Frame>>> = const {RefCell::new(None)};
    static QUEUE: RefCell<Vec<Event>> = const {RefCell::new(Vec::new())};
    static SYNC: Cell<bool> = const {Cell::new(false)};
    static HOVER: Cell<HWND> = const {Cell::new(null_mut())};
}

pub(super) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn path_from_wide(buf: &[u16]) -> PathBuf {
    let n = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    std::ffi::OsString::from_wide(&buf[..n]).into()
}
fn read_text(hwnd: HWND) -> String {
    // SAFETY: length and buffer are measured in UTF-16 code units.
    unsafe {
        let len = wm::GetWindowTextLengthW(hwnd).max(0) + 1;
        let mut buf = vec![0; len as usize];
        let n = wm::GetWindowTextW(hwnd, buf.as_mut_ptr(), len).max(0) as usize;
        String::from_utf16_lossy(&buf[..n])
    }
}
pub(super) fn confirm(hwnd: HWND, message: &str) -> bool {
    // SAFETY: the modal API reads both strings synchronously.
    unsafe {
        wm::MessageBoxW(
            hwnd,
            wide(message).as_ptr(),
            w!("VIctory"),
            wm::MB_YESNO | wm::MB_ICONQUESTION | wm::MB_DEFBUTTON2,
        ) == wm::IDYES
    }
}

fn error(hwnd: HWND, message: &str) {
    // SAFETY: the owner belongs to the calling UI thread.
    unsafe {
        wm::MessageBoxW(hwnd, wide(message).as_ptr(), w!("VIctory"), wm::MB_ICONERROR | wm::MB_OK);
    }
}

pub(super) fn menu(hwnd: HWND, labels: &[String], checked: Option<usize>, pos: (i32, i32)) -> Option<usize> {
    // SAFETY: the temporary HMENU has nonzero ids. TrackPopupMenuEx returns
    // the selection directly, never a second action through WM_COMMAND.
    unsafe {
        let h = wm::CreatePopupMenu();
        if h.is_null() {
            return None;
        }
        for (i, label) in labels.iter().enumerate() {
            let flags = if checked == Some(i) { wm::MF_CHECKED } else { wm::MF_STRING };
            wm::AppendMenuW(h, flags, i + 1, wide(&label.replace('&', "&&")).as_ptr());
        }
        let id = wm::TrackPopupMenuEx(
            h,
            wm::TPM_LEFTALIGN | wm::TPM_NONOTIFY | wm::TPM_RETURNCMD,
            pos.0,
            pos.1,
            hwnd,
            null(),
        );
        wm::DestroyMenu(h);
        (id as usize).checked_sub(1).filter(|i| *i < labels.len())
    }
}

pub(super) fn file(hwnd: HWND, ini: bool, lang: UiLanguage) -> Option<PathBuf> {
    let mut buf = vec![0; 32768];
    let filter = wide(if ini { "INI / log\0*.ini;*.log\0" } else { "Executable (*.exe)\0*.exe\0" });
    let title = wide(if ini {
        tr(lang, "导入 Larp 画质设置", "Import Larp settings")
    } else {
        tr(lang, "选择游戏程序", "Choose the game executable")
    });
    let mut options = Dialogs::OPENFILENAMEW {
        lStructSize: size_of::<Dialogs::OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFilter: filter.as_ptr(),
        lpstrTitle: title.as_ptr(),
        lpstrFile: buf.as_mut_ptr(),
        nMaxFile: buf.len() as u32,
        nFilterIndex: 1,
        Flags: Dialogs::OFN_FILEMUSTEXIST | Dialogs::OFN_PATHMUSTEXIST | Dialogs::OFN_NOCHANGEDIR,
        ..Default::default()
    };
    // SAFETY: all buffers outlive the modal picker.
    (unsafe { Dialogs::GetOpenFileNameW(&mut options) } != 0).then(|| path_from_wide(&buf))
}

pub(super) fn folder(hwnd: HWND, lang: UiLanguage) -> Option<PathBuf> {
    let title = wide(tr(lang, "选择仓库外的位置", "Select a location outside the repository"));
    let mut display = [0; 260];
    let browse = Shell::BROWSEINFOW {
        hwndOwner: hwnd,
        pszDisplayName: display.as_mut_ptr(),
        lpszTitle: title.as_ptr(),
        ulFlags: Shell::BIF_RETURNONLYFSDIRS | Shell::BIF_NEWDIALOGSTYLE,
        ..Default::default()
    };
    // SAFETY: STA initialised by the launcher; PIDL belongs to this call.
    unsafe {
        let pidl = Shell::SHBrowseForFolderW(&browse);
        if pidl.is_null() {
            return None;
        }
        let mut buf = [0; 260];
        let ok = Shell::SHGetPathFromIDListW(pidl, buf.as_mut_ptr()) != 0;
        CoTaskMemFree(pidl.cast());
        ok.then(|| path_from_wide(&buf))
    }
}

pub(super) fn foreground(pid: u32) -> Result<()> {
    unsafe extern "system" fn visit(window: HWND, arg: LPARAM) -> i32 {
        let mut owner = 0;
        // SAFETY: EnumWindows passes a live handle and our synchronous tuple.
        unsafe {
            let data = &mut *(arg as *mut (u32, HWND));
            wm::GetWindowThreadProcessId(window, &mut owner);
            if owner == data.0
                && wm::IsWindowVisible(window) != 0
                && wm::GetWindowLongW(window, wm::GWL_EXSTYLE) as u32 & wm::WS_EX_TOOLWINDOW == 0
            {
                data.1 = window;
                return 0;
            }
        }
        1
    }
    let mut data = (pid, null_mut() as HWND);
    // SAFETY: no callback survives EnumWindows.
    unsafe {
        wm::EnumWindows(Some(visit), (&raw mut data) as isize);
        ensure!(!data.1.is_null(), "等待游戏窗口 / Waiting for game window");
        if wm::IsIconic(data.1) != 0 {
            wm::ShowWindow(data.1, wm::SW_RESTORE);
        }
        wm::SetForegroundWindow(data.1);
    }
    Ok(())
}

fn prefers_dark(theme: &Theme) -> bool {
    match theme {
        Theme::Light => false,
        Theme::Dark => true,
        Theme::System => {
            let mut light = 0u32;
            let mut n = 4;
            // SAFETY: read a single DWORD; failing to read the optional
            // preference simply retains our dark default.
            unsafe {
                Registry::RegGetValueW(
                    Registry::HKEY_CURRENT_USER,
                    w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
                    w!("AppsUseLightTheme"),
                    Registry::RRF_RT_REG_DWORD,
                    null_mut(),
                    (&raw mut light).cast(),
                    &mut n,
                );
            }
            light == 0
        }
    }
}

fn post(hwnd: HWND, event: Event) {
    let wake = QUEUE.with_borrow_mut(|q| {
        let empty = q.is_empty();
        if !(matches!(event, Event::Tick | Event::Refresh)
            && q.iter().any(|e| std::mem::discriminant(e) == std::mem::discriminant(&event)))
        {
            q.push(event);
        }
        empty
    });
    // SAFETY: wake-up messages carry no pointers or ownership.
    if wake {
        unsafe {
            wm::PostMessageW(hwnd, WAKE, 0, 0);
        }
    }
}

fn frame() -> Option<Rc<Frame>> {
    FRAME.with_borrow(Clone::clone)
}

unsafe extern "system" fn window(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: the OS invokes this callback for the registered class. Message
    // pointers below are only dereferenced for their documented messages and
    // are neither retained nor put in the queue.
    unsafe {
        match msg {
            WAKE | wm::WM_ERASEBKGND => return 1,
            wm::WM_DESTROY => {
                wm::PostQuitMessage(0);
                return 0;
            }
            wm::WM_CLOSE => {
                post(hwnd, Event::Close);
                return 0;
            }
            wm::WM_SIZE | wm::WM_SETTINGCHANGE | wm::WM_THEMECHANGED => {
                if w != wm::SIZE_MINIMIZED as usize || msg != wm::WM_SIZE {
                    post(hwnd, Event::Refresh);
                }
                return 0;
            }
            wm::WM_GETMINMAXINFO if l != 0 => {
                let min = &mut (*(l as *mut wm::MINMAXINFO)).ptMinTrackSize;
                let d = dpi::GetDpiForWindow(hwnd).max(96);
                min.x = px(816, d).min(wm::GetSystemMetrics(wm::SM_CXSCREEN));
                min.y = px(507, d).min(wm::GetSystemMetrics(wm::SM_CYSCREEN));
                return 0;
            }
            wm::WM_DPICHANGED if l != 0 => {
                let r = &*(l as *const RECT);
                wm::SetWindowPos(
                    hwnd,
                    null_mut(),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    wm::SWP_NOZORDER | wm::SWP_NOACTIVATE,
                );
                post(hwnd, Event::Refresh);
                return 0;
            }
            wm::WM_TIMER => {
                post(hwnd, Event::Tick);
                return 0;
            }
            wm::WM_MOUSEWHEEL => {
                let delta = (w >> 16) as i16 as i32;
                post(hwnd, Event::Scroll(-delta * 78 / 120));
                return 0;
            }
            wm::WM_VSCROLL if l == 0 => {
                let event = match (w & 65535) as i32 {
                    wm::SB_LINEUP => Event::Scroll(-38),
                    wm::SB_LINEDOWN => Event::Scroll(38),
                    wm::SB_PAGEUP => Event::Scroll(-320),
                    wm::SB_PAGEDOWN => Event::Scroll(320),
                    wm::SB_THUMBPOSITION | wm::SB_THUMBTRACK => Event::Thumb((w >> 16) as i32),
                    wm::SB_TOP => Event::Thumb(0),
                    wm::SB_BOTTOM => Event::Thumb(i32::MAX),
                    _ => return 0,
                };
                post(hwnd, event);
                return 0;
            }
            wm::WM_PAINT => {
                let mut info = gdi::PAINTSTRUCT::default();
                let dc = gdi::BeginPaint(hwnd, &mut info);
                if let Some(f) = frame() {
                    f.bitmap.blit(dc);
                }
                gdi::EndPaint(hwnd, &info);
                return 0;
            }
            wm::WM_PRINTCLIENT if w != 0 => {
                if let Some(f) = frame() {
                    f.bitmap.blit(w as gdi::HDC);
                }
                return 0;
            }
            wm::WM_CTLCOLOREDIT | wm::WM_CTLCOLORSTATIC => {
                if let Some(f) = frame() {
                    let dc = w as gdi::HDC;
                    gdi::SetBkColor(dc, f.theme.color(Ink::Well));
                    gdi::SetTextColor(dc, f.theme.color(Ink::Text));
                    return f.theme.brush as isize;
                }
            }
            wm::WM_DRAWITEM if l != 0 => {
                let item = &*(l as *const Controls::DRAWITEMSTRUCT);
                if let Some(f) = frame()
                    && let Some(i) = item.CtlID.checked_sub(FIRST)
                    && let Some(widget) = f.view.widgets.get(i as usize)
                {
                    f.bitmap.control(&f.theme, widget, item, HOVER.get() == item.hwndItem);
                    return 1;
                }
            }
            wm::WM_COMMAND if !SYNC.get() && l != 0 => {
                let id = (w & 65535) as u32;
                let code = (w >> 16) as u32;
                if let Some(f) = frame()
                    && let Some(widget) = id.checked_sub(FIRST).and_then(|i| f.view.widgets.get(i as usize))
                    && widget.enabled
                {
                    match widget.role {
                        Role::Click(action, _) if code == wm::BN_CLICKED => {
                            let mut r = RECT::default();
                            wm::GetWindowRect(l as HWND, &mut r);
                            post(hwnd, Event::Click(action, (r.left, r.bottom)));
                        }
                        Role::Edit(name) if code == wm::EN_CHANGE && name != Edit::Environment => {
                            post(hwnd, Event::Text(name, read_text(l as HWND)));
                        }
                        Role::Edit(Edit::Width | Edit::Height) if code == wm::EN_KILLFOCUS => {
                            post(hwnd, Event::Save);
                        }
                        _ => {}
                    }
                }
                return 0;
            }
            _ => {}
        }
        wm::DefWindowProcW(hwnd, msg, w, l)
    }
}

struct Desktop {
    hwnd: HWND,
    children: Vec<(HWND, Role)>,
    scale: u32,
    dark: bool,
    theme: Rc<ThemeResources>,
}

impl Desktop {
    fn rebuild(&mut self, app: &mut App) -> Result<()> {
        let h = self.hwnd;
        let mut client = RECT::default();
        // SAFETY: queried on the owning thread while h is live.
        let actual = unsafe {
            wm::GetClientRect(h, &mut client);
            dpi::GetDpiForWindow(h).max(96)
        };
        if client.right < 200 || client.bottom < 180 {
            return Ok(());
        }
        let dpi = actual.min((client.right as u32 * 96) / 765).min((client.bottom as u32 * 96) / 464).max(64);
        let w = logical(client.right, dpi);
        let height = logical(client.bottom, dpi);
        let dark = prefers_dark(&app.cfg.theme);
        let force = self.scale != dpi || self.dark != dark;
        if force {
            self.dark = dark;
            self.scale = dpi;
            self.theme = Rc::new(ThemeResources::new(dpi, dark));
            let flag = i32::from(dark);
            // SAFETY: writes the local window's title-bar property, not the OS theme.
            unsafe {
                DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE as u32, (&raw const flag).cast(), 4);
            }
        }
        let mut view = app.screen(w, height);
        if app.scroll > view.max_scroll {
            app.scroll = view.max_scroll;
            view = app.screen(w, height);
        }
        let bitmap = Buffer::new(h, client.right, client.bottom)?;
        bitmap.render(&view, &self.theme);
        let next = Rc::new(Frame { view, theme: Rc::clone(&self.theme), bitmap });
        let previous = FRAME.replace(Some(Rc::clone(&next)));
        SYNC.set(true);
        let result = self.controls(&next, previous.as_deref(), force, app);
        SYNC.set(false);
        result?;
        // SAFETY: SCROLLINFO lives through the call; the DC and windows
        // remain live until our outer loop receives WM_QUIT.
        unsafe {
            let page = next.view.bottom();
            let bar = wm::SCROLLINFO {
                cbSize: size_of::<wm::SCROLLINFO>() as u32,
                fMask: wm::SIF_RANGE | wm::SIF_PAGE | wm::SIF_POS,
                nMin: 0,
                nMax: next.view.max_scroll + page - 1,
                nPage: page as u32,
                nPos: app.scroll,
                nTrackPos: 0,
            };
            Controls::SetScrollInfo(h, wm::SB_VERT, &bar, 1);
            wm::SetWindowTextW(h, wide(app.frame_title()).as_ptr());
            gdi::RedrawWindow(h, null(), null_mut(), gdi::RDW_INVALIDATE | gdi::RDW_ALLCHILDREN);
        }
        Ok(())
    }

    fn controls(&mut self, f: &Frame, old: Option<&Frame>, force: bool, app: &App) -> Result<()> {
        // SAFETY: all HWNDs are owned by this thread and WM_COMMAND feedback
        // is suppressed for this synchronous reconciliation. Edits retain
        // their handle, focus and selection while typing.
        unsafe {
            let count = f.view.widgets.len();
            let first_change = self
                .children
                .iter()
                .zip(&f.view.widgets)
                .position(|((_, role), w)| {
                    !matches!((role, w.role), (Role::Click(..), Role::Click(..))) && *role != w.role
                })
                .unwrap_or(count);
            if first_change < self.children.len() {
                for (child, _) in self.children.drain(first_change..) {
                    wm::DestroyWindow(child);
                }
            }
            for (i, item) in f.view.widgets.iter().enumerate() {
                let rect = native(item.rect, self.scale);
                let previous = old.and_then(|p| p.view.widgets.get(i));
                let create = i >= self.children.len();
                let (class, style) = match item.role {
                    Role::Click(..) => (w!("BUTTON"), wm::BS_OWNERDRAW as u32),
                    Role::Edit(Edit::Environment) => (
                        w!("EDIT"),
                        (wm::ES_READONLY | wm::ES_MULTILINE | wm::ES_AUTOVSCROLL) as u32 | wm::WS_VSCROLL,
                    ),
                    Role::Edit(Edit::Width | Edit::Height) => (w!("EDIT"), wm::ES_NUMBER as u32),
                    Role::Edit(_) => (w!("EDIT"), wm::ES_AUTOHSCROLL as u32),
                };
                if create {
                    let child = wm::CreateWindowExW(
                        0,
                        class,
                        wide(&item.caption(app)).as_ptr(),
                        style | wm::WS_CHILD | wm::WS_TABSTOP | wm::WS_VISIBLE,
                        rect.left,
                        rect.top,
                        rect.right - rect.left,
                        rect.bottom - rect.top,
                        self.hwnd,
                        (FIRST as usize + i) as wm::HMENU,
                        GetModuleHandleW(null()),
                        null(),
                    );
                    ensure!(!child.is_null(), "creating control {i}: {}", std::io::Error::last_os_error());
                    self.children.push((child, item.role));
                }
                let (child, role) = &mut self.children[i];
                *role = item.role;
                let h = *child;
                if create || force || previous.is_none_or(|p| p.rect != item.rect) {
                    wm::SetWindowPos(
                        h,
                        null_mut(),
                        rect.left,
                        rect.top,
                        rect.right - rect.left,
                        rect.bottom - rect.top,
                        wm::SWP_NOZORDER | wm::SWP_NOACTIVATE,
                    );
                }
                if create || force || previous.is_none_or(|p| p.enabled != item.enabled) {
                    keys::EnableWindow(h, i32::from(item.enabled));
                }
                if create || force {
                    let face = if matches!(item.role, Role::Edit(Edit::Key | Edit::Value | Edit::Environment)) {
                        Face::Mono
                    } else {
                        Face::Body
                    };
                    wm::SendMessageW(h, wm::WM_SETFONT, self.theme.font(face) as usize, 0);
                }
                if let Role::Edit(field) = item.role {
                    let hint = match field {
                        Edit::Search => app.t("搜索全部 88 项 / 键名", "Search 88 options / keys"),
                        Edit::Key => "VICTORY_…",
                        Edit::Value => app.t("值", "Value"),
                        _ => "",
                    };
                    if !hint.is_empty() {
                        wm::SendMessageW(h, Controls::EM_SETCUEBANNER, 1, wide(hint).as_ptr() as isize);
                    }
                    if keys::GetFocus() != h && read_text(h) != item.text {
                        wm::SetWindowTextW(h, wide(&item.text).as_ptr());
                    }
                } else if !create {
                    let caption = item.caption(app);
                    if read_text(h) != caption {
                        wm::SetWindowTextW(h, wide(&caption).as_ptr());
                    }
                }
            }
        }
        Ok(())
    }

    fn hover(&self) {
        // SAFETY: the lookup is scoped to the child handles we currently own.
        unsafe {
            let mut pt = POINT::default();
            wm::GetCursorPos(&mut pt);
            let under = wm::WindowFromPoint(pt);
            let old = HOVER.replace(under);
            if under != old {
                for &(id, role) in &self.children {
                    if matches!(role, Role::Click(..)) && (id == under || id == old) {
                        gdi::InvalidateRect(id, null(), 0);
                    }
                }
            }
        }
    }

    fn event(&mut self, app: &mut App, event: Event) -> Result<bool> {
        match event {
            Event::Close => {
                if app.job.as_ref().is_some_and(Job::cancellable) {
                    if !confirm(self.hwnd, app.t("取消下载并退出？", "Cancel download and exit?")) {
                        return Ok(false);
                    }
                    if let Some(job) = &app.job {
                        job.cancel();
                    }
                }
                if app.dirty
                    && let Err(err) = app.save()
                    && !confirm(
                        self.hwnd,
                        &format!("{err:#}\n{}", app.t("放弃未保存的更改？", "Discard unsaved changes?")),
                    )
                {
                    return Ok(false);
                }
                // SAFETY: destruction is only requested once, on our UI thread.
                unsafe {
                    wm::DestroyWindow(self.hwnd);
                }
                return Ok(false);
            }
            Event::Click(action, pos) => app.perform(self.hwnd, action, pos)?,
            Event::Text(field, value) => {
                app.text(field, value);
                if !matches!(field, Edit::Search) {
                    return Ok(false);
                }
            }
            Event::Save => {
                if app.dirty {
                    app.save()?
                }
            }
            Event::Tick => {
                self.hover();
                return Ok(app.tick());
            }
            Event::Scroll(delta) => {
                let max = frame().map_or(0, |f| f.view.max_scroll);
                let n = (app.scroll + delta).clamp(0, max);
                if app.scroll == n {
                    return Ok(false);
                }
                app.scroll = n;
            }
            Event::Thumb(n) => app.scroll = n.clamp(0, frame().map_or(0, |f| f.view.max_scroll)),
            Event::Refresh => {}
        }
        Ok(true)
    }
}

fn start(file: PathBuf) -> Result<()> {
    let mut app = App::open(file)?;
    // SAFETY: use our registered class, top-level styles, valid client size
    // and module. No raw state pointer or reference escapes CreateWindowExW.
    let h = unsafe {
        let instance = GetModuleHandleW(null());
        let class = wm::WNDCLASSW {
            style: wm::CS_HREDRAW | wm::CS_VREDRAW,
            lpfnWndProc: Some(window),
            hInstance: instance,
            hCursor: wm::LoadCursorW(null_mut(), wm::IDC_ARROW),
            lpszClassName: CLASS,
            ..Default::default()
        };
        ensure!(wm::RegisterClassW(&class) != 0, "cannot register Night Drive");
        let h = wm::CreateWindowExW(
            wm::WS_EX_CONTROLPARENT,
            CLASS,
            wide(app.frame_title()).as_ptr(),
            wm::WS_OVERLAPPEDWINDOW | wm::WS_CLIPCHILDREN,
            wm::CW_USEDEFAULT,
            wm::CW_USEDEFAULT,
            1024,
            770,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        ensure!(!h.is_null(), "creating launcher: {}", std::io::Error::last_os_error());
        let d = dpi::GetDpiForWindow(h).max(96);
        let mut r = RECT { left: 0, top: 0, right: px(1024, d), bottom: px(770, d) };
        dpi::AdjustWindowRectExForDpi(&mut r, wm::WS_OVERLAPPEDWINDOW, 0, wm::WS_EX_CONTROLPARENT, d);
        let mut work = RECT::default();
        wm::SystemParametersInfoW(wm::SPI_GETWORKAREA, 0, (&raw mut work).cast(), 0);
        let width = (r.right - r.left).min((work.right - work.left - 14).max(784));
        let height = (r.bottom - r.top).min((work.bottom - work.top - 14).max(464));
        wm::SetWindowPos(
            h,
            null_mut(),
            ((work.right + work.left - width) / 2).max(0),
            ((work.bottom + work.top - height) / 2).max(0),
            width,
            height,
            wm::SWP_NOZORDER,
        );
        h
    };
    let mut desk = Desktop {
        hwnd: h,
        children: Vec::new(),
        scale: 0,
        dark: false,
        theme: Rc::new(ThemeResources::new(96, false)),
    };
    desk.rebuild(&mut app)?;
    // SAFETY: standard Win32 message pump; no GUI callbacks after WM_QUIT.
    unsafe {
        wm::ShowWindow(h, wm::SW_SHOWNORMAL);
        wm::SetTimer(h, 1, 150, None);
    }
    app.migrate(h)?;
    app.begin(Component::Scan, None)?;
    let mut msg = wm::MSG::default();
    // SAFETY: the current thread owns the queue and the dialog window.
    while unsafe { wm::GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
        // SAFETY: synchronous dispatch of a message returned by GetMessageW.
        unsafe {
            let key = msg.wParam as u16;
            if msg.message == wm::WM_KEYDOWN
                && key == keys::VK_RETURN
                && desk.children.iter().any(|&(h, role)| h == msg.hwnd && matches!(role, Role::Click(..)))
            {
                wm::SendMessageW(msg.hwnd, wm::BM_CLICK, 0, 0);
            } else if msg.message == wm::WM_KEYDOWN
                && key == 0x53
                && keys::GetKeyState(keys::VK_CONTROL as i32) < 0
            {
                post(h, Event::Save);
            } else if msg.message == wm::WM_KEYDOWN && matches!(key, keys::VK_NEXT | keys::VK_PRIOR) {
                post(h, Event::Scroll(if key == keys::VK_NEXT { 320 } else { -320 }));
            } else if wm::IsDialogMessageW(h, &msg) == 0 {
                wm::TranslateMessage(&msg);
                wm::DispatchMessageW(&msg);
            }
        }
        let mut refresh = false;
        for event in QUEUE.take() {
            // SAFETY: an earlier Close event may have destroyed this window.
            if unsafe { wm::IsWindow(h) } == 0 {
                break;
            }
            match desk.event(&mut app, event) {
                Ok(dirty) => refresh |= dirty,
                Err(e) => {
                    error(h, &format!("{e:#}"));
                    app.fail(e);
                    refresh = true;
                }
            }
        }
        // SAFETY: do not rebuild after a close event or while iconified.
        if refresh && unsafe { wm::IsWindow(h) != 0 && wm::IsIconic(h) == 0 } {
            desk.rebuild(&mut app)?
        }
    }
    FRAME.take();
    Ok(())
}

pub(super) fn run(file: PathBuf) -> Result<()> {
    // SAFETY: set awareness before creating UI, and pair successful COM
    // initialisation with CoUninitialize even on an early error.
    let com = unsafe {
        dpi::SetProcessDpiAwarenessContext(dpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32)
    };
    let result = start(file);
    if let Err(e) = &result {
        error(null_mut(), &format!("{e:#}"));
    }
    if com >= 0 {
        // SAFETY: same thread as the successful CoInitializeEx above.
        unsafe {
            CoUninitialize();
        }
    }
    result
}
