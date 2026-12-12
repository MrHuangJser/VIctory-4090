//! Native Windows GUI launcher for `victory.exe`.
//!
//! Shown automatically when `victory.exe` is started with no arguments (or via
//! `victory gui`). Built purely on Win32 Common Controls v6 + GDI with zero
//! additional crate dependencies so `Cargo.lock` and shader caches stay untouched.
//!
//! Features:
//! - Persistent configuration stored in `victory-launcher.toml` (`victory-core`).
//! - 5 tabbed pages: Paths & System, Graphics / DLSS / FrameGen / RT,
//!   Performance HUD (with a live 1:1 pixel-identical WYSIWYG preview rendered
//!   by `victory_hle::hud`), Advanced Run Mode & Custom `VICTORY_*`
//!   Environment Editor + Live Effective ENV Preview, and Hidden Engine
//!   Graphics Settings (all 88 hidden engine settings with category filter,
//!   live search, Inspector editor, batch category presets & Larp import).
//! - Spawns a clean `victory.exe run <exe> --console <model> --execute` child
//!   process so Win32 GUI/Shell DLLs never fragment the title's reserved virtual
//!   address space.

#![allow(clippy::too_many_arguments)]

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};

use anyhow::Result;
use victory_core::launcher_config::{EnvOverride, LauncherConfig, RtMode, RunMode, UiLanguage};
use victory_game::settings::ini::IniFile;
use victory_game::settings::{GfxPreset, SETTINGS};
use victory_hle::hud::{self, HudConfig, HudCpuMode, HudItems, HudPosition};

#[path = "launcher_gfx.rs"]
mod gfx_ui;
use gfx_ui::GfxFilter;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging as wm;

// ---------------------------------------------------------------------------
// Minimal Win32 FFI bindings not exposed by `apps/victory`'s narrow feature set
// ---------------------------------------------------------------------------

#[allow(clippy::upper_case_acronyms)]
type HBRUSH = *mut c_void;
#[allow(clippy::upper_case_acronyms)]
type HFONT = *mut c_void;
#[allow(clippy::upper_case_acronyms)]
type HDC = *mut c_void;
#[allow(clippy::upper_case_acronyms)]
type HGDIOBJ = *mut c_void;
#[allow(clippy::upper_case_acronyms)]
type HBITMAP = *mut c_void;
#[allow(clippy::upper_case_acronyms)]
type HMENU = *mut c_void;

#[repr(C)]
struct InitCommonControlsEx {
    size: u32,
    icc: u32,
}

#[repr(C)]
struct TcItemW {
    mask: u32,
    state: u32,
    state_mask: u32,
    text: *mut u16,
    text_max: i32,
    image: i32,
    lparam: isize,
}

#[repr(C)]
struct NmHdr {
    hwnd_from: HWND,
    id_from: usize,
    code: u32,
}

#[repr(C)]
struct PaintStruct {
    hdc: HDC,
    erase: i32,
    rc_paint: RECT,
    restore: i32,
    inc_update: i32,
    reserved: [u8; 32],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BitmapInfoHeader {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bit_count: u16,
    compression: u32,
    size_image: u32,
    x_pels_per_meter: i32,
    y_pels_per_meter: i32,
    clr_used: u32,
    clr_important: u32,
}

#[repr(C)]
struct OpenFileNameW {
    struct_size: u32,
    hwnd_owner: HWND,
    instance: *mut c_void,
    filter: *const u16,
    custom_filter: *mut u16,
    max_cust_filter: u32,
    filter_index: u32,
    file: *mut u16,
    max_file: u32,
    file_title: *mut u16,
    max_file_title: u32,
    initial_dir: *const u16,
    title: *const u16,
    flags: u32,
    file_offset: u16,
    file_extension: u16,
    def_ext: *const u16,
    cust_data: isize,
    hook: *const c_void,
    template_name: *const u16,
    pv_reserved: *mut c_void,
    dw_reserved: u32,
    flags_ex: u32,
}

#[repr(C)]
struct BrowseInfoW {
    hwnd_owner: HWND,
    pidl_root: *const c_void,
    display_name: *mut u16,
    title: *const u16,
    flags: u32,
    callback: *const c_void,
    lparam: isize,
    image: i32,
}

#[link(name = "comctl32")]
unsafe extern "system" {
    fn InitCommonControlsEx(picce: *const InitCommonControlsEx) -> i32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateFontW(
        height: i32,
        width: i32,
        escapement: i32,
        orientation: i32,
        weight: i32,
        italic: u32,
        underline: u32,
        strikeout: u32,
        charset: u32,
        out_precision: u32,
        clip_precision: u32,
        quality: u32,
        pitch_and_family: u32,
        face_name: *const u16,
    ) -> HFONT;
    fn CreateSolidBrush(color: u32) -> HBRUSH;
    fn DeleteObject(obj: HGDIOBJ) -> i32;
    fn SelectObject(hdc: HDC, obj: HGDIOBJ) -> HGDIOBJ;
    fn SetBkMode(hdc: HDC, mode: i32) -> i32;
    fn SetBkColor(hdc: HDC, color: u32) -> u32;
    fn SetTextColor(hdc: HDC, color: u32) -> u32;
    fn CreateCompatibleDC(hdc: HDC) -> HDC;
    fn CreateCompatibleBitmap(hdc: HDC, cx: i32, cy: i32) -> HBITMAP;
    fn DeleteDC(hdc: HDC) -> i32;
    fn BitBlt(
        hdc_dest: HDC,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        hdc_src: HDC,
        x1: i32,
        y1: i32,
        rop: u32,
    ) -> i32;
    fn StretchDIBits(
        hdc: HDC,
        x_dest: i32,
        y_dest: i32,
        dest_w: i32,
        dest_h: i32,
        x_src: i32,
        y_src: i32,
        src_w: i32,
        src_h: i32,
        bits: *const c_void,
        bmi: *const BitmapInfoHeader,
        usage: u32,
        rop: u32,
    ) -> i32;
    fn SetStretchBltMode(hdc: HDC, mode: i32) -> i32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn BeginPaint(hwnd: HWND, ps: *mut PaintStruct) -> HDC;
    fn EndPaint(hwnd: HWND, ps: *const PaintStruct) -> i32;
    fn FillRect(hdc: HDC, rect: *const RECT, hbr: HBRUSH) -> i32;
    fn FrameRect(hdc: HDC, rect: *const RECT, hbr: HBRUSH) -> i32;
    fn DrawTextW(hdc: HDC, text: *const u16, cch: i32, rc: *mut RECT, format: u32) -> i32;
    fn InvalidateRect(hwnd: HWND, rect: *const RECT, erase: i32) -> i32;
    fn GetDpiForWindow(hwnd: HWND) -> u32;
    fn SetProcessDpiAwarenessContext(value: isize) -> i32;
    fn GetWindowTextLengthW(hwnd: HWND) -> i32;
    fn GetWindowTextW(hwnd: HWND, text: *mut u16, max_count: i32) -> i32;
    fn SetWindowTextW(hwnd: HWND, text: *const u16) -> i32;
    fn EnableWindow(hwnd: HWND, enable: i32) -> i32;
    fn GetClientRect(hwnd: HWND, rect: *mut RECT) -> i32;
    fn GetWindowRect(hwnd: HWND, rect: *mut RECT) -> i32;
    fn CreatePopupMenu() -> HMENU;
    fn AppendMenuW(hmenu: HMENU, flags: u32, id_new_item: usize, new_item: *const u16) -> i32;
    fn TrackPopupMenuEx(
        hmenu: HMENU,
        flags: u32,
        x: i32,
        y: i32,
        hwnd: HWND,
        lptpm: *const c_void,
    ) -> i32;
    fn DestroyMenu(hmenu: HMENU) -> i32;
    fn AllowSetForegroundWindow(process_id: u32) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
}

#[link(name = "comdlg32")]
unsafe extern "system" {
    fn GetOpenFileNameW(ofn: *mut OpenFileNameW) -> i32;
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn SHBrowseForFolderW(bi: *mut BrowseInfoW) -> *mut c_void;
    fn SHGetPathFromIDListW(pidl: *const c_void, path: *mut u16) -> i32;
    fn ShellExecuteW(
        hwnd: HWND,
        op: *const u16,
        file: *const u16,
        params: *const u16,
        dir: *const u16,
        show: i32,
    ) -> isize;
}

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoInitializeEx(reserved: *mut c_void, coinit: u32) -> i32;
    fn CoUninitialize();
    fn CoTaskMemFree(pv: *mut c_void);
}

// Win32 constants
const ICC_TAB_CLASSES: u32 = 0x0000_0008;
const ICC_STANDARD_CLASSES: u32 = 0x0000_4000;
const TCIF_TEXT: u32 = 0x0001;
const TCM_SETITEMW: u32 = 0x133D;
const TCM_INSERTITEMW: u32 = 0x133E;
const TCM_GETCURSEL: u32 = 0x130B;
const TCN_SELCHANGE: u32 = (-551i32) as u32;

const BM_GETCHECK: u32 = 0x00F0;
const BM_SETCHECK: u32 = 0x00F1;
const BST_UNCHECKED: usize = 0;
const BST_CHECKED: usize = 1;

const CB_ADDSTRING: u32 = 0x0143;
const CB_GETCURSEL: u32 = 0x0147;
const CB_RESETCONTENT: u32 = 0x014B;
const CB_SETCURSEL: u32 = 0x014E;
const CBN_SELCHANGE: u16 = 1;

const LB_ADDSTRING: u32 = 0x0180;
const LB_INSERTSTRING: u32 = 0x0181;
const LB_DELETESTRING: u32 = 0x0182;
const LB_RESETCONTENT: u32 = 0x0184;
const LB_SETCURSEL: u32 = 0x0186;
const LB_GETCURSEL: u32 = 0x0188;
const LB_GETTOPINDEX: u32 = 0x018E;
const LB_SETTOPINDEX: u32 = 0x0197;

const MF_STRING: u32 = 0x0000_0000;
const TPM_LEFTALIGN: u32 = 0x0000;
const TPM_BOTTOMALIGN: u32 = 0x0020;
const TPM_NONOTIFY: u32 = 0x0080;
const TPM_RETURNCMD: u32 = 0x0100;
const LBN_SELCHANGE: u16 = 1;
const LBN_DBLCLK: u16 = 2;

const EN_CHANGE: u16 = 0x0300;
const BN_CLICKED: u16 = 0;

const BS_PUSHBUTTON: u32 = 0x0000_0000;
const BS_AUTOCHECKBOX: u32 = 0x0000_0003;
const BS_GROUPBOX: u32 = 0x0000_0007;

const CBS_DROPDOWNLIST: u32 = 0x0003;
const ES_AUTOHSCROLL: u32 = 0x0080;
const ES_MULTILINE: u32 = 0x0004;
const ES_READONLY: u32 = 0x0800;
const ES_AUTOVSCROLL: u32 = 0x0040;
const LBS_NOTIFY: u32 = 0x0001;
const LBS_NOINTEGRALHEIGHT: u32 = 0x0100;
const SS_LEFT: u32 = 0x0000;
const SS_RIGHT: u32 = 0x0002;
const SS_NOPREFIX: u32 = 0x0080;
const SS_ENDELLIPSIS: u32 = 0x4000;
const EM_SETCUEBANNER: u32 = 0x1501;

const TRANSPARENT: i32 = 1;
const SRCCOPY: u32 = 0x00CC_0020;
const COLORONCOLOR: i32 = 3;
const DIB_RGB_COLORS: u32 = 0;
const DT_CENTER: u32 = 0x0001;
const DT_VCENTER: u32 = 0x0004;
const DT_SINGLELINE: u32 = 0x0020;
const DT_LEFT: u32 = 0x0000;
const DT_RIGHT: u32 = 0x0002;

const OFN_FILEMUSTEXIST: u32 = 0x0000_1000;
const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
const OFN_NOCHANGEDIR: u32 = 0x0000_0008;
const BIF_RETURNONLYFSDIRS: u32 = 0x0000_0001;
const BIF_NEWDIALOGSTYLE: u32 = 0x0000_0040;
const COINIT_APARTMENTTHREADED: u32 = 0x2;
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;

const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

// Control IDs
const ID_TAB: u16 = 100;

// Page 0: Paths & System
const ID_GAME_EXE: u16 = 201;
const ID_BROWSE_EXE: u16 = 202;
const ID_CACHE_DIR: u16 = 203;
const ID_BROWSE_CACHE: u16 = 204;
const ID_CLEAR_CACHE: u16 = 205;
const ID_DATA_DIR: u16 = 206;
const ID_BROWSE_DATA: u16 = 207;
const ID_HOME_DIR: u16 = 208;
const ID_BROWSE_HOME: u16 = 209;
const ID_CONSOLE: u16 = 210;
const ID_ADAPTER: u16 = 211;
const ID_FULLSCREEN: u16 = 212;
const ID_CONTROLS: u16 = 213;
const ID_MNK: u16 = 214;
const ID_IME_EN: u16 = 215;
const ID_MOUSE_CAP: u16 = 216;
const ID_SKIP_INTRO: u16 = 217;
const ID_ULTIMATE_EDITION: u16 = 218;
const ID_VICE_CITY_PACK: u16 = 219;
const ID_SCRIPT_RUNTIME_ON: u16 = 220;
const ID_SCRIPT_RUNTIME_DIR: u16 = 221;
const ID_BROWSE_SCRIPT_RUNTIME: u16 = 222;
const ID_OPEN_SCRIPT_DIR: u16 = 223;

// Page 1: Graphics / DLSS / FrameGen / Ray Tracing
const ID_RES_PRESET: u16 = 301;
const ID_CUSTOM_W: u16 = 302;
const ID_CUSTOM_H: u16 = 303;
const ID_FPS_CAP: u16 = 304;
const ID_RENDER_RES_LABEL: u16 = 305;
const ID_DLSS_MODE: u16 = 306;
const ID_DLSS_PRESET: u16 = 307;
const ID_GET_DLSS: u16 = 308;
const ID_FG_MULT: u16 = 309;
const ID_FG_TYPE: u16 = 310;
const ID_GET_FSR: u16 = 311;
const ID_MOVIE_GATE: u16 = 312;
const ID_MFG_UNLOCK: u16 = 313;
const ID_RT_MODE: u16 = 314;
const ID_RECORD_VIDEO: u16 = 315;

// Page 2: Performance HUD + live WYSIWYG preview
const ID_HUD_ENABLE: u16 = 401;
const ID_HUD_POS: u16 = 402;
const ID_HUD_CPU_MODE: u16 = 403;
const ID_HUD_FPS: u16 = 404;
const ID_HUD_FEATURES: u16 = 405;
const ID_HUD_RES: u16 = 406;
const ID_HUD_GPU: u16 = 407;
const ID_HUD_MEM: u16 = 408;
const ID_HUD_CPU: u16 = 409;
const ID_HUD_PREVIEW: u16 = 410;
const ID_HUD_ENGINE: u16 = 411;

// Page 3: Advanced Run Mode & Custom ENV editor + preview
const ID_RUN_MODE: u16 = 501;
const ID_ENV_KEY: u16 = 601;
const ID_ENV_VAL: u16 = 602;
const ID_ENV_ADD: u16 = 603;
const ID_ENV_TOGGLE: u16 = 604;
const ID_ENV_DEL: u16 = 605;
const ID_ENV_LIST: u16 = 606;
const ID_ENV_PREVIEW: u16 = 607;

// Footer bar & header language switch
const ID_BTN_PRELOAD: u16 = 701;
const ID_BTN_GET_D3D12: u16 = 702;
const ID_BTN_OPEN_DIR: u16 = 703;
const ID_BTN_RESET: u16 = 704;
const ID_BTN_SAVE: u16 = 705;
const ID_BTN_LAUNCH: u16 = 706;
const ID_BTN_LANG: u16 = 707;

// Preload button dropdown menu item IDs (returned directly via TPM_RETURNCMD)
const ID_MENU_PRELOAD_SMART: usize = 901;
const ID_MENU_PRELOAD_ALL: usize = 902;

/// Pipeline scope selected from the GUI Preload button's dropdown menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreloadScope {
    /// Default smart preload: warms only pipelines used by earlier runs when a
    /// used-pipeline list is present, or all known pipelines on first run.
    Smart,
    /// Full preload (`--all`): warms every known pipeline regardless of any
    /// recorded used-pipeline list.
    All,
}

fn preload_menu_items(lang: UiLanguage) -> [(usize, &'static str); 2] {
    if lang.is_en() {
        [
            (ID_MENU_PRELOAD_SMART, "Preload Used Pipelines (Default, Fast)"),
            (ID_MENU_PRELOAD_ALL, "Preload All Pipelines (--all, Full / Slower)"),
        ]
    } else {
        [
            (ID_MENU_PRELOAD_SMART, "预热常用管线（默认 · 快速）"),
            (ID_MENU_PRELOAD_ALL, "预热全部管线（--all · 完整但较慢）"),
        ]
    }
}

fn preload_scope_from_menu_id(cmd_id: i32) -> Option<PreloadScope> {
    match usize::try_from(cmd_id).ok()? {
        ID_MENU_PRELOAD_SMART => Some(PreloadScope::Smart),
        ID_MENU_PRELOAD_ALL => Some(PreloadScope::All),
        _ => None,
    }
}

fn build_preload_args(folder: &str, scope: PreloadScope) -> Vec<String> {
    let mut args = vec!["preload".to_owned(), folder.to_owned()];
    if scope == PreloadScope::All {
        args.push("--all".to_owned());
    }
    args
}

// Page 4: Hidden Engine Graphics Settings (all 88 settings in `settings.ini`)
const ID_GFX_PRESET: u16 = 801;
const ID_GFX_APPLY_PRESET: u16 = 802;
const ID_GFX_OPEN_INI: u16 = 803;
const ID_GFX_IMPORT_LARP: u16 = 804;
const ID_GFX_RESET_INI: u16 = 805;
const ID_GFX_LIVE_RESET: u16 = 806;
const ID_GFX_STATUS: u16 = 807;
const ID_GFX_FILTER: u16 = 810;
const ID_GFX_SEARCH: u16 = 811;
const ID_GFX_CLEAR_FILTER: u16 = 812;
const ID_GFX_FILTER_COUNT: u16 = 813;
const ID_GFX_LIST: u16 = 814;
const ID_GFX_SEL_TITLE: u16 = 815;
const ID_GFX_SEL_META: u16 = 816;
const ID_GFX_SEL_TIMING: u16 = 817;
const ID_GFX_SEL_ABOUT: u16 = 818;
const ID_GFX_SEL_VALUE: u16 = 819;
const ID_GFX_SEL_PREV: u16 = 820;
const ID_GFX_SEL_NEXT: u16 = 821;
const ID_GFX_SEL_RESET: u16 = 822;
const ID_GFX_BATCH_PERF: u16 = 823;
const ID_GFX_BATCH_HIGH: u16 = 824;
const ID_GFX_BATCH_ULTRA: u16 = 825;
const ID_GFX_BATCH_DEFAULT: u16 = 826;

#[inline]
const fn tr<'a>(lang: UiLanguage, zh: &'a str, en: &'a str) -> &'a str {
    if lang.is_en() { en } else { zh }
}

// Bilingual option tables: (config value, zh-CN label, en-US label)
const CONSOLE_OPTS: &[(&str, &str, &str)] = &[
    ("series-x", "Xbox Series X（高画质 / 1440p - 4K）", "Xbox Series X (High Quality / 1440p - 4K)"),
    ("series-s", "Xbox Series S（轻量 / 720p - 1080p）", "Xbox Series S (Lightweight / 720p - 1080p)"),
];
const CONTROLS_OPTS: &[(&str, &str, &str)] = &[
    ("", "自动检测（手柄 / 键鼠）", "Auto-Detect (Gamepad / KBM)"),
    ("keyboard", "强制键鼠", "Keyboard & Mouse Only"),
    ("gamepad", "仅手柄 (XInput)", "Gamepad Only (XInput)"),
    ("dualsense", "DualSense 原生", "DualSense Native"),
];
const RES_OPTS: &[(&str, &str, &str)] = &[
    ("2560x1440", "2560 × 1440 (2K QHD)", "2560 × 1440 (2K QHD)"),
    ("3840x2160", "3840 × 2160 (4K UHD)", "3840 × 2160 (4K UHD)"),
    ("1920x1080", "1920 × 1080 (1080p FHD)", "1920 × 1080 (1080p FHD)"),
    ("1080to1440", "1920×1080 → 2560×1440 (游戏内超分)", "1920×1080 → 2560×1440 (In-Title Upscale)"),
    ("custom", "自定义分辨率...", "Custom Resolution..."),
];
const FPS_OPTS: &[(u32, &str, &str)] = &[
    (0, "不限制（解锁帧率）", "Uncapped (Unlocked FPS)"),
    (144, "144 FPS", "144 FPS"),
    (120, "120 FPS", "120 FPS"),
    (60, "60 FPS", "60 FPS"),
    (30, "30 FPS（主机默认）", "30 FPS (Console Default)"),
];
const DLSS_OPTS: &[(&str, &str, &str)] = &[
    ("off", "关闭（原生渲染）", "Off (Native Rendering)"),
    ("dlaa", "DLAA（100% 原生抗锯齿）", "DLAA (100% Native Anti-Aliasing)"),
    ("quality", "质量 Quality (66.7%)", "Quality (66.7%)"),
    ("balanced", "平衡 Balanced (58.0%)", "Balanced (58.0%)"),
    ("performance", "性能 Performance (50.0%)", "Performance (50.0%)"),
    ("ultraperformance", "超高性能 Ultra Perf (33.3%)", "Ultra Performance (33.3%)"),
];
const DLSS_PRESET_OPTS: &[(&str, &str, &str)] = &[
    ("", "默认（驱动默认）", "Default (Driver Default)"),
    ("auto", "自动（按模式匹配 K/M/L）", "Auto (Match K/M/L by Mode)"),
    ("k", "Preset K (Transformer)", "Preset K (Transformer)"),
    ("j", "Preset J", "Preset J"),
    ("m", "Preset M", "Preset M"),
    ("l", "Preset L", "Preset L"),
];
const FG_MULT_OPTS: &[(u32, &str, &str)] = &[
    (0, "关闭", "Off"),
    (2, "开启 2×（插入 1 帧）", "On 2× (1 Generated Frame)"),
    (3, "开启 3×（RTX 50 / MFG）", "On 3× (RTX 50 / MFG)"),
    (4, "开启 4×（RTX 50）", "On 4× (RTX 50)"),
    (5, "开启 5×（RTX 50）", "On 5× (RTX 50)"),
    (6, "开启 6×（RTX 50）", "On 6× (RTX 50)"),
];
const FG_TYPE_OPTS: &[(&str, &str, &str)] = &[
    ("auto", "自动 (RTX 40+ DLSS / 其余 FSR 3)", "Auto (RTX 40+ DLSS / Others FSR 3)"),
    ("dlss", "NVIDIA DLSS Frame Generation", "NVIDIA DLSS Frame Generation"),
    ("fsr", "AMD FSR 3 Frame Generation (2×)", "AMD FSR 3 Frame Generation (2×)"),
    ("fsr4", "AMD FSR 4（实验性）", "AMD FSR 4 (Experimental)"),
];
const RT_OPTS: &[(RtMode, &str, &str)] = &[
    (RtMode::HwRt, "硬件光追 DXR 1.1 (VICTORY_HW_RT=1)", "Hardware RT DXR 1.1 (HW_RT=1)"),
    (RtMode::SwRt, "软件 BVH 光追 (VICTORY_BVH_BUILDER=1)", "Software BVH RT (BVH_BUILDER=1)"),
    (RtMode::Off, "关闭光追（自动环境光估算，速度最快）", "Off (Auto Ambient Lighting, Fastest)"),
];
const HUD_POS_OPTS: &[(&str, &str, &str)] = &[
    ("top-left", "左上角", "Top-Left"),
    ("top-right", "右上角", "Top-Right"),
    ("bottom-left", "左下角", "Bottom-Left"),
    ("bottom-right", "右下角", "Bottom-Right"),
];
const HUD_CPU_OPTS: &[(&str, &str, &str)] = &[
    ("logical", "逻辑核热力柱 + 数值", "Logical Core Bars + %"),
    ("physical", "物理核双列进度条", "Physical Core Grid"),
];
const RUN_MODE_OPTS: &[(RunMode, &str, &str)] = &[
    (
        RunMode::Optimal,
        "默认最优（推荐：全内置加速与内存优化直接生效）",
        "Optimal (Recommended: Built-In Speed & Memory Opts)",
    ),
    (
        RunMode::Safe,
        "安全兼容模式（排障用：关闭多线程录制 / ReBAR / 激进浮点）",
        "Safe Mode (Debug: Disables Thin Lists / ReBAR / Fast Float)",
    ),
];
const GFX_PRESET_OPTS: &[(&str, &str, &str)] = &[
    ("", "原生主机 / 仅按 settings.ini", "Stock Console / settings.ini Only"),
    ("performance", "性能优先 (Performance)", "Performance (Lower GPU Load)"),
    ("high", "PC 高画质 (High)", "High (PC Quality + Auto Budget)"),
    ("ultra", "PC 极致 (Ultra · 4090/5090)", "Ultra (Max PC Benchmark + Auto Budget)"),
];

struct PreviewState {
    enabled: bool,
    position: HudPosition,
    width: u32,
    height: u32,
    bgra: Vec<u8>,
    caption: String,
    disabled_msg: &'static str,
    tag_msg: &'static str,
}

impl PreviewState {
    const fn empty() -> Self {
        Self {
            enabled: true,
            position: HudPosition::TopLeft,
            width: 0,
            height: 0,
            bgra: Vec::new(),
            caption: String::new(),
            disabled_msg: "性能统计 HUD 已关闭（纯净游戏画面）",
            tag_msg: "方案 A · 游戏内像素 1:1 渲染",
        }
    }
}

struct LauncherState {
    hwnd: HWND,
    dpi: u32,
    font_ui: HFONT,
    font_bold: HFONT,
    font_mono: HFONT,
    brush_bg: HBRUSH,
    brush_card: HBRUSH,
    config_path: PathBuf,
    program_dir: PathBuf,
    cfg: LauncherConfig,
    adapters: Vec<(String, String)>, // (env value, display label; index 0 is auto)
    logical_cores: usize,
    tab: HWND,
    status_label: HWND,
    summary_label: HWND,
    preview_hwnd: HWND,
    pages: [Vec<HWND>; 5],
    i18n_ctrls: Vec<(HWND, &'static str, &'static str)>,
    current_page: usize,
    gfx_ini: IniFile,
    gfx_ini_path: Option<PathBuf>,
    gfx_filter: GfxFilter,
    gfx_search: String,
    gfx_filtered: Vec<usize>,
    gfx_selected_setting: Option<usize>,
}

thread_local! {
    static STATE: RefCell<Option<LauncherState>> = const { RefCell::new(None) };
    // Separated from `STATE` so synchronous Win32 re-entrancy (`WM_CTLCOLORSTATIC`,
    // `WM_PAINT` during modal dialogs or `SetWindowTextW`) never aliases `STATE`.
    static PREVIEW: RefCell<PreviewState> = const { RefCell::new(PreviewState::empty()) };
    static BG_BRUSH: Cell<HBRUSH> = const { Cell::new(std::ptr::null_mut()) };
    static UI_FONT: Cell<HFONT> = const { Cell::new(std::ptr::null_mut()) };
    static UI_DPI: Cell<u32> = const { Cell::new(96) };
    static SUPPRESS_EVENTS: Cell<bool> = const { Cell::new(false) };
}

/// RAII guard that silences synchronous `EN_CHANGE` / `WM_COMMAND` notifications
/// fired by Win32 while our own code updates controls programmatically.
struct SuppressGuard(bool);

impl SuppressGuard {
    fn enter() -> Self {
        let prev = SUPPRESS_EVENTS.with(|c| {
            let p = c.get();
            c.set(true);
            p
        });
        Self(prev)
    }
}

impl Drop for SuppressGuard {
    fn drop(&mut self) {
        SUPPRESS_EVENTS.with(|c| c.set(self.0));
    }
}

fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s).encode_wide().chain([0]).collect()
}

/// Escapes `&` to `&&` so Win32 `STATIC`, `BUTTON`, and `SysTabControl32`
/// render ampersands literally instead of swallowing them as mnemonic prefixes.
fn escape_amp(s: &str) -> std::borrow::Cow<'_, str> {
    if s.contains('&') {
        std::borrow::Cow::Owned(s.replace('&', "&&"))
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    std::ffi::OsString::from_wide(&buf[..end])
        .to_string_lossy()
        .into_owned()
}

fn scale(px: i32, dpi: u32) -> i32 {
    (px * dpi as i32 + 48) / 96
}

fn get_ctrl(hwnd: HWND, id: u16) -> HWND {
    // SAFETY: standard child-window lookup on our live top-level window.
    unsafe { wm::GetDlgItem(hwnd, i32::from(id)) }
}

fn get_text(ctrl: HWND) -> String {
    if ctrl.is_null() {
        return String::new();
    }
    // SAFETY: standard Win32 text query into a sized buffer.
    unsafe {
        let len = GetWindowTextLengthW(ctrl);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let got = GetWindowTextW(ctrl, buf.as_mut_ptr(), buf.len() as i32);
        from_wide(&buf[..got.max(0) as usize])
    }
}

fn set_text(ctrl: HWND, s: &str) {
    if ctrl.is_null() {
        return;
    }
    let w = wide(s);
    // SAFETY: `w` is NUL-terminated UTF-16.
    unsafe {
        SetWindowTextW(ctrl, w.as_ptr());
    }
}

fn get_checked(ctrl: HWND) -> bool {
    if ctrl.is_null() {
        return false;
    }
    // SAFETY: standard checkbox query.
    unsafe { wm::SendMessageW(ctrl, BM_GETCHECK, 0, 0) as usize == BST_CHECKED }
}

fn set_checked(ctrl: HWND, on: bool) {
    if ctrl.is_null() {
        return;
    }
    // SAFETY: standard checkbox update.
    unsafe {
        wm::SendMessageW(
            ctrl,
            BM_SETCHECK,
            if on { BST_CHECKED } else { BST_UNCHECKED },
            0,
        );
    }
}

fn get_combo_idx(ctrl: HWND) -> usize {
    if ctrl.is_null() {
        return 0;
    }
    // SAFETY: standard combobox selection query.
    let idx = unsafe { wm::SendMessageW(ctrl, CB_GETCURSEL, 0, 0) };
    if idx < 0 { 0 } else { idx as usize }
}

fn set_combo_idx(ctrl: HWND, idx: usize) {
    if ctrl.is_null() {
        return;
    }
    // SAFETY: standard combobox selection update.
    unsafe {
        wm::SendMessageW(ctrl, CB_SETCURSEL, idx, 0);
    }
}

fn refill_combo(ctrl: HWND, labels: &[&str], selected: usize) {
    if ctrl.is_null() {
        return;
    }
    // SAFETY: standard combobox reset, population, and selection restore.
    unsafe {
        wm::SendMessageW(ctrl, CB_RESETCONTENT, 0, 0);
        for &lbl in labels {
            let w = wide(lbl);
            wm::SendMessageW(ctrl, CB_ADDSTRING, 0, w.as_ptr() as LPARAM);
        }
        if !labels.is_empty() {
            wm::SendMessageW(ctrl, CB_SETCURSEL, selected.min(labels.len() - 1), 0);
        }
    }
}

fn msg_box(hwnd: HWND, title: &str, text: &str, flags: u32) -> i32 {
    let t = wide(title);
    let m = wide(text);
    // SAFETY: NUL-terminated UTF-16 strings for MessageBoxW.
    unsafe { wm::MessageBoxW(hwnd, m.as_ptr(), t.as_ptr(), flags) }
}

/// Shows a native popup menu anchored above the footer Preload button so the
/// user can choose between fast used-pipeline preload and full `--all` preload.
fn show_preload_menu(hwnd: HWND, lang: UiLanguage) -> Option<PreloadScope> {
    // SAFETY: creates a transient Win32 popup menu destroyed before returning.
    let menu = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        return None;
    }
    for (id, label) in preload_menu_items(lang) {
        let w = wide(label);
        // SAFETY: `menu` is a valid HMENU and `w` is NUL-terminated UTF-16.
        unsafe { AppendMenuW(menu, MF_STRING, id, w.as_ptr()) };
    }
    let btn = get_ctrl(hwnd, ID_BTN_PRELOAD);
    let anchor = if btn.is_null() { hwnd } else { btn };
    let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    // SAFETY: `anchor` is a live window handle and `rc` is a valid output RECT.
    let got_rect = unsafe { GetWindowRect(anchor, &mut rc) } != 0;
    let (x, y) = if got_rect { (rc.left, rc.top) } else { (0, 0) };
    // SAFETY: `menu` and `hwnd` are valid; TPM_RETURNCMD returns the chosen ID
    // synchronously without posting WM_COMMAND.
    let chosen = unsafe {
        TrackPopupMenuEx(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_NONOTIFY | TPM_RETURNCMD,
            x,
            y,
            hwnd,
            std::ptr::null(),
        )
    };
    // SAFETY: release our transient HMENU handle unconditionally.
    unsafe { DestroyMenu(menu) };
    preload_scope_from_menu_id(chosen)
}

fn browse_exe(hwnd: HWND, current: &str, lang: UiLanguage) -> Option<String> {
    let mut file_buf = vec![0u16; 1024];
    if !current.is_empty() {
        let w = wide(current);
        let n = w.len().min(file_buf.len() - 1);
        file_buf[..n].copy_from_slice(&w[..n]);
    }
    let filter_str = tr(
        lang,
        "可执行文件 (*.exe)\0*.exe\0所有文件 (*.*)\0*.*\0\0",
        "Executables (*.exe)\0*.exe\0All Files (*.*)\0*.*\0\0",
    );
    let filter: Vec<u16> = filter_str.encode_utf16().collect();
    let title = wide(tr(
        lang,
        "选择游戏可执行文件 (game_scarlett_master.exe)",
        "Select Title Executable (game_scarlett_master.exe)",
    ));
    let init_dir = Path::new(current)
        .parent()
        .filter(|p| p.is_dir())
        .map(|p| wide(&p.to_string_lossy()));
    let mut ofn = OpenFileNameW {
        struct_size: size_of::<OpenFileNameW>() as u32,
        hwnd_owner: hwnd,
        instance: std::ptr::null_mut(),
        filter: filter.as_ptr(),
        custom_filter: std::ptr::null_mut(),
        max_cust_filter: 0,
        filter_index: 1,
        file: file_buf.as_mut_ptr(),
        max_file: file_buf.len() as u32,
        file_title: std::ptr::null_mut(),
        max_file_title: 0,
        initial_dir: init_dir.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
        title: title.as_ptr(),
        flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        file_offset: 0,
        file_extension: 0,
        def_ext: std::ptr::null(),
        cust_data: 0,
        hook: std::ptr::null(),
        template_name: std::ptr::null(),
        pv_reserved: std::ptr::null_mut(),
        dw_reserved: 0,
        flags_ex: 0,
    };
    // SAFETY: all pointers inside `ofn` stay alive across the synchronous modal call.
    let ok = unsafe { GetOpenFileNameW(&mut ofn) != 0 };
    ok.then(|| from_wide(&file_buf))
}

fn browse_ini(hwnd: HWND, lang: UiLanguage) -> Option<String> {
    let mut file_buf = vec![0u16; 1024];
    let filter_str = tr(
        lang,
        "画质配置文件 (*.ini;*.log)\0*.ini;*.log\0所有文件 (*.*)\0*.*\0\0",
        "Graphics Settings (*.ini;*.log)\0*.ini;*.log\0All Files (*.*)\0*.*\0\0",
    );
    let filter: Vec<u16> = filter_str.encode_utf16().collect();
    let title = wide(tr(
        lang,
        "选择 Larp 或自定义 settings.ini / settings.log 导入",
        "Select Larp or Custom settings.ini / settings.log to Import",
    ));
    let mut ofn = OpenFileNameW {
        struct_size: size_of::<OpenFileNameW>() as u32,
        hwnd_owner: hwnd,
        instance: std::ptr::null_mut(),
        filter: filter.as_ptr(),
        custom_filter: std::ptr::null_mut(),
        max_cust_filter: 0,
        filter_index: 1,
        file: file_buf.as_mut_ptr(),
        max_file: file_buf.len() as u32,
        file_title: std::ptr::null_mut(),
        max_file_title: 0,
        initial_dir: std::ptr::null(),
        title: title.as_ptr(),
        flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        file_offset: 0,
        file_extension: 0,
        def_ext: std::ptr::null(),
        cust_data: 0,
        hook: std::ptr::null(),
        template_name: std::ptr::null(),
        pv_reserved: std::ptr::null_mut(),
        dw_reserved: 0,
        flags_ex: 0,
    };
    // SAFETY: all pointers inside `ofn` stay alive across the synchronous modal call.
    let ok = unsafe { GetOpenFileNameW(&mut ofn) != 0 };
    ok.then(|| from_wide(&file_buf))
}

/// Resolves `<data_dir>/<TitleId:08X>/settings.ini` matching `run.rs` exactly.
fn resolve_launcher_settings_ini_path(cfg: &LauncherConfig) -> Option<PathBuf> {
    let data_dir = cfg.effective_data_dir().ok()?;
    let exe = cfg.game_exe.trim();
    if !exe.is_empty()
        && let Some(title_dir) = Path::new(exe).parent()
        && let Ok(manifest) = std::fs::read_to_string(title_dir.join("MicrosoftGame.config"))
    {
        let title = victory_hle::runtime::Title::from_manifest(&manifest);
        if title.id != 0 {
            return Some(data_dir.join(format!("{:08X}", title.id)).join("settings.ini"));
        }
    }
    if let Ok(entries) = std::fs::read_dir(&data_dir) {
        let mut candidates: Vec<PathBuf> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                let name = e.file_name().into_string().ok()?;
                let is_hex8 = name.len() == 8 && name.bytes().all(|b| b.is_ascii_hexdigit());
                (is_hex8 && p.is_dir() && (p.join("settings.ini").is_file() || p.join("storage").is_dir()))
                    .then(|| p.join("settings.ini"))
            })
            .collect();
        candidates.sort();
        if let Some(found) = candidates.into_iter().next() {
            return Some(found);
        }
    }
    Some(data_dir.join("00000000").join("settings.ini"))
}

fn browse_folder(hwnd: HWND, title_str: &str) -> Option<String> {
    let mut display = vec![0u16; 260];
    let title = wide(title_str);
    let mut bi = BrowseInfoW {
        hwnd_owner: hwnd,
        pidl_root: std::ptr::null(),
        display_name: display.as_mut_ptr(),
        title: title.as_ptr(),
        flags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE,
        callback: std::ptr::null(),
        lparam: 0,
        image: 0,
    };
    // SAFETY: STA COM is initialized in `run()`; returned PIDL is freed with `CoTaskMemFree`.
    unsafe {
        let pidl = SHBrowseForFolderW(&mut bi);
        if pidl.is_null() {
            return None;
        }
        let mut path_buf = vec![0u16; 1024];
        let ok = SHGetPathFromIDListW(pidl, path_buf.as_mut_ptr()) != 0;
        CoTaskMemFree(pidl);
        ok.then(|| from_wide(&path_buf))
    }
}

fn create_child(
    parent: HWND,
    class: &str,
    text: &str,
    style: u32,
    ex_style: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: u16,
    font: HFONT,
    dpi: u32,
) -> HWND {
    let cls = wide(class);
    let txt = wide(text);
    // SAFETY: valid UTF-16 class/text and parent HWND.
    unsafe {
        let ctrl = wm::CreateWindowExW(
            ex_style,
            cls.as_ptr(),
            txt.as_ptr(),
            wm::WS_CHILD | wm::WS_VISIBLE | style,
            scale(x, dpi),
            scale(y, dpi),
            scale(w, dpi),
            scale(h, dpi),
            parent,
            id as usize as *mut c_void,
            GetModuleHandleW(std::ptr::null()),
            std::ptr::null(),
        );
        if !ctrl.is_null() && !font.is_null() {
            wm::SendMessageW(ctrl, wm::WM_SETFONT, font as WPARAM, 1);
        }
        ctrl
    }
}

fn hud_config_from_launcher(cfg: &LauncherConfig) -> HudConfig {
    HudConfig {
        enabled: cfg.hud.enabled,
        position: HudPosition::parse(&cfg.hud.position),
        cpu_mode: HudCpuMode::parse(&cfg.hud.cpu_mode),
        items: HudItems {
            fps: cfg.hud.show_fps,
            features: cfg.hud.show_features,
            resolution: cfg.hud.show_resolution,
            gpu: cfg.hud.show_gpu,
            memory: cfg.hud.show_memory,
            engine: cfg.hud.show_engine,
            cpu_cores: cfg.hud.show_cpu_cores,
        },
    }
}

impl LauncherState {
    fn apply_language(&mut self) {
        let _guard = SuppressGuard::enter();
        let h = self.hwnd;
        let lang = self.cfg.language;
        let en = lang.is_en();

        set_text(
            h,
            tr(
                lang,
                "VIctory Launcher — 原生启动器与性能 HUD 配置",
                "VIctory Launcher — Native Launcher & Performance HUD",
            ),
        );

        let tab_titles = if en {
            [
                "1. Paths & System",
                "2. Graphics / DLSS / FG / RT",
                "3. Performance HUD (Live)",
                "4. Advanced & Custom ENV",
                "5. Engine Hidden Graphics",
            ]
        } else {
            [
                "1. 游戏路径与目录",
                "2. 画质 / DLSS / 帧生成 / 光追",
                "3. 性能统计 HUD（实时预览）",
                "4. 高级配置与自定义 ENV",
                "5. 引擎隐藏画质 (INI)",
            ]
        };
        for (idx, title) in tab_titles.iter().enumerate() {
            let escaped = escape_amp(title);
            let mut w = wide(&escaped);
            let item = TcItemW {
                mask: TCIF_TEXT,
                state: 0,
                state_mask: 0,
                text: w.as_mut_ptr(),
                text_max: w.len() as i32,
                image: -1,
                lparam: 0,
            };
            // SAFETY: valid TCITEMW with live UTF-16 buffer for synchronous SendMessageW.
            unsafe {
                wm::SendMessageW(self.tab, TCM_SETITEMW, idx, (&raw const item) as LPARAM);
            }
        }

        for &(ctrl, zh_txt, en_txt) in &self.i18n_ctrls {
            let txt = escape_amp(if en { en_txt } else { zh_txt });
            set_text(ctrl, &txt);
        }

        if let Some((_, auto_lbl)) = self.adapters.first_mut() {
            *auto_lbl = tr(
                lang,
                "自动选择（主显示器 / 最大显存独显）",
                "Auto (Primary / Max-VRAM GPU)",
            )
            .to_owned();
        }

        fn pick_labels<T>(opts: &[(T, &'static str, &'static str)], en: bool) -> Vec<&'static str> {
            opts.iter().map(|(_, z, e)| if en { *e } else { *z }).collect()
        }

        let console_idx = CONSOLE_OPTS
            .iter()
            .position(|(v, _, _)| v.eq_ignore_ascii_case(&self.cfg.console))
            .unwrap_or(0);
        refill_combo(get_ctrl(h, ID_CONSOLE), &pick_labels(CONSOLE_OPTS, en), console_idx);

        let adapter_idx = self
            .adapters
            .iter()
            .position(|(v, _)| v == &self.cfg.adapter)
            .unwrap_or(0);
        let gpu_labels: Vec<&str> = self.adapters.iter().map(|(_, l)| l.as_str()).collect();
        refill_combo(get_ctrl(h, ID_ADAPTER), &gpu_labels, adapter_idx);

        let ctrl_idx = CONTROLS_OPTS
            .iter()
            .position(|(v, _, _)| v.eq_ignore_ascii_case(&self.cfg.controls))
            .unwrap_or(0);
        refill_combo(get_ctrl(h, ID_CONTROLS), &pick_labels(CONTROLS_OPTS, en), ctrl_idx);

        let res_idx = RES_OPTS
            .iter()
            .position(|(v, _, _)| v.eq_ignore_ascii_case(&self.cfg.res_preset))
            .unwrap_or(0);
        refill_combo(get_ctrl(h, ID_RES_PRESET), &pick_labels(RES_OPTS, en), res_idx);

        let fps_idx = FPS_OPTS
            .iter()
            .position(|(v, _, _)| *v == self.cfg.fps_cap)
            .unwrap_or(0);
        refill_combo(get_ctrl(h, ID_FPS_CAP), &pick_labels(FPS_OPTS, en), fps_idx);

        let dlss_idx = DLSS_OPTS
            .iter()
            .position(|(v, _, _)| v.eq_ignore_ascii_case(&self.cfg.dlss_mode))
            .unwrap_or(2);
        refill_combo(get_ctrl(h, ID_DLSS_MODE), &pick_labels(DLSS_OPTS, en), dlss_idx);

        let preset_idx = DLSS_PRESET_OPTS
            .iter()
            .position(|(v, _, _)| v.eq_ignore_ascii_case(&self.cfg.dlss_preset))
            .unwrap_or(0);
        refill_combo(get_ctrl(h, ID_DLSS_PRESET), &pick_labels(DLSS_PRESET_OPTS, en), preset_idx);

        let fg_idx = FG_MULT_OPTS
            .iter()
            .position(|(v, _, _)| *v == self.cfg.framegen_mult)
            .unwrap_or(0);
        refill_combo(get_ctrl(h, ID_FG_MULT), &pick_labels(FG_MULT_OPTS, en), fg_idx);

        let fg_type_idx = FG_TYPE_OPTS
            .iter()
            .position(|(v, _, _)| v.eq_ignore_ascii_case(&self.cfg.framegen_type))
            .unwrap_or(0);
        refill_combo(get_ctrl(h, ID_FG_TYPE), &pick_labels(FG_TYPE_OPTS, en), fg_type_idx);

        let rt_idx = RT_OPTS
            .iter()
            .position(|(v, _, _)| *v == self.cfg.rt_mode)
            .unwrap_or(0);
        refill_combo(get_ctrl(h, ID_RT_MODE), &pick_labels(RT_OPTS, en), rt_idx);

        let pos_idx = HUD_POS_OPTS
            .iter()
            .position(|(v, _, _)| v.eq_ignore_ascii_case(&self.cfg.hud.position))
            .unwrap_or(0);
        refill_combo(get_ctrl(h, ID_HUD_POS), &pick_labels(HUD_POS_OPTS, en), pos_idx);

        let cpu_idx = HUD_CPU_OPTS
            .iter()
            .position(|(v, _, _)| v.eq_ignore_ascii_case(&self.cfg.hud.cpu_mode))
            .unwrap_or(0);
        refill_combo(get_ctrl(h, ID_HUD_CPU_MODE), &pick_labels(HUD_CPU_OPTS, en), cpu_idx);

        let m_idx = RUN_MODE_OPTS
            .iter()
            .position(|(v, _, _)| *v == self.cfg.run_mode)
            .unwrap_or(0);
        refill_combo(get_ctrl(h, ID_RUN_MODE), &pick_labels(RUN_MODE_OPTS, en), m_idx);

        let gfx_p_idx = GFX_PRESET_OPTS
            .iter()
            .position(|(v, _, _)| v.eq_ignore_ascii_case(&self.cfg.gfx_preset))
            .unwrap_or(0);
        refill_combo(
            get_ctrl(h, ID_GFX_PRESET),
            &pick_labels(GFX_PRESET_OPTS, en),
            gfx_p_idx,
        );
        let cue = wide(if en {
            "Search name, key, or Larp alias..."
        } else {
            "输入中/英名、键名或 Larp 旧名筛选..."
        });
        let search_ctrl = get_ctrl(h, ID_GFX_SEARCH);
        if !search_ctrl.is_null() {
            // SAFETY: EM_SETCUEBANNER sets a ComCtl32 placeholder string on our EDIT control.
            unsafe {
                wm::SendMessageW(search_ctrl, EM_SETCUEBANNER, 1, cue.as_ptr() as LPARAM);
            }
        }
        self.refresh_gfx_browser(true);

        let lb = get_ctrl(h, ID_ENV_LIST);
        // SAFETY: querying current ListBox selection before refreshing localized tags.
        let sel = if lb.is_null() {
            -1
        } else {
            unsafe { wm::SendMessageW(lb, LB_GETCURSEL, 0, 0) }
        };
        self.refresh_env_listbox((sel >= 0).then_some(sel as usize));
        // SAFETY: repaint parent window to clear any text-length remnants on static labels.
        unsafe {
            InvalidateRect(h, std::ptr::null(), 1);
        }
    }

    fn sync_ui_from_cfg(&mut self) {
        let _guard = SuppressGuard::enter();
        let h = self.hwnd;

        // Page 0
        set_text(get_ctrl(h, ID_GAME_EXE), &self.cfg.game_exe);
        set_text(get_ctrl(h, ID_CACHE_DIR), &self.cfg.cache_dir);
        set_text(get_ctrl(h, ID_DATA_DIR), &self.cfg.data_dir);
        set_text(get_ctrl(h, ID_HOME_DIR), &self.cfg.home_dir);

        let console_idx = CONSOLE_OPTS
            .iter()
            .position(|(v, _, _)| v.eq_ignore_ascii_case(&self.cfg.console))
            .unwrap_or(0);
        set_combo_idx(get_ctrl(h, ID_CONSOLE), console_idx);

        let adapter_idx = self
            .adapters
            .iter()
            .position(|(v, _)| v == &self.cfg.adapter)
            .unwrap_or(0);
        set_combo_idx(get_ctrl(h, ID_ADAPTER), adapter_idx);

        set_checked(get_ctrl(h, ID_FULLSCREEN), self.cfg.fullscreen);
        set_checked(get_ctrl(h, ID_SKIP_INTRO), self.cfg.skip_intro);
        set_checked(get_ctrl(h, ID_ULTIMATE_EDITION), self.cfg.ultimate_edition);
        set_checked(get_ctrl(h, ID_VICE_CITY_PACK), self.cfg.vice_city_pack);
        let ctrl_idx = CONTROLS_OPTS
            .iter()
            .position(|(v, _, _)| v.eq_ignore_ascii_case(&self.cfg.controls))
            .unwrap_or(0);
        set_combo_idx(get_ctrl(h, ID_CONTROLS), ctrl_idx);
        set_checked(get_ctrl(h, ID_MNK), self.cfg.mnk);
        set_checked(get_ctrl(h, ID_IME_EN), self.cfg.ime_english);
        set_checked(get_ctrl(h, ID_MOUSE_CAP), self.cfg.mouse_capture);
        set_checked(get_ctrl(h, ID_SCRIPT_RUNTIME_ON), self.cfg.script_runtime.enabled);
        set_text(get_ctrl(h, ID_SCRIPT_RUNTIME_DIR), &self.cfg.script_runtime.dir);

        // Page 1
        let res_idx = RES_OPTS
            .iter()
            .position(|(v, _, _)| v.eq_ignore_ascii_case(&self.cfg.res_preset))
            .unwrap_or(0);
        set_combo_idx(get_ctrl(h, ID_RES_PRESET), res_idx);
        set_text(get_ctrl(h, ID_CUSTOM_W), &self.cfg.custom_width.to_string());
        set_text(get_ctrl(h, ID_CUSTOM_H), &self.cfg.custom_height.to_string());
        let fps_idx = FPS_OPTS
            .iter()
            .position(|(v, _, _)| *v == self.cfg.fps_cap)
            .unwrap_or(0);
        set_combo_idx(get_ctrl(h, ID_FPS_CAP), fps_idx);

        let dlss_idx = DLSS_OPTS
            .iter()
            .position(|(v, _, _)| v.eq_ignore_ascii_case(&self.cfg.dlss_mode))
            .unwrap_or(2);
        set_combo_idx(get_ctrl(h, ID_DLSS_MODE), dlss_idx);
        let preset_idx = DLSS_PRESET_OPTS
            .iter()
            .position(|(v, _, _)| v.eq_ignore_ascii_case(&self.cfg.dlss_preset))
            .unwrap_or(0);
        set_combo_idx(get_ctrl(h, ID_DLSS_PRESET), preset_idx);

        let fg_idx = FG_MULT_OPTS
            .iter()
            .position(|(v, _, _)| *v == self.cfg.framegen_mult)
            .unwrap_or(0);
        set_combo_idx(get_ctrl(h, ID_FG_MULT), fg_idx);
        let fg_type_idx = FG_TYPE_OPTS
            .iter()
            .position(|(v, _, _)| v.eq_ignore_ascii_case(&self.cfg.framegen_type))
            .unwrap_or(0);
        set_combo_idx(get_ctrl(h, ID_FG_TYPE), fg_type_idx);
        set_checked(get_ctrl(h, ID_MOVIE_GATE), self.cfg.movie_gate);
        set_checked(get_ctrl(h, ID_MFG_UNLOCK), self.cfg.mfg_unlocker);

        let rt_idx = RT_OPTS
            .iter()
            .position(|(v, _, _)| *v == self.cfg.rt_mode)
            .unwrap_or(0);
        set_combo_idx(get_ctrl(h, ID_RT_MODE), rt_idx);
        set_checked(get_ctrl(h, ID_RECORD_VIDEO), self.cfg.record_video);

        // Page 2: HUD
        set_checked(get_ctrl(h, ID_HUD_ENABLE), self.cfg.hud.enabled);
        let pos_idx = HUD_POS_OPTS
            .iter()
            .position(|(v, _, _)| v.eq_ignore_ascii_case(&self.cfg.hud.position))
            .unwrap_or(0);
        set_combo_idx(get_ctrl(h, ID_HUD_POS), pos_idx);
        let cpu_idx = HUD_CPU_OPTS
            .iter()
            .position(|(v, _, _)| v.eq_ignore_ascii_case(&self.cfg.hud.cpu_mode))
            .unwrap_or(0);
        set_combo_idx(get_ctrl(h, ID_HUD_CPU_MODE), cpu_idx);
        set_checked(get_ctrl(h, ID_HUD_FPS), self.cfg.hud.show_fps);
        set_checked(get_ctrl(h, ID_HUD_FEATURES), self.cfg.hud.show_features);
        set_checked(get_ctrl(h, ID_HUD_RES), self.cfg.hud.show_resolution);
        set_checked(get_ctrl(h, ID_HUD_GPU), self.cfg.hud.show_gpu);
        set_checked(get_ctrl(h, ID_HUD_MEM), self.cfg.hud.show_memory);
        set_checked(get_ctrl(h, ID_HUD_ENGINE), self.cfg.hud.show_engine);
        set_checked(get_ctrl(h, ID_HUD_CPU), self.cfg.hud.show_cpu_cores);

        // Page 3: Advanced Run Mode & Custom ENV
        let m_idx = RUN_MODE_OPTS
            .iter()
            .position(|(v, _, _)| *v == self.cfg.run_mode)
            .unwrap_or(0);
        set_combo_idx(get_ctrl(h, ID_RUN_MODE), m_idx);

        // Page 4: Hidden Engine Graphics Settings
        let gfx_p_idx = GFX_PRESET_OPTS
            .iter()
            .position(|(v, _, _)| v.eq_ignore_ascii_case(&self.cfg.gfx_preset))
            .unwrap_or(0);
        set_combo_idx(get_ctrl(h, ID_GFX_PRESET), gfx_p_idx);
        set_checked(get_ctrl(h, ID_GFX_LIVE_RESET), self.cfg.gfx_live_reset);
        self.reload_gfx_ini_from_disk();

        self.apply_language();
        drop(_guard);
        self.refresh_dynamic_views();
    }

    fn reload_gfx_ini_from_disk(&mut self) {
        self.gfx_ini_path = resolve_launcher_settings_ini_path(&self.cfg);
        self.gfx_ini = match self
            .gfx_ini_path
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
        {
            Some(text) => IniFile::parse(&text),
            None => IniFile::default_template(),
        };
    }

    fn refresh_gfx_filter_combo(&self) {
        let lang = self.cfg.language;
        let labels: Vec<String> = gfx_ui::FILTER_OPTIONS
            .iter()
            .map(|&f| gfx_ui::filter_option_label(f, &self.gfx_ini, lang))
            .collect();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let sel = gfx_ui::FILTER_OPTIONS
            .iter()
            .position(|&f| f == self.gfx_filter)
            .unwrap_or(0);
        refill_combo(get_ctrl(self.hwnd, ID_GFX_FILTER), &refs, sel);
    }

    fn refresh_gfx_browser(&mut self, preserve_scroll: bool) {
        let _guard = SuppressGuard::enter();
        self.refresh_gfx_filter_combo();
        let h = self.hwnd;
        let lang = self.cfg.language;
        let lb = get_ctrl(h, ID_GFX_LIST);
        let prev_top = if preserve_scroll && !lb.is_null() {
            // SAFETY: querying current top scroll index on live ListBox.
            unsafe { wm::SendMessageW(lb, LB_GETTOPINDEX, 0, 0) }
        } else {
            0
        };
        let prev_selected = self.gfx_selected_setting;

        self.gfx_filtered = gfx_ui::filter_indices(self.gfx_filter, &self.gfx_search, &self.gfx_ini);
        let selected_row = prev_selected
            .and_then(|s_idx| self.gfx_filtered.iter().position(|&i| i == s_idx))
            .or_else(|| (!self.gfx_filtered.is_empty()).then_some(0));
        self.gfx_selected_setting = selected_row.map(|row| self.gfx_filtered[row]);

        if !lb.is_null() {
            // SAFETY: repopulating our ListBox synchronously while events are suppressed.
            unsafe {
                wm::SendMessageW(lb, LB_RESETCONTENT, 0, 0);
                for &idx in &self.gfx_filtered {
                    let row_txt = gfx_ui::format_list_row(idx, &self.gfx_ini, lang);
                    let w = wide(&row_txt);
                    wm::SendMessageW(lb, LB_ADDSTRING, 0, w.as_ptr() as LPARAM);
                }
                if let Some(row) = selected_row {
                    wm::SendMessageW(lb, LB_SETCURSEL, row, 0);
                }
                if preserve_scroll && prev_top > 0 && (prev_top as usize) < self.gfx_filtered.len() {
                    wm::SendMessageW(lb, LB_SETTOPINDEX, prev_top as WPARAM, 0);
                }
            }
        }

        let count_msg = if lang.is_en() {
            format!("Showing {} / {}", self.gfx_filtered.len(), SETTINGS.len())
        } else {
            format!("显示 {} / {} 项", self.gfx_filtered.len(), SETTINGS.len())
        };
        set_text(get_ctrl(h, ID_GFX_FILTER_COUNT), &count_msg);
        self.refresh_gfx_inspector();
        self.refresh_gfx_status_label();
    }

    fn refresh_gfx_inspector(&self) {
        let h = self.hwnd;
        let lang = self.cfg.language;
        let has_sel = self.gfx_selected_setting.is_some();
        let has_filtered = !self.gfx_filtered.is_empty();
        // SAFETY: toggling enabled state on our live child controls.
        unsafe {
            for id in [ID_GFX_SEL_VALUE, ID_GFX_SEL_PREV, ID_GFX_SEL_NEXT, ID_GFX_SEL_RESET] {
                EnableWindow(get_ctrl(h, id), i32::from(has_sel));
            }
            for id in [
                ID_GFX_BATCH_PERF,
                ID_GFX_BATCH_HIGH,
                ID_GFX_BATCH_ULTRA,
                ID_GFX_BATCH_DEFAULT,
            ] {
                EnableWindow(get_ctrl(h, id), i32::from(has_filtered));
            }
        }
        let Some(idx) = self.gfx_selected_setting else {
            set_text(
                get_ctrl(h, ID_GFX_SEL_TITLE),
                tr(lang, "无匹配配置项", "No matching setting"),
            );
            set_text(get_ctrl(h, ID_GFX_SEL_META), "");
            set_text(get_ctrl(h, ID_GFX_SEL_TIMING), "");
            set_text(
                get_ctrl(h, ID_GFX_SEL_ABOUT),
                tr(
                    lang,
                    "请调整上方分类筛选或清空搜索关键词以浏览全部 88 项引擎隐藏画质。",
                    "Adjust the category filter or clear the search box to browse all 88 engine settings.",
                ),
            );
            refill_combo(get_ctrl(h, ID_GFX_SEL_VALUE), &[], 0);
            return;
        };
        let def = &SETTINGS[idx];
        set_text(get_ctrl(h, ID_GFX_SEL_TITLE), gfx_ui::setting_label(def, lang));
        set_text(get_ctrl(h, ID_GFX_SEL_META), &gfx_ui::format_meta_line(def));
        set_text(
            get_ctrl(h, ID_GFX_SEL_TIMING),
            &gfx_ui::format_timing_line(def, lang),
        );
        set_text(get_ctrl(h, ID_GFX_SEL_ABOUT), gfx_ui::setting_about(def, lang));
        let labels = gfx_ui::choice_labels(def, lang);
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let cur = gfx_ui::current_choice_index(def, &self.gfx_ini);
        refill_combo(get_ctrl(h, ID_GFX_SEL_VALUE), &refs, cur);
    }

    fn set_selected_gfx_choice(&mut self, new_choice: usize) {
        let Some(idx) = self.gfx_selected_setting else {
            return;
        };
        let def = &SETTINGS[idx];
        let val_txt = if new_choice == 0 {
            "default"
        } else {
            def.choices.get(new_choice - 1).map_or("default", |c| c.text)
        };
        self.gfx_ini.set(def.key, val_txt, def.section);
        if let Some(p) = self.gfx_ini_path.as_deref() {
            let _ = self.gfx_ini.save(p);
        }
        // If `ModifiedOnly` is active and the item was reset to `default`,
        // rebuild the filtered list cleanly; otherwise update the row in place
        // to keep exact scroll position and avoid flicker.
        if self.gfx_filter == GfxFilter::ModifiedOnly && val_txt == "default" {
            self.refresh_gfx_browser(true);
            return;
        }
        let _guard = SuppressGuard::enter();
        if let Some(row) = self.gfx_filtered.iter().position(|&i| i == idx) {
            let lb = get_ctrl(self.hwnd, ID_GFX_LIST);
            if !lb.is_null() {
                let row_txt = gfx_ui::format_list_row(idx, &self.gfx_ini, self.cfg.language);
                let w = wide(&row_txt);
                // SAFETY: replacing single row in-place while preserving scroll index & selection.
                unsafe {
                    let top = wm::SendMessageW(lb, LB_GETTOPINDEX, 0, 0);
                    wm::SendMessageW(lb, LB_DELETESTRING, row, 0);
                    wm::SendMessageW(lb, LB_INSERTSTRING, row, w.as_ptr() as LPARAM);
                    wm::SendMessageW(lb, LB_SETCURSEL, row, 0);
                    if top >= 0 {
                        wm::SendMessageW(lb, LB_SETTOPINDEX, top as WPARAM, 0);
                    }
                }
            }
        }
        self.refresh_gfx_filter_combo();
        self.refresh_gfx_inspector();
        self.refresh_gfx_status_label();
    }

    fn step_selected_gfx_choice(&mut self, delta: isize) {
        let Some(idx) = self.gfx_selected_setting else {
            return;
        };
        let def = &SETTINGS[idx];
        let total = def.choices.len() + 1; // 0 = default, 1..=choices.len()
        let cur = gfx_ui::current_choice_index(def, &self.gfx_ini) as isize;
        let next = (cur + delta).rem_euclid(total as isize) as usize;
        self.set_selected_gfx_choice(next);
    }

    fn refresh_gfx_status_label(&self) {
        let lang = self.cfg.language;
        let custom_count = self.gfx_ini.non_default_count();
        let path_disp = self
            .gfx_ini_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| tr(lang, "<未确定路径>", "<unresolved path>").to_owned());
        let preset_name = GfxPreset::parse(&self.cfg.gfx_preset)
            .unwrap_or(GfxPreset::Default)
            .as_str();
        let auto_budget = custom_count > 0 || matches!(preset_name, "high" | "ultra");
        let msg = if lang.is_en() {
            format!(
                "INI: {path_disp}  |  Customized: {custom_count}/{}  |  Auto Budget: {}",
                SETTINGS.len(),
                if auto_budget { "WC 3840MB + Pool 2048MB" } else { "Stock" }
            )
        } else {
            format!(
                "配置：{path_disp}  |  已自定义：{custom_count}/{} 项  |  自动扩容：{}",
                SETTINGS.len(),
                if auto_budget { "WC 3840MB + 池 2048MB" } else { "默认" }
            )
        };
        set_text(get_ctrl(self.hwnd, ID_GFX_STATUS), &msg);
    }

    fn read_cfg_from_ui(&mut self) {
        let h = self.hwnd;
        self.cfg.game_exe = get_text(get_ctrl(h, ID_GAME_EXE)).trim().to_owned();
        self.cfg.cache_dir = get_text(get_ctrl(h, ID_CACHE_DIR)).trim().to_owned();
        self.cfg.data_dir = get_text(get_ctrl(h, ID_DATA_DIR)).trim().to_owned();
        self.cfg.home_dir = get_text(get_ctrl(h, ID_HOME_DIR)).trim().to_owned();

        self.cfg.console = CONSOLE_OPTS[get_combo_idx(get_ctrl(h, ID_CONSOLE)).min(CONSOLE_OPTS.len() - 1)].0.to_owned();
        let a_idx = get_combo_idx(get_ctrl(h, ID_ADAPTER)).min(self.adapters.len().saturating_sub(1));
        self.cfg.adapter = self.adapters.get(a_idx).map(|(v, _)| v.clone()).unwrap_or_default();
        self.cfg.fullscreen = get_checked(get_ctrl(h, ID_FULLSCREEN));
        self.cfg.skip_intro = get_checked(get_ctrl(h, ID_SKIP_INTRO));
        self.cfg.ultimate_edition = get_checked(get_ctrl(h, ID_ULTIMATE_EDITION));
        self.cfg.vice_city_pack = get_checked(get_ctrl(h, ID_VICE_CITY_PACK));
        self.cfg.controls = CONTROLS_OPTS[get_combo_idx(get_ctrl(h, ID_CONTROLS)).min(CONTROLS_OPTS.len() - 1)].0.to_owned();
        self.cfg.mnk = get_checked(get_ctrl(h, ID_MNK));
        self.cfg.ime_english = get_checked(get_ctrl(h, ID_IME_EN));
        self.cfg.mouse_capture = get_checked(get_ctrl(h, ID_MOUSE_CAP));
        self.cfg.script_runtime.enabled = get_checked(get_ctrl(h, ID_SCRIPT_RUNTIME_ON));
        self.cfg.script_runtime.dir = get_text(get_ctrl(h, ID_SCRIPT_RUNTIME_DIR)).trim().to_owned();

        self.cfg.res_preset = RES_OPTS[get_combo_idx(get_ctrl(h, ID_RES_PRESET)).min(RES_OPTS.len() - 1)].0.to_owned();
        if let Ok(w) = get_text(get_ctrl(h, ID_CUSTOM_W)).trim().parse::<u32>() {
            self.cfg.custom_width = w;
        }
        if let Ok(ht) = get_text(get_ctrl(h, ID_CUSTOM_H)).trim().parse::<u32>() {
            self.cfg.custom_height = ht;
        }
        self.cfg.fps_cap = FPS_OPTS[get_combo_idx(get_ctrl(h, ID_FPS_CAP)).min(FPS_OPTS.len() - 1)].0;
        self.cfg.dlss_mode = DLSS_OPTS[get_combo_idx(get_ctrl(h, ID_DLSS_MODE)).min(DLSS_OPTS.len() - 1)].0.to_owned();
        self.cfg.dlss_preset = DLSS_PRESET_OPTS[get_combo_idx(get_ctrl(h, ID_DLSS_PRESET)).min(DLSS_PRESET_OPTS.len() - 1)].0.to_owned();
        self.cfg.framegen_mult = FG_MULT_OPTS[get_combo_idx(get_ctrl(h, ID_FG_MULT)).min(FG_MULT_OPTS.len() - 1)].0;
        self.cfg.framegen_type = FG_TYPE_OPTS[get_combo_idx(get_ctrl(h, ID_FG_TYPE)).min(FG_TYPE_OPTS.len() - 1)].0.to_owned();
        self.cfg.movie_gate = get_checked(get_ctrl(h, ID_MOVIE_GATE));
        self.cfg.mfg_unlocker = get_checked(get_ctrl(h, ID_MFG_UNLOCK));
        self.cfg.rt_mode = RT_OPTS[get_combo_idx(get_ctrl(h, ID_RT_MODE)).min(RT_OPTS.len() - 1)].0;
        self.cfg.record_video = get_checked(get_ctrl(h, ID_RECORD_VIDEO));

        self.cfg.hud.enabled = get_checked(get_ctrl(h, ID_HUD_ENABLE));
        self.cfg.hud.position = HUD_POS_OPTS[get_combo_idx(get_ctrl(h, ID_HUD_POS)).min(HUD_POS_OPTS.len() - 1)].0.to_owned();
        self.cfg.hud.cpu_mode = HUD_CPU_OPTS[get_combo_idx(get_ctrl(h, ID_HUD_CPU_MODE)).min(HUD_CPU_OPTS.len() - 1)].0.to_owned();
        self.cfg.hud.show_fps = get_checked(get_ctrl(h, ID_HUD_FPS));
        self.cfg.hud.show_features = get_checked(get_ctrl(h, ID_HUD_FEATURES));
        self.cfg.hud.show_resolution = get_checked(get_ctrl(h, ID_HUD_RES));
        self.cfg.hud.show_gpu = get_checked(get_ctrl(h, ID_HUD_GPU));
        self.cfg.hud.show_memory = get_checked(get_ctrl(h, ID_HUD_MEM));
        self.cfg.hud.show_engine = get_checked(get_ctrl(h, ID_HUD_ENGINE));
        self.cfg.hud.show_cpu_cores = get_checked(get_ctrl(h, ID_HUD_CPU));

        self.cfg.run_mode = RUN_MODE_OPTS[get_combo_idx(get_ctrl(h, ID_RUN_MODE)).min(RUN_MODE_OPTS.len() - 1)].0;
        self.cfg.gfx_preset = GFX_PRESET_OPTS[get_combo_idx(get_ctrl(h, ID_GFX_PRESET)).min(GFX_PRESET_OPTS.len() - 1)]
            .0
            .to_owned();
        self.cfg.gfx_live_reset = get_checked(get_ctrl(h, ID_GFX_LIVE_RESET));
    }

    fn refresh_env_listbox(&self, select: Option<usize>) {
        let lb = get_ctrl(self.hwnd, ID_ENV_LIST);
        if lb.is_null() {
            return;
        }
        let lang = self.cfg.language;
        // SAFETY: standard ListBox reset and population.
        unsafe {
            wm::SendMessageW(lb, LB_RESETCONTENT, 0, 0);
            for item in &self.cfg.custom_env {
                let tag = if item.enabled {
                    tr(lang, "[启用]", "[ON]")
                } else {
                    tr(lang, "[停用]", "[OFF]")
                };
                let line = format!("{tag}  {} = {}", item.key, item.value);
                let w = wide(&line);
                wm::SendMessageW(lb, LB_ADDSTRING, 0, w.as_ptr() as LPARAM);
            }
            if let Some(idx) = select
                && idx < self.cfg.custom_env.len()
            {
                wm::SendMessageW(lb, LB_SETCURSEL, idx, 0);
            }
        }
    }

    fn refresh_dynamic_views(&mut self) {
        let _guard = SuppressGuard::enter();
        let h = self.hwnd;
        let lang = self.cfg.language;
        let en = lang.is_en();
        let is_custom = self.cfg.res_preset.eq_ignore_ascii_case("custom");
        // SAFETY: toggling enabled state on valid child edit controls.
        unsafe {
            EnableWindow(get_ctrl(h, ID_CUSTOM_W), i32::from(is_custom));
            EnableWindow(get_ctrl(h, ID_CUSTOM_H), i32::from(is_custom));
            let hud_on = i32::from(self.cfg.hud.enabled);
            for id in [
                ID_HUD_POS,
                ID_HUD_CPU_MODE,
                ID_HUD_FPS,
                ID_HUD_FEATURES,
                ID_HUD_RES,
                ID_HUD_GPU,
                ID_HUD_MEM,
                ID_HUD_ENGINE,
                ID_HUD_CPU,
            ] {
                EnableWindow(get_ctrl(h, id), hud_on);
            }
        }

        // Update render resolution label
        let (ow, oh, rw, rh, ratio) = self.cfg.compute_resolutions();
        let (eff_dlss, auto_dlss_for_fg) = self.cfg.effective_dlss_mode();
        let res_msg = if rw == ow && rh == oh {
            if auto_dlss_for_fg {
                if en {
                    format!("Internal render resolution: {ow} × {oh} (Native 100%, FG auto-enables DLAA)")
                } else {
                    format!("预计内部渲染分辨率：{ow} × {oh}（原生 100%，帧生成自动启用 DLAA）")
                }
            } else if en {
                format!("Internal render resolution: {ow} × {oh} (Native 100%)")
            } else {
                format!("预计内部渲染分辨率：{ow} × {oh}（原生 100%）")
            }
        } else if auto_dlss_for_fg {
            if en {
                format!(
                    "Internal render: {rw} × {rh} ({:.1}% → {ow} × {oh}, FG auto-enables DLSS {})",
                    ratio * 100.0,
                    eff_dlss.to_ascii_uppercase()
                )
            } else {
                format!(
                    "预计内部渲染分辨率：{rw} × {rh}（{:.1}% → 输出 {ow} × {oh}，帧生成自动启用 DLSS {}）",
                    ratio * 100.0,
                    eff_dlss.to_ascii_uppercase()
                )
            }
        } else if en {
            format!("Internal render: {rw} × {rh} ({:.1}% → Output {ow} × {oh})", ratio * 100.0)
        } else {
            format!("预计内部渲染分辨率：{rw} × {rh}（{:.1}% → 输出 {ow} × {oh}）", ratio * 100.0)
        };
        set_text(get_ctrl(h, ID_RENDER_RES_LABEL), &res_msg);

        // Update top component status bar + summary
        let home_opt = self.cfg.effective_home_dir().ok();
        let sl = crate::play::streamline_dir(&self.program_dir, home_opt.as_deref());
        let ffx = crate::play::fidelityfx_dir(&self.program_dir, home_opt.as_deref());
        let d3d = crate::play::d3d12_dir()
            .ok()
            .is_some_and(|d| d.join("D3D12Core.dll").is_file());
        let cache_mb = self
            .cfg
            .effective_cache_dir()
            .map(|d| crate::play::shader_cache_bytes(&d) as f64 / (1024.0 * 1024.0))
            .unwrap_or(0.0);
        let gpu_short = self
            .adapters
            .get(1)
            .map(|(_, disp)| disp.as_str())
            .unwrap_or(tr(lang, "未检测到独显", "No dGPU detected"));
        let status_txt = if en {
            format!(
                "GPU: {gpu_short}  |  DLSS: {}  |  FSR3: {}  |  D3D12: {}  |  Cache: {cache_mb:.0} MB",
                if sl.is_some() { "Ready" } else { "Missing" },
                if ffx.is_some() { "Ready" } else { "Missing" },
                if d3d { "Agility" } else { "System" },
            )
        } else {
            format!(
                "显卡：{gpu_short}  |  DLSS: {}  |  FSR3: {}  |  D3D12: {}  |  着色器缓存：{cache_mb:.0} MB",
                if sl.is_some() { "已就绪" } else { "未下载" },
                if ffx.is_some() { "已就绪" } else { "未下载" },
                if d3d { "Agility" } else { "系统默认" },
            )
        };
        set_text(self.status_label, &status_txt);

        let rt_s = match self.cfg.rt_mode {
            RtMode::HwRt => "HWRT",
            RtMode::SwRt => "SW RT",
            RtMode::Off => tr(lang, "RT 关", "RT Off"),
        };
        let dlss_s = if eff_dlss == "off" {
            tr(lang, "原生", "Native").to_owned()
        } else if auto_dlss_for_fg {
            if en {
                format!("DLSS {}(Auto)", eff_dlss.to_ascii_uppercase())
            } else {
                format!("DLSS {}(自动)", eff_dlss.to_ascii_uppercase())
            }
        } else {
            format!("DLSS {}", eff_dlss.to_ascii_uppercase())
        };
        let fg_s = if self.cfg.framegen_mult >= 2 {
            format!("FG {}×", self.cfg.framegen_mult)
        } else {
            tr(lang, "FG 关", "FG Off").to_owned()
        };
        let hud_s = if self.cfg.hud.enabled {
            tr(lang, "HUD 开", "HUD On")
        } else {
            tr(lang, "HUD 关", "HUD Off")
        };
        let rec_s = if self.cfg.record_video {
            tr(lang, " · GPU录屏开", " · REC On")
        } else {
            ""
        };
        let summary = format!(
            "{} · {ow}×{oh} · {dlss_s} · {fg_s} · {rt_s} · {hud_s}{rec_s}",
            if self.cfg.is_series_s() { "Series S" } else { "Series X" }
        );
        set_text(self.summary_label, &summary);

        // Update live effective ENV preview box
        let env = self.cfg.build_launch_env(sl.as_deref(), ffx.as_deref(), None);
        let mut lines = Vec::with_capacity(env.len() + 2);
        let target_disp = if self.cfg.game_exe.is_empty() {
            tr(lang, "<未选择游戏 exe>", "<No title executable selected>")
        } else {
            &self.cfg.game_exe
        };
        let console_flag = if self.cfg.is_series_s() { "series-s" } else { "series-x" };
        if en {
            lines.push(format!(
                "# Effective Launch ENV ({} vars)  Target: {target_disp}  [--console {console_flag}]",
                env.len()
            ));
        } else {
            lines.push(format!(
                "# 生效环境变量预览（共 {} 项）  目标：{target_disp}  [--console {console_flag}]",
                env.len()
            ));
        }
        for (k, v) in &env {
            lines.push(format!("{k}={v}"));
        }
        set_text(get_ctrl(h, ID_ENV_PREVIEW), &lines.join("\r\n"));
        self.refresh_gfx_status_label();

        // Update live 1:1 HUD WYSIWYG preview image
        let hud_cfg = hud_config_from_launcher(&self.cfg);
        let snap = hud::preview_snapshot(
            [ow, oh],
            &eff_dlss,
            &self.cfg.dlss_preset,
            self.cfg.framegen_mult,
            &self.cfg.framegen_type,
            self.cfg.rt_mode.as_str(),
            self.logical_cores,
        );
        let (pw, ph, bgra) = hud::render_preview_bgra(&hud_cfg, &snap);
        let pos_lbl = HUD_POS_OPTS
            .iter()
            .find(|(k, _, _)| k.eq_ignore_ascii_case(&self.cfg.hud.position))
            .map_or(tr(lang, "左上角", "Top-Left"), |(_, z, e)| if en { *e } else { *z });
        let caption = if en {
            format!(
                "Preview · {pos_lbl} · {}c ({})",
                self.logical_cores,
                if hud_cfg.cpu_mode == HudCpuMode::PhysicalGrid { "Physical" } else { "Logical" }
            )
        } else {
            format!(
                "1:1 实时预览 · 位置：{pos_lbl} · {}核{}",
                self.logical_cores,
                if hud_cfg.cpu_mode == HudCpuMode::PhysicalGrid { "（物理核）" } else { "（逻辑核）" }
            )
        };
        let next_preview = PreviewState {
            enabled: hud_cfg.enabled,
            position: hud_cfg.position,
            width: pw,
            height: ph,
            bgra,
            caption,
            disabled_msg: tr(
                lang,
                "性能统计 HUD 已关闭（纯净游戏画面）",
                "Performance HUD Disabled (Clean Viewport)",
            ),
            tag_msg: tr(
                lang,
                "方案 A · 游戏内像素 1:1 渲染",
                "Scheme A · 1:1 Pixels",
            ),
        };
        PREVIEW.with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut() {
                *slot = next_preview;
            }
        });
        if !self.preview_hwnd.is_null() {
            // SAFETY: requesting repaint on our live preview child window.
            unsafe {
                InvalidateRect(self.preview_hwnd, std::ptr::null(), 0);
            }
        }
    }

    fn show_page(&mut self, page: usize) {
        let _guard = SuppressGuard::enter();
        self.current_page = page.min(self.pages.len() - 1);
        for (idx, ctrls) in self.pages.iter().enumerate() {
            let cmd = if idx == self.current_page { wm::SW_SHOW } else { wm::SW_HIDE };
            for &c in ctrls {
                // SAFETY: valid child control HWNDs owned by our window.
                unsafe {
                    wm::ShowWindow(c, cmd);
                }
            }
        }
        if self.current_page == 2 && !self.preview_hwnd.is_null() {
            // SAFETY: repaint preview when switching to the HUD tab.
            unsafe {
                InvalidateRect(self.preview_hwnd, std::ptr::null(), 0);
            }
        }
        if self.current_page == 4 {
            self.reload_gfx_ini_from_disk();
            self.refresh_gfx_browser(true);
        }
    }
}

fn spawn_victory_tool(hwnd: HWND, args: &[&str], extra_env: &[(&str, String)], label: &str, lang: UiLanguage) {
    let Ok(program) = std::env::current_exe() else {
        msg_box(
            hwnd,
            tr(lang, "错误", "Error"),
            tr(lang, "无法定位当前 victory.exe 路径", "Could not locate current victory.exe path"),
            wm::MB_OK | wm::MB_ICONERROR,
        );
        return;
    };
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.creation_flags(CREATE_NEW_CONSOLE);
    if let Err(e) = cmd.spawn() {
        let body = if lang.is_en() {
            format!("Failed to run {label}: {e}")
        } else {
            format!("无法运行 {label}：{e}")
        };
        msg_box(
            hwnd,
            tr(lang, "启动工具失败", "Tool Launch Failed"),
            &body,
            wm::MB_OK | wm::MB_ICONERROR,
        );
    }
}

fn launch_game_detached(hwnd: HWND, config_path: &Path, program_dir: &Path, cfg: &LauncherConfig) {
    let lang = cfg.language;
    let exe = match cfg.validate_for_launch() {
        Ok(p) => p,
        Err(e) => {
            msg_box(hwnd, tr(lang, "无法启动游戏", "Cannot Launch Title"), &format!("{e:#}"), wm::MB_OK | wm::MB_ICONWARNING);
            return;
        }
    };
    if let Err(e) = cfg.save(config_path) {
        msg_box(hwnd, tr(lang, "保存配置失败", "Save Config Failed"), &format!("{e:#}"), wm::MB_OK | wm::MB_ICONERROR);
        return;
    }
    let Ok(program) = std::env::current_exe() else {
        msg_box(
            hwnd,
            tr(lang, "启动失败", "Launch Failed"),
            tr(lang, "无法获取 victory.exe 路径", "Could not resolve victory.exe path"),
            wm::MB_OK | wm::MB_ICONERROR,
        );
        return;
    };
    let home_dir = match cfg.effective_home_dir() {
        Ok(h) => h,
        Err(e) => {
            msg_box(hwnd, tr(lang, "目录错误", "Directory Error"), &format!("{e:#}"), wm::MB_OK | wm::MB_ICONERROR);
            return;
        }
    };
    let sl = crate::play::streamline_dir(program_dir, Some(&home_dir));
    let ffx = crate::play::fidelityfx_dir(program_dir, Some(&home_dir));
    let bindings = cfg
        .mnk
        .then(|| crate::play::ensure_mnk_bindings(&home_dir))
        .flatten();
    let mut env = cfg.build_launch_env(sl.as_deref(), ffx.as_deref(), bindings.as_deref());
    env.insert(
        "VICTORY_LIVE_CONFIG".to_owned(),
        config_path.to_string_lossy().into_owned(),
    );

    if let Ok(log) = crate::play::log_file(&home_dir.join("logs")) {
        let line: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let console = if cfg.is_series_s() { "series-s" } else { "series-x" };
        let _ = std::fs::write(
            &log,
            format!("# console={console} launcher=gui switches: {}\n", line.join(" ")),
        );
        env.insert("VICTORY_LOG_FILE".to_owned(), log.to_string_lossy().into_owned());
    }

    let console_arg = if cfg.is_series_s() { "series-s" } else { "series-x" };
    let mut cmd = std::process::Command::new(&program);
    cmd.arg("run")
        .arg(&exe)
        .arg("--console")
        .arg(console_arg)
        .arg("--execute");
    let title_args = cfg.title_args();
    if !title_args.is_empty() {
        cmd.arg("--").args(&title_args);
    }
    // Strip any inherited stale VICTORY_* keys before injecting exact GUI config.
    for (k, _) in std::env::vars_os() {
        if let Some(name) = k.to_str()
            && name.len() >= 8
            && name[..8].eq_ignore_ascii_case("VICTORY_")
        {
            cmd.env_remove(&k);
        }
    }
    for (k, v) in &env {
        cmd.env(k, v);
    }
    cmd.creation_flags(CREATE_NEW_CONSOLE);
    match cmd.spawn() {
        Ok(child) => {
            // Grant the spawned game process foreground activation rights before
            // minimising the launcher: NVIDIA DLSS-G suppresses generated frames
            // (1x) whenever the game window does not hold foreground focus.
            // SAFETY: valid child PID and live top-level launcher window handle.
            unsafe {
                AllowSetForegroundWindow(child.id());
                wm::ShowWindow(hwnd, wm::SW_MINIMIZE);
            }
        }
        Err(e) => {
            let body = if lang.is_en() {
                format!("Failed to spawn victory.exe run: {e}")
            } else {
                format!("拉起 victory.exe run 失败：{e}")
            };
            msg_box(
                hwnd,
                tr(lang, "启动游戏进程失败", "Process Launch Failed"),
                &body,
                wm::MB_OK | wm::MB_ICONERROR,
            );
        }
    }
}

/// Custom window procedure for the live Scheme A HUD WYSIWYG preview pane.
unsafe extern "system" fn preview_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == wm::WM_ERASEBKGND {
        return 1;
    }
    if msg == wm::WM_PAINT {
        // SAFETY: `PaintStruct` is a plain Win32 POD struct filled by `BeginPaint`.
        let mut ps: PaintStruct = unsafe { std::mem::zeroed() };
        // SAFETY: paired BeginPaint/EndPaint inside WM_PAINT.
        let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
        let mut rc = RECT::default();
        // SAFETY: querying client rectangle of our own window.
        unsafe { GetClientRect(hwnd, &mut rc) };
        let cw = (rc.right - rc.left).max(1);
        let ch = (rc.bottom - rc.top).max(1);

        // Double-buffer into compatible memory DC for flicker-free live repaint.
        // SAFETY: GDI memory DC & bitmap created and released within this paint block.
        unsafe {
            let mem_dc = CreateCompatibleDC(hdc);
            let bmp = CreateCompatibleBitmap(hdc, cw, ch);
            let old_bmp = SelectObject(mem_dc, bmp as HGDIOBJ);

            // Night-sky dark viewport background with subtle horizon band
            let br_sky = CreateSolidBrush(rgb(13, 19, 34));
            let br_mid = CreateSolidBrush(rgb(20, 30, 48));
            let br_ground = CreateSolidBrush(rgb(12, 18, 28));
            let br_border = CreateSolidBrush(rgb(64, 78, 102));

            let r_top = RECT { left: 0, top: 0, right: cw, bottom: ch * 55 / 100 };
            let r_mid = RECT { left: 0, top: r_top.bottom, right: cw, bottom: ch * 72 / 100 };
            let r_bot = RECT { left: 0, top: r_mid.bottom, right: cw, bottom: ch };
            FillRect(mem_dc, &r_top, br_sky);
            FillRect(mem_dc, &r_mid, br_mid);
            FillRect(mem_dc, &r_bot, br_ground);

            let dpi = UI_DPI.with(Cell::get).max(96);
            let font_ui = UI_FONT.with(Cell::get);
            PREVIEW.with(|cell| {
                let Ok(preview) = cell.try_borrow() else { return };
                let old_font = if !font_ui.is_null() {
                    SelectObject(mem_dc, font_ui as HGDIOBJ)
                } else {
                    std::ptr::null_mut()
                };
                SetBkMode(mem_dc, TRANSPARENT);

                if !preview.enabled {
                    SetTextColor(mem_dc, rgb(148, 163, 184));
                    let msg_w = wide(preview.disabled_msg);
                    let mut tr = RECT { left: 0, top: 0, right: cw, bottom: ch };
                    DrawTextW(mem_dc, msg_w.as_ptr(), -1, &mut tr, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                } else if !preview.bgra.is_empty() && preview.width > 0 && preview.height > 0 {
                    let margin = scale(12, dpi);
                    let footer_h = scale(26, dpi);
                    let avail_w = (cw - 2 * margin).max(32);
                    let avail_h = (ch - 2 * margin - footer_h).max(32);
                    let src_w = preview.width as i32;
                    let src_h = preview.height as i32;

                    // Keep crisp integer/proportional fit inside the preview viewport.
                    let fit_w = (avail_w as f64) / (src_w as f64);
                    let fit_h = (avail_h as f64) / (src_h as f64);
                    let factor = fit_w.min(fit_h).min(1.35);
                    let dst_w = ((src_w as f64) * factor).round().max(1.0) as i32;
                    let dst_h = ((src_h as f64) * factor).round().max(1.0) as i32;

                    let (dx, dy) = match preview.position {
                        HudPosition::TopLeft => (margin, margin),
                        HudPosition::TopRight => ((cw - margin - dst_w).max(margin), margin),
                        HudPosition::BottomLeft => (margin, (ch - footer_h - margin - dst_h).max(margin)),
                        HudPosition::BottomRight => (
                            (cw - margin - dst_w).max(margin),
                            (ch - footer_h - margin - dst_h).max(margin),
                        ),
                    };

                    let bmi = BitmapInfoHeader {
                        size: size_of::<BitmapInfoHeader>() as u32,
                        width: src_w,
                        height: -src_h, // top-down BGRA
                        planes: 1,
                        bit_count: 32,
                        compression: 0,
                        size_image: 0,
                        x_pels_per_meter: 0,
                        y_pels_per_meter: 0,
                        clr_used: 0,
                        clr_important: 0,
                    };
                    SetStretchBltMode(mem_dc, COLORONCOLOR);
                    StretchDIBits(
                        mem_dc,
                        dx,
                        dy,
                        dst_w,
                        dst_h,
                        0,
                        0,
                        src_w,
                        src_h,
                        preview.bgra.as_ptr().cast(),
                        &bmi,
                        DIB_RGB_COLORS,
                        SRCCOPY,
                    );
                }

                // Bottom caption strip inside the preview viewport
                let br_cap = CreateSolidBrush(rgb(9, 13, 22));
                let cap_h = scale(24, dpi);
                let mut cap_rc = RECT { left: 1, top: ch - cap_h - 1, right: cw - 1, bottom: ch - 1 };
                FillRect(mem_dc, &cap_rc, br_cap);
                SetTextColor(mem_dc, rgb(160, 174, 196));
                cap_rc.left += scale(8, dpi);
                cap_rc.right -= scale(8, dpi);
                let cap_w = wide(&preview.caption);
                DrawTextW(mem_dc, cap_w.as_ptr(), -1, &mut cap_rc, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
                let tag_w = wide(preview.tag_msg);
                DrawTextW(mem_dc, tag_w.as_ptr(), -1, &mut cap_rc, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
                DeleteObject(br_cap as HGDIOBJ);
                if !old_font.is_null() {
                    SelectObject(mem_dc, old_font);
                }
            });

            FrameRect(mem_dc, &rc, br_border);
            BitBlt(hdc, 0, 0, cw, ch, mem_dc, 0, 0, SRCCOPY);

            DeleteObject(br_sky as HGDIOBJ);
            DeleteObject(br_mid as HGDIOBJ);
            DeleteObject(br_ground as HGDIOBJ);
            DeleteObject(br_border as HGDIOBJ);
            SelectObject(mem_dc, old_bmp);
            DeleteObject(bmp as HGDIOBJ);
            DeleteDC(mem_dc);
            EndPaint(hwnd, &ps);
        }
        return 0;
    }
    // SAFETY: default processing for all other messages.
    unsafe { wm::DefWindowProcW(hwnd, msg, wparam, lparam) }
}

unsafe extern "system" fn main_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        wm::WM_CTLCOLORSTATIC => {
            let hdc = wparam as HDC;
            // SAFETY: setting background colour for static labels/checkboxes cleanly.
            unsafe {
                SetBkMode(hdc, TRANSPARENT);
                SetBkColor(hdc, rgb(245, 247, 250));
            }
            let br = BG_BRUSH.with(Cell::get);
            if !br.is_null() {
                return br as LRESULT;
            }
        }
        wm::WM_NOTIFY => {
            if lparam != 0 {
                // SAFETY: `lparam` points to `NMHDR` in WM_NOTIFY.
                let hdr = unsafe { &*(lparam as *const NmHdr) };
                if hdr.id_from == usize::from(ID_TAB) && hdr.code == TCN_SELCHANGE {
                    STATE.with(|cell| {
                        if let Ok(mut guard) = cell.try_borrow_mut()
                            && let Some(st) = guard.as_mut()
                        {
                            // SAFETY: querying current tab index on our live tab control.
                            let sel = unsafe { wm::SendMessageW(st.tab, TCM_GETCURSEL, 0, 0) };
                            if sel >= 0 {
                                st.show_page(sel as usize);
                            }
                        }
                    });
                }
            }
        }
        wm::WM_COMMAND => {
            let id = (wparam & 0xFFFF) as u16;
            let code = ((wparam >> 16) & 0xFFFF) as u16;
            handle_command(id, code);
            return 0;
        }
        wm::WM_CLOSE => {
            // SAFETY: closing our main launcher window ends the message loop cleanly.
            unsafe {
                wm::DestroyWindow(hwnd);
            }
            return 0;
        }
        wm::WM_DESTROY => {
            BG_BRUSH.with(|c| c.set(std::ptr::null_mut()));
            UI_FONT.with(|c| c.set(std::ptr::null_mut()));
            STATE.with(|cell| {
                if let Ok(mut guard) = cell.try_borrow_mut()
                    && let Some(st) = guard.take()
                {
                    // SAFETY: deleting GDI fonts and brushes owned exclusively by `st`.
                    unsafe {
                        DeleteObject(st.font_ui as HGDIOBJ);
                        DeleteObject(st.font_bold as HGDIOBJ);
                        DeleteObject(st.font_mono as HGDIOBJ);
                        DeleteObject(st.brush_bg as HGDIOBJ);
                        DeleteObject(st.brush_card as HGDIOBJ);
                    }
                }
            });
            // SAFETY: signal message loop termination.
            unsafe {
                wm::PostQuitMessage(0);
            }
            return 0;
        }
        _ => {}
    }
    // SAFETY: standard fallback window procedure.
    unsafe { wm::DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn with_state<R>(f: impl FnOnce(&mut LauncherState) -> R) -> Option<R> {
    STATE.with(|cell| {
        let mut borrow = cell.try_borrow_mut().ok()?;
        let st = borrow.as_mut()?;
        Some(f(st))
    })
}

fn handle_command(id: u16, code: u16) {
    if SUPPRESS_EVENTS.with(Cell::get) {
        return;
    }

    // Modal dialogs and external spawns MUST run outside any `STATE` borrow so
    // Windows' nested modal message loop can repaint and process messages safely.
    match id {
        ID_BTN_LANG if code == BN_CLICKED => {
            let _ = with_state(|st| {
                st.read_cfg_from_ui();
                st.cfg.language = st.cfg.language.toggle();
                st.apply_language();
                st.refresh_dynamic_views();
                let _ = st.cfg.save(&st.config_path);
            });
            return;
        }
        ID_BROWSE_EXE if code == BN_CLICKED => {
            let Some((hwnd, current, lang)) =
                with_state(|st| (st.hwnd, st.cfg.game_exe.clone(), st.cfg.language))
            else {
                return;
            };
            if let Some(p) = browse_exe(hwnd, &current, lang) {
                let _ = with_state(|st| {
                    st.cfg.game_exe = p;
                    {
                        let _g = SuppressGuard::enter();
                        set_text(get_ctrl(st.hwnd, ID_GAME_EXE), &st.cfg.game_exe);
                    }
                    st.reload_gfx_ini_from_disk();
                    st.refresh_gfx_browser(false);
                    st.refresh_dynamic_views();
                });
            }
            return;
        }
        ID_BROWSE_CACHE if code == BN_CLICKED => {
            let Some((hwnd, lang)) = with_state(|st| (st.hwnd, st.cfg.language)) else { return };
            if let Some(p) = browse_folder(
                hwnd,
                tr(lang, "选择着色器与管线缓存目录 (Cache)", "Select Shader & Pipeline Cache Directory"),
            ) {
                let _ = with_state(|st| {
                    st.cfg.cache_dir = p;
                    {
                        let _g = SuppressGuard::enter();
                        set_text(get_ctrl(st.hwnd, ID_CACHE_DIR), &st.cfg.cache_dir);
                    }
                    st.refresh_dynamic_views();
                });
            }
            return;
        }
        ID_BROWSE_DATA if code == BN_CLICKED => {
            let Some((hwnd, lang)) = with_state(|st| (st.hwnd, st.cfg.language)) else { return };
            if let Some(p) = browse_folder(
                hwnd,
                tr(lang, "选择游戏数据与存档目录 (Data)", "Select Title Save & Data Directory"),
            ) {
                let _ = with_state(|st| {
                    st.cfg.data_dir = p;
                    {
                        let _g = SuppressGuard::enter();
                        set_text(get_ctrl(st.hwnd, ID_DATA_DIR), &st.cfg.data_dir);
                    }
                    st.reload_gfx_ini_from_disk();
                    st.refresh_gfx_browser(false);
                    st.refresh_dynamic_views();
                });
            }
            return;
        }
        ID_BROWSE_HOME if code == BN_CLICKED => {
            let Some((hwnd, lang)) = with_state(|st| (st.hwnd, st.cfg.language)) else { return };
            if let Some(p) = browse_folder(
                hwnd,
                tr(lang, "选择 VICTORY_HOME 根目录（可选）", "Select VICTORY_HOME Root Directory (Optional)"),
            ) {
                let _ = with_state(|st| {
                    st.cfg.home_dir = p;
                    {
                        let _g = SuppressGuard::enter();
                        set_text(get_ctrl(st.hwnd, ID_HOME_DIR), &st.cfg.home_dir);
                    }
                    st.reload_gfx_ini_from_disk();
                    st.refresh_gfx_browser(false);
                    st.refresh_dynamic_views();
                });
            }
            return;
        }
        ID_BROWSE_SCRIPT_RUNTIME if code == BN_CLICKED => {
            let Some((hwnd, lang)) = with_state(|st| (st.hwnd, st.cfg.language)) else { return };
            if let Some(p) = browse_folder(
                hwnd,
                tr(
                    lang,
                    "选择外部脚本运行时根目录（含 vise_core.dll 与 scripts/）",
                    "Select External Script Runtime Root Directory (with vise_core.dll & scripts/)",
                ),
            ) {
                let _ = with_state(|st| {
                    st.cfg.script_runtime.dir = p;
                    {
                        let _g = SuppressGuard::enter();
                        set_text(get_ctrl(st.hwnd, ID_SCRIPT_RUNTIME_DIR), &st.cfg.script_runtime.dir);
                    }
                    st.refresh_dynamic_views();
                });
            }
            return;
        }
        ID_OPEN_SCRIPT_DIR if code == BN_CLICKED => {
            let Some((hwnd, dir)) = with_state(|st| {
                st.read_cfg_from_ui();
                (st.hwnd, st.cfg.effective_script_runtime_dir().ok())
            }) else {
                return;
            };
            if let Some(dir) = dir {
                let target = if dir.join("scripts").is_dir() { dir.join("scripts") } else { dir };
                if victory_core::ensure_outside_repo(&target).is_ok() {
                    if !target.exists() {
                        let _ = std::fs::create_dir_all(&target);
                    }
                    if target.is_dir() {
                        let op = wide("open");
                        let path = wide(&target.to_string_lossy());
                        // SAFETY: `target` is verified outside repo and is an existing directory.
                        unsafe {
                            ShellExecuteW(
                                hwnd,
                                op.as_ptr(),
                                path.as_ptr(),
                                std::ptr::null(),
                                std::ptr::null(),
                                wm::SW_SHOWNORMAL,
                            );
                        }
                    }
                }
            }
            return;
        }
        ID_CLEAR_CACHE if code == BN_CLICKED => {
            let Some((hwnd, lang, dir_res)) = with_state(|st| {
                st.read_cfg_from_ui();
                (st.hwnd, st.cfg.language, st.cfg.effective_cache_dir())
            }) else {
                return;
            };
            match dir_res {
                Ok(dir) => {
                    let mb = crate::play::shader_cache_bytes(&dir) as f64 / (1024.0 * 1024.0);
                    let prompt = if lang.is_en() {
                        format!(
                            "Delete shader & pipeline caches (~{mb:.0} MB) in:\n{}\n\nSaves and settings are kept. Continue?",
                            dir.display()
                        )
                    } else {
                        format!(
                            "将删除目录中的着色器与管线缓存（约 {mb:.0} MB）：\n{}\n\n存档与配置不会受影响，是否继续？",
                            dir.display()
                        )
                    };
                    let ans = msg_box(
                        hwnd,
                        tr(lang, "确认清理着色器缓存", "Confirm Clear Shader Cache"),
                        &prompt,
                        wm::MB_YESNO | wm::MB_ICONQUESTION,
                    );
                    if ans == wm::IDYES {
                        match crate::play::clear_shaders_in(&dir) {
                            Ok(freed) => {
                                let freed_mb = freed as f64 / (1024.0 * 1024.0);
                                let done_txt = if lang.is_en() {
                                    format!("Freed {freed_mb:.1} MB of shader cache.")
                                } else {
                                    format!("已释放 {freed_mb:.1} MB 缓存空间。")
                                };
                                msg_box(
                                    hwnd,
                                    tr(lang, "清理完成", "Cache Cleared"),
                                    &done_txt,
                                    wm::MB_OK | wm::MB_ICONINFORMATION,
                                );
                                let _ = with_state(|st| st.refresh_dynamic_views());
                            }
                            Err(e) => {
                                let err_txt = if lang.is_en() {
                                    format!("Failed to clear cache (ensure the title is closed): {e}")
                                } else {
                                    format!("清理缓存失败（请确认游戏已关闭）：{e}")
                                };
                                msg_box(
                                    hwnd,
                                    tr(lang, "清理失败", "Clear Failed"),
                                    &err_txt,
                                    wm::MB_OK | wm::MB_ICONERROR,
                                );
                            }
                        }
                    }
                }
                Err(e) => {
                    msg_box(hwnd, tr(lang, "目录无效", "Invalid Directory"), &format!("{e:#}"), wm::MB_OK | wm::MB_ICONERROR);
                }
            }
            return;
        }
        ID_GET_DLSS if code == BN_CLICKED => {
            let Some((hwnd, home, lang)) = with_state(|st| {
                st.read_cfg_from_ui();
                (st.hwnd, st.cfg.home_dir.clone(), st.cfg.language)
            }) else {
                return;
            };
            let mut extra = Vec::new();
            if !home.is_empty() {
                extra.push(("VICTORY_HOME", home));
            }
            spawn_victory_tool(
                hwnd,
                &["get-dlss"],
                &extra,
                tr(lang, "下载 NVIDIA DLSS SDK", "Download NVIDIA DLSS SDK"),
                lang,
            );
            return;
        }
        ID_GET_FSR if code == BN_CLICKED => {
            let Some((hwnd, home, lang)) = with_state(|st| {
                st.read_cfg_from_ui();
                (st.hwnd, st.cfg.home_dir.clone(), st.cfg.language)
            }) else {
                return;
            };
            let mut extra = Vec::new();
            if !home.is_empty() {
                extra.push(("VICTORY_HOME", home));
            }
            spawn_victory_tool(
                hwnd,
                &["get-fsr"],
                &extra,
                tr(lang, "下载 AMD FSR 3 SDK", "Download AMD FSR 3 SDK"),
                lang,
            );
            return;
        }
        ID_BTN_GET_D3D12 if code == BN_CLICKED => {
            let Some((hwnd, lang)) = with_state(|st| (st.hwnd, st.cfg.language)) else { return };
            spawn_victory_tool(
                hwnd,
                &["get-d3d12"],
                &[],
                tr(lang, "下载 D3D12 Agility SDK", "Download D3D12 Agility SDK"),
                lang,
            );
            return;
        }
        ID_BTN_PRELOAD if code == BN_CLICKED => {
            let Some((hwnd, config_path, program_dir, cfg)) = with_state(|st| {
                st.read_cfg_from_ui();
                (st.hwnd, st.config_path.clone(), st.program_dir.clone(), st.cfg.clone())
            }) else {
                return;
            };
            let lang = cfg.language;
            let Some(scope) = show_preload_menu(hwnd, lang) else {
                return;
            };
            let exe = match cfg.validate_for_launch() {
                Ok(p) => p,
                Err(e) => {
                    msg_box(hwnd, tr(lang, "无法预热", "Cannot Preload"), &format!("{e:#}"), wm::MB_OK | wm::MB_ICONWARNING);
                    return;
                }
            };
            let _ = cfg.save(&config_path);
            let folder = exe.parent().map(Path::to_path_buf).unwrap_or_default();
            let folder_s = folder.to_string_lossy().into_owned();
            let home_opt = cfg.effective_home_dir().ok();
            let sl = crate::play::streamline_dir(&program_dir, home_opt.as_deref());
            let ffx = crate::play::fidelityfx_dir(&program_dir, home_opt.as_deref());
            let env_map = cfg.build_launch_env(sl.as_deref(), ffx.as_deref(), None);
            let Ok(program) = std::env::current_exe() else { return };
            let mut cmd = std::process::Command::new(program);
            cmd.args(build_preload_args(&folder_s, scope));
            // Strip any inherited stale VICTORY_* keys so preload shader cache
            // keys match `launch_game_detached` identically.
            for (k, _) in std::env::vars_os() {
                if let Some(name) = k.to_str()
                    && name.len() >= 8
                    && name[..8].eq_ignore_ascii_case("VICTORY_")
                {
                    cmd.env_remove(&k);
                }
            }
            for (k, v) in env_map {
                cmd.env(k, v);
            }
            cmd.creation_flags(CREATE_NEW_CONSOLE);
            if let Err(e) = cmd.spawn() {
                msg_box(hwnd, tr(lang, "启动预热失败", "Preload Launch Failed"), &format!("{e}"), wm::MB_OK | wm::MB_ICONERROR);
            }
            return;
        }
        ID_BTN_OPEN_DIR if code == BN_CLICKED => {
            let Some((hwnd, dir)) = with_state(|st| (st.hwnd, st.cfg.effective_home_dir().ok())) else {
                return;
            };
            if let Some(dir) = dir {
                let _ = std::fs::create_dir_all(&dir);
                let op = wide("open");
                let path = wide(&dir.to_string_lossy());
                // SAFETY: opening user data folder in Explorer via ShellExecuteW.
                unsafe {
                    ShellExecuteW(
                        hwnd,
                        op.as_ptr(),
                        path.as_ptr(),
                        std::ptr::null(),
                        std::ptr::null(),
                        wm::SW_SHOWNORMAL,
                    );
                }
            }
            return;
        }
        ID_BTN_SAVE if code == BN_CLICKED => {
            let Some((hwnd, lang, path, res)) = with_state(|st| {
                st.read_cfg_from_ui();
                st.refresh_dynamic_views();
                let res = st.cfg.save(&st.config_path);
                (st.hwnd, st.cfg.language, st.config_path.clone(), res)
            }) else {
                return;
            };
            match res {
                Ok(()) => {
                    let body = if lang.is_en() {
                        format!("Configuration saved to:\n{}", path.display())
                    } else {
                        format!("配置已保存至：\n{}", path.display())
                    };
                    msg_box(
                        hwnd,
                        tr(lang, "保存成功", "Config Saved"),
                        &body,
                        wm::MB_OK | wm::MB_ICONINFORMATION,
                    );
                }
                Err(e) => {
                    msg_box(hwnd, tr(lang, "保存配置失败", "Save Config Failed"), &format!("{e:#}"), wm::MB_OK | wm::MB_ICONERROR);
                }
            }
            return;
        }
        ID_BTN_LAUNCH if code == BN_CLICKED => {
            let Some((hwnd, config_path, program_dir, cfg)) = with_state(|st| {
                st.read_cfg_from_ui();
                st.refresh_dynamic_views();
                (st.hwnd, st.config_path.clone(), st.program_dir.clone(), st.cfg.clone())
            }) else {
                return;
            };
            launch_game_detached(hwnd, &config_path, &program_dir, &cfg);
            return;
        }
        ID_GFX_APPLY_PRESET if code == BN_CLICKED => {
            let Some((hwnd, lang, preset_str, res)) = with_state(|st| {
                st.read_cfg_from_ui();
                let preset = GfxPreset::parse(&st.cfg.gfx_preset).unwrap_or(GfxPreset::Default);
                st.reload_gfx_ini_from_disk();
                st.gfx_ini.apply_preset(preset);
                let save_res = match st.gfx_ini_path.as_deref() {
                    Some(p) => st.gfx_ini.save(p).map(|()| p.to_path_buf()),
                    None => Err(std::io::Error::other("settings.ini path could not be resolved")),
                };
                st.refresh_gfx_browser(true);
                st.refresh_dynamic_views();
                (st.hwnd, st.cfg.language, preset.as_str(), save_res)
            }) else {
                return;
            };
            match res {
                Ok(p) => {
                    let body = if lang.is_en() {
                        format!(
                            "Applied preset `{preset_str}` into:\n{}\n\nYou can fine-tune individual keys below or edit the INI directly.",
                            p.display()
                        )
                    } else {
                        format!(
                            "已将预设 `{preset_str}` 写入：\n{}\n\n你可在下方直接微调核心下拉项，或点击「编辑 INI」调整全部 88 项参数。",
                            p.display()
                        )
                    };
                    msg_box(
                        hwnd,
                        tr(lang, "已写入画质预设", "Preset Written"),
                        &body,
                        wm::MB_OK | wm::MB_ICONINFORMATION,
                    );
                }
                Err(e) => {
                    msg_box(
                        hwnd,
                        tr(lang, "写入 settings.ini 失败", "Failed to Write settings.ini"),
                        &format!("{e}"),
                        wm::MB_OK | wm::MB_ICONERROR,
                    );
                }
            }
            return;
        }
        ID_GFX_OPEN_INI if code == BN_CLICKED => {
            let Some((hwnd, lang, path_res)) = with_state(|st| {
                st.read_cfg_from_ui();
                st.reload_gfx_ini_from_disk();
                let res = match st.gfx_ini_path.as_deref() {
                    Some(p) => {
                        if !p.is_file() {
                            st.gfx_ini.save(p).map(|()| p.to_path_buf())
                        } else {
                            Ok(p.to_path_buf())
                        }
                    }
                    None => Err(std::io::Error::other("settings.ini path could not be resolved")),
                };
                (st.hwnd, st.cfg.language, res)
            }) else {
                return;
            };
            match path_res {
                Ok(p) => {
                    let op = wide("open");
                    let path_w = wide(&p.to_string_lossy());
                    // SAFETY: launching user's default editor on `settings.ini` outside repo.
                    unsafe {
                        ShellExecuteW(
                            hwnd,
                            op.as_ptr(),
                            path_w.as_ptr(),
                            std::ptr::null(),
                            std::ptr::null(),
                            wm::SW_SHOWNORMAL,
                        );
                    }
                }
                Err(e) => {
                    msg_box(
                        hwnd,
                        tr(lang, "无法打开 settings.ini", "Cannot Open settings.ini"),
                        &format!("{e}"),
                        wm::MB_OK | wm::MB_ICONERROR,
                    );
                }
            }
            return;
        }
        ID_GFX_IMPORT_LARP if code == BN_CLICKED => {
            let Some((hwnd, lang)) = with_state(|st| (st.hwnd, st.cfg.language)) else {
                return;
            };
            let Some(src_path) = browse_ini(hwnd, lang) else {
                return;
            };
            let text = match std::fs::read_to_string(&src_path) {
                Ok(t) => t,
                Err(e) => {
                    msg_box(
                        hwnd,
                        tr(lang, "读取导入文件失败", "Failed to Read File"),
                        &format!("{e}"),
                        wm::MB_OK | wm::MB_ICONERROR,
                    );
                    return;
                }
            };
            let src = IniFile::parse(&text);
            let Some((imported, launcher_ignored, unknown, inverted_warn, save_res)) =
                with_state(|st| {
                    st.read_cfg_from_ui();
                    st.reload_gfx_ini_from_disk();
                    let (imported, launcher_ignored, unknown) = st.gfx_ini.import_from(&src);
                    let mut inverted_warn = Vec::new();
                    for inv_key in [
                        "decoration_texture_shift",
                        "lens_flares_screen_res_div_exponent",
                        "small_cull_threshold",
                    ] {
                        if let Some(v) = st.gfx_ini.get(inv_key)
                            && !v.eq_ignore_ascii_case("default")
                            && v != "0"
                        {
                            inverted_warn.push(format!("{inv_key}={v}"));
                        }
                    }
                    // Switch preset back to stock/custom so imported INI values win cleanly.
                    st.cfg.gfx_preset.clear();
                    let save_res = match st.gfx_ini_path.as_deref() {
                        Some(p) => st.gfx_ini.save(p).map(|()| p.to_path_buf()),
                        None => Err(std::io::Error::other("settings.ini path could not be resolved")),
                    };
                    {
                        let _g = SuppressGuard::enter();
                        set_combo_idx(get_ctrl(st.hwnd, ID_GFX_PRESET), 0);
                    }
                    st.refresh_gfx_browser(true);
                    st.refresh_dynamic_views();
                    (imported, launcher_ignored, unknown, inverted_warn, save_res)
                })
            else {
                return;
            };
            match save_res {
                Ok(dst) => {
                    let mut body = if lang.is_en() {
                        format!(
                            "Imported {imported} hidden graphics setting(s) into:\n{}",
                            dst.display()
                        )
                    } else {
                        format!(
                            "成功导入 {imported} 项引擎隐藏画质设置至：\n{}",
                            dst.display()
                        )
                    };
                    if !launcher_ignored.is_empty() {
                        if lang.is_en() {
                            body.push_str(&format!(
                                "\n\nSkipped {} Larp launcher-level key(s) (configure in VIctory Tabs 1-2): {}",
                                launcher_ignored.len(),
                                launcher_ignored.join(", ")
                            ));
                        } else {
                            body.push_str(&format!(
                                "\n\n已跳过 {} 项由 VIctory 启动器管理的 Larp 项：{}",
                                launcher_ignored.len(),
                                launcher_ignored.join(", ")
                            ));
                        }
                    }
                    if !inverted_warn.is_empty() {
                        if lang.is_en() {
                            body.push_str(&format!(
                                "\n\nNote (inverted quality keys — 0 is Ultra): {}",
                                inverted_warn.join(", ")
                            ));
                        } else {
                            body.push_str(&format!(
                                "\n\n提示（以下为反向画质项，0 才是最高画质 Ultra）：{}",
                                inverted_warn.join(", ")
                            ));
                        }
                    }
                    if !unknown.is_empty() {
                        body.push_str(&format!("\n\nIgnored: {}", unknown.join(", ")));
                    }
                    msg_box(
                        hwnd,
                        tr(lang, "导入完成", "Import Complete"),
                        &body,
                        wm::MB_OK | wm::MB_ICONINFORMATION,
                    );
                }
                Err(e) => {
                    msg_box(
                        hwnd,
                        tr(lang, "保存导入配置失败", "Failed to Save Imported INI"),
                        &format!("{e}"),
                        wm::MB_OK | wm::MB_ICONERROR,
                    );
                }
            }
            return;
        }
        ID_GFX_RESET_INI if code == BN_CLICKED => {
            let Some((hwnd, lang)) = with_state(|st| (st.hwnd, st.cfg.language)) else {
                return;
            };
            let ans = msg_box(
                hwnd,
                tr(lang, "确认恢复隐藏画质默认", "Reset Hidden Graphics Settings"),
                tr(
                    lang,
                    "将把 settings.ini 中的全部 88 项引擎隐藏画质恢复为 default（原生主机值），是否继续？",
                    "Reset all 88 hidden graphics settings in settings.ini back to `default` (stock console values)?",
                ),
                wm::MB_YESNO | wm::MB_ICONQUESTION,
            );
            if ans == wm::IDYES {
                let res = with_state(|st| {
                    st.gfx_ini = IniFile::default_template();
                    st.cfg.gfx_preset.clear();
                    let save_res = match st.gfx_ini_path.as_deref() {
                        Some(p) => st.gfx_ini.save(p),
                        None => Ok(()),
                    };
                    {
                        let _g = SuppressGuard::enter();
                        set_combo_idx(get_ctrl(st.hwnd, ID_GFX_PRESET), 0);
                    }
                    st.refresh_gfx_browser(false);
                    st.refresh_dynamic_views();
                    save_res
                });
                if let Some(Err(e)) = res {
                    msg_box(
                        hwnd,
                        tr(lang, "重置失败", "Reset Failed"),
                        &format!("{e}"),
                        wm::MB_OK | wm::MB_ICONERROR,
                    );
                }
            }
            return;
        }
        ID_ENV_ADD if code == BN_CLICKED => {
            let Some((hwnd, lang, k, v)) = with_state(|st| {
                (
                    st.hwnd,
                    st.cfg.language,
                    get_text(get_ctrl(st.hwnd, ID_ENV_KEY)).trim().to_owned(),
                    get_text(get_ctrl(st.hwnd, ID_ENV_VAL)).trim().to_owned(),
                )
            }) else {
                return;
            };
            if k.is_empty() {
                msg_box(
                    hwnd,
                    tr(lang, "提示", "Notice"),
                    tr(
                        lang,
                        "请输入环境变量名（例如 VICTORY_LOG）",
                        "Please enter an environment variable name (e.g. VICTORY_LOG).",
                    ),
                    wm::MB_OK | wm::MB_ICONINFORMATION,
                );
                return;
            }
            let _ = with_state(|st| {
                let sel = if let Some(existing) = st
                    .cfg
                    .custom_env
                    .iter_mut()
                    .enumerate()
                    .find(|(_, e)| e.key.eq_ignore_ascii_case(&k))
                {
                    existing.1.key = k;
                    existing.1.value = v;
                    existing.1.enabled = true;
                    existing.0
                } else {
                    st.cfg.custom_env.push(EnvOverride {
                        enabled: true,
                        key: k,
                        value: v,
                    });
                    st.cfg.custom_env.len() - 1
                };
                {
                    let _g = SuppressGuard::enter();
                    set_text(get_ctrl(st.hwnd, ID_ENV_KEY), "");
                    set_text(get_ctrl(st.hwnd, ID_ENV_VAL), "");
                }
                st.refresh_env_listbox(Some(sel));
                st.refresh_dynamic_views();
            });
            return;
        }
        _ => {}
    }

    let _ = with_state(|st| match id {
        ID_BTN_RESET if code == BN_CLICKED => {
            let keep_lang = st.cfg.language;
            let keep_exe = st.cfg.game_exe.clone();
            let keep_cache = st.cfg.cache_dir.clone();
            let keep_data = st.cfg.data_dir.clone();
            let keep_home = st.cfg.home_dir.clone();
            st.cfg = LauncherConfig::default();
            st.cfg.language = keep_lang;
            st.cfg.game_exe = keep_exe;
            st.cfg.cache_dir = keep_cache;
            st.cfg.data_dir = keep_data;
            st.cfg.home_dir = keep_home;
            st.sync_ui_from_cfg();
        }
        ID_RUN_MODE if code == CBN_SELCHANGE => {
            let idx = get_combo_idx(get_ctrl(st.hwnd, ID_RUN_MODE)).min(RUN_MODE_OPTS.len() - 1);
            st.cfg.run_mode = RUN_MODE_OPTS[idx].0;
            st.refresh_dynamic_views();
        }
        ID_ENV_TOGGLE if code == BN_CLICKED => {
            let lb = get_ctrl(st.hwnd, ID_ENV_LIST);
            // SAFETY: querying ListBox selection.
            let sel = unsafe { wm::SendMessageW(lb, LB_GETCURSEL, 0, 0) };
            if sel >= 0 && (sel as usize) < st.cfg.custom_env.len() {
                let i = sel as usize;
                st.cfg.custom_env[i].enabled = !st.cfg.custom_env[i].enabled;
                st.refresh_env_listbox(Some(i));
                st.refresh_dynamic_views();
            }
        }
        ID_ENV_DEL if code == BN_CLICKED => {
            let lb = get_ctrl(st.hwnd, ID_ENV_LIST);
            // SAFETY: querying ListBox selection.
            let sel = unsafe { wm::SendMessageW(lb, LB_GETCURSEL, 0, 0) };
            if sel >= 0 && (sel as usize) < st.cfg.custom_env.len() {
                let i = sel as usize;
                st.cfg.custom_env.remove(i);
                let next = if st.cfg.custom_env.is_empty() {
                    None
                } else {
                    Some(i.min(st.cfg.custom_env.len() - 1))
                };
                st.refresh_env_listbox(next);
                st.refresh_dynamic_views();
            }
        }
        ID_ENV_LIST if code == LBN_SELCHANGE => {
            let lb = get_ctrl(st.hwnd, ID_ENV_LIST);
            // SAFETY: querying ListBox selection.
            let sel = unsafe { wm::SendMessageW(lb, LB_GETCURSEL, 0, 0) };
            if sel >= 0 && (sel as usize) < st.cfg.custom_env.len() {
                let item = &st.cfg.custom_env[sel as usize];
                let _g = SuppressGuard::enter();
                set_text(get_ctrl(st.hwnd, ID_ENV_KEY), &item.key);
                set_text(get_ctrl(st.hwnd, ID_ENV_VAL), &item.value);
            }
        }
        ID_GFX_FILTER if code == CBN_SELCHANGE => {
            let idx = get_combo_idx(get_ctrl(st.hwnd, ID_GFX_FILTER))
                .min(gfx_ui::FILTER_OPTIONS.len() - 1);
            st.gfx_filter = gfx_ui::FILTER_OPTIONS[idx];
            st.refresh_gfx_browser(false);
        }
        ID_GFX_SEARCH if code == EN_CHANGE => {
            st.gfx_search = get_text(get_ctrl(st.hwnd, ID_GFX_SEARCH));
            st.refresh_gfx_browser(false);
        }
        ID_GFX_CLEAR_FILTER if code == BN_CLICKED => {
            st.gfx_filter = GfxFilter::All;
            st.gfx_search.clear();
            {
                let _g = SuppressGuard::enter();
                set_text(get_ctrl(st.hwnd, ID_GFX_SEARCH), "");
            }
            st.refresh_gfx_browser(false);
        }
        ID_GFX_LIST if code == LBN_SELCHANGE => {
            let lb = get_ctrl(st.hwnd, ID_GFX_LIST);
            // SAFETY: querying ListBox selection.
            let sel = unsafe { wm::SendMessageW(lb, LB_GETCURSEL, 0, 0) };
            if sel >= 0 && (sel as usize) < st.gfx_filtered.len() {
                st.gfx_selected_setting = Some(st.gfx_filtered[sel as usize]);
                let _g = SuppressGuard::enter();
                st.refresh_gfx_inspector();
            }
        }
        ID_GFX_LIST if code == LBN_DBLCLK => {
            let lb = get_ctrl(st.hwnd, ID_GFX_LIST);
            // SAFETY: querying ListBox selection on double-click to cycle next value.
            let sel = unsafe { wm::SendMessageW(lb, LB_GETCURSEL, 0, 0) };
            if sel >= 0 && (sel as usize) < st.gfx_filtered.len() {
                st.gfx_selected_setting = Some(st.gfx_filtered[sel as usize]);
                st.step_selected_gfx_choice(1);
            }
        }
        ID_GFX_SEL_VALUE if code == CBN_SELCHANGE => {
            let sel = get_combo_idx(get_ctrl(st.hwnd, ID_GFX_SEL_VALUE));
            st.set_selected_gfx_choice(sel);
        }
        ID_GFX_SEL_PREV if code == BN_CLICKED => {
            st.step_selected_gfx_choice(-1);
        }
        ID_GFX_SEL_NEXT if code == BN_CLICKED => {
            st.step_selected_gfx_choice(1);
        }
        ID_GFX_SEL_RESET if code == BN_CLICKED => {
            st.set_selected_gfx_choice(0);
        }
        ID_GFX_BATCH_PERF | ID_GFX_BATCH_HIGH | ID_GFX_BATCH_ULTRA | ID_GFX_BATCH_DEFAULT
            if code == BN_CLICKED =>
        {
            let preset = match id {
                ID_GFX_BATCH_PERF => GfxPreset::Performance,
                ID_GFX_BATCH_HIGH => GfxPreset::High,
                ID_GFX_BATCH_ULTRA => GfxPreset::Ultra,
                _ => GfxPreset::Default,
            };
            let visible = st.gfx_filtered.clone();
            let changed = gfx_ui::apply_preset_to_indices(&mut st.gfx_ini, &visible, preset);
            if changed > 0
                && let Some(p) = st.gfx_ini_path.as_deref()
            {
                let _ = st.gfx_ini.save(p);
            }
            st.refresh_gfx_browser(true);
        }
        _ => {
            if matches!(code, BN_CLICKED | CBN_SELCHANGE | EN_CHANGE)
                && id != ID_ENV_KEY
                && id != ID_ENV_VAL
                && id != ID_ENV_PREVIEW
                && id != ID_GFX_SEARCH
            {
                st.read_cfg_from_ui();
                st.refresh_dynamic_views();
                if matches!(
                    id,
                    ID_DLSS_MODE
                        | ID_DLSS_PRESET
                        | ID_FG_MULT
                        | ID_HUD_ENABLE
                        | ID_HUD_POS
                        | ID_HUD_CPU_MODE
                        | ID_HUD_FPS
                        | ID_HUD_FEATURES
                        | ID_HUD_RES
                        | ID_HUD_GPU
                        | ID_HUD_MEM
                        | ID_HUD_ENGINE
                        | ID_HUD_CPU
                ) {
                    let _ = st.cfg.save(&st.config_path);
                }
            }
        }
    });
}

fn build_controls(st: &mut LauncherState) {
    let h = st.hwnd;
    let d = st.dpi;
    let f = st.font_ui;
    let fb = st.font_bold;
    let fm = st.font_mono;
    let i18n = &mut st.i18n_ctrls;

    let mut mk = |class: &str,
                  zh: &'static str,
                  en: &'static str,
                  style: u32,
                  ex_style: u32,
                  x: i32,
                  y: i32,
                  w: i32,
                  ht: i32,
                  id: u16,
                  font: HFONT|
     -> HWND {
        let initial = escape_amp(zh);
        let ctrl = create_child(h, class, &initial, style, ex_style, x, y, w, ht, id, font, d);
        if !zh.is_empty() || !en.is_empty() {
            i18n.push((ctrl, zh, en));
        }
        ctrl
    };

    // Top status & live summary bar + right-aligned bilingual toggle button
    st.status_label = create_child(h, "STATIC", "", SS_LEFT, 0, 16, 10, 780, 18, 0, f, d);
    st.summary_label = create_child(h, "STATIC", "", SS_LEFT, 0, 16, 28, 780, 18, 0, fb, d);
    mk(
        "BUTTON",
        "中文 / EN",
        "EN / 中文",
        BS_PUSHBUTTON | wm::WS_TABSTOP,
        0,
        804,
        10,
        124,
        30,
        ID_BTN_LANG,
        fb,
    );

    // TabControl (titles populated by `apply_language`)
    st.tab = create_child(h, "SysTabControl32", "", wm::WS_CLIPSIBLINGS, 0, 12, 50, 916, 562, ID_TAB, f, d);
    for idx in 0..5 {
        let mut w = wide("");
        let item = TcItemW {
            mask: TCIF_TEXT,
            state: 0,
            state_mask: 0,
            text: w.as_mut_ptr(),
            text_max: w.len() as i32,
            image: -1,
            lparam: 0,
        };
        // SAFETY: valid TCITEMW with live UTF-16 buffer for synchronous SendMessageW.
        unsafe {
            wm::SendMessageW(st.tab, TCM_INSERTITEMW, idx, (&raw const item) as LPARAM);
        }
    }

    // ---- Page 0: Game Paths & System ----
    let p0 = &mut st.pages[0];
    p0.push(mk(
        "BUTTON",
        "路径设置（所有缓存与存档均自动隔离在仓库外）",
        "Path Settings (Caches & Saves Stay Isolated Outside Repo)",
        BS_GROUPBOX,
        0,
        26,
        90,
        888,
        206,
        0,
        fb,
    ));

    p0.push(mk("STATIC", "游戏可执行文件：", "Title Executable:", SS_LEFT, 0, 42, 122, 130, 20, 0, f));
    p0.push(create_child(h, "EDIT", "", wm::WS_TABSTOP | ES_AUTOHSCROLL, wm::WS_EX_CLIENTEDGE, 174, 118, 616, 24, ID_GAME_EXE, fm, d));
    p0.push(mk("BUTTON", "浏览文件...", "Browse...", BS_PUSHBUTTON | wm::WS_TABSTOP, 0, 798, 117, 100, 26, ID_BROWSE_EXE, f));

    p0.push(mk("STATIC", "缓存目录 (Cache)：", "Cache Directory:", SS_LEFT, 0, 42, 158, 130, 20, 0, f));
    p0.push(create_child(h, "EDIT", "", wm::WS_TABSTOP | ES_AUTOHSCROLL, wm::WS_EX_CLIENTEDGE, 174, 154, 520, 24, ID_CACHE_DIR, fm, d));
    p0.push(mk("BUTTON", "浏览...", "Browse...", BS_PUSHBUTTON | wm::WS_TABSTOP, 0, 702, 153, 88, 26, ID_BROWSE_CACHE, f));
    p0.push(mk("BUTTON", "清理缓存", "Clear Cache", BS_PUSHBUTTON | wm::WS_TABSTOP, 0, 798, 153, 100, 26, ID_CLEAR_CACHE, f));

    p0.push(mk("STATIC", "数据与存档目录：", "Save / Data Dir:", SS_LEFT, 0, 42, 194, 130, 20, 0, f));
    p0.push(create_child(h, "EDIT", "", wm::WS_TABSTOP | ES_AUTOHSCROLL, wm::WS_EX_CLIENTEDGE, 174, 190, 616, 24, ID_DATA_DIR, fm, d));
    p0.push(mk("BUTTON", "浏览目录...", "Browse...", BS_PUSHBUTTON | wm::WS_TABSTOP, 0, 798, 189, 100, 26, ID_BROWSE_DATA, f));

    p0.push(mk("STATIC", "VICTORY_HOME：", "VICTORY_HOME:", SS_LEFT, 0, 42, 230, 130, 20, 0, f));
    p0.push(create_child(h, "EDIT", "", wm::WS_TABSTOP | ES_AUTOHSCROLL, wm::WS_EX_CLIENTEDGE, 174, 226, 616, 24, ID_HOME_DIR, fm, d));
    p0.push(mk("BUTTON", "浏览目录...", "Browse...", BS_PUSHBUTTON | wm::WS_TABSTOP, 0, 798, 225, 100, 26, ID_BROWSE_HOME, f));

    p0.push(mk(
        "STATIC",
        "提示：数据/存档目录独立于缓存目录，清理着色器缓存不会丢失存档。",
        "Tip: Save/data directory is separate from cache; clearing shader caches never deletes saves.",
        SS_LEFT,
        0,
        42,
        262,
        840,
        20,
        0,
        f,
    ));

    // Left bottom group: Console & GPU
    p0.push(mk("BUTTON", "主机型号与显示", "Console & Display", BS_GROUPBOX, 0, 26, 312, 434, 276, 0, fb));
    p0.push(mk("STATIC", "主机模式：", "Console:", SS_LEFT, 0, 44, 348, 90, 20, 0, f));
    p0.push(create_child(h, "COMBOBOX", "", wm::WS_TABSTOP | CBS_DROPDOWNLIST | wm::WS_VSCROLL, 0, 140, 344, 300, 160, ID_CONSOLE, f, d));

    p0.push(mk("STATIC", "运行显卡：", "GPU Adapter:", SS_LEFT, 0, 44, 390, 90, 20, 0, f));
    p0.push(create_child(h, "COMBOBOX", "", wm::WS_TABSTOP | CBS_DROPDOWNLIST | wm::WS_VSCROLL, 0, 140, 386, 300, 180, ID_ADAPTER, f, d));

    p0.push(mk(
        "BUTTON",
        "无边框全屏运行 (VICTORY_FULLSCREEN=1)",
        "Borderless Fullscreen (VICTORY_FULLSCREEN=1)",
        BS_AUTOCHECKBOX | wm::WS_TABSTOP,
        0,
        44,
        434,
        390,
        24,
        ID_FULLSCREEN,
        f,
    ));
    p0.push(mk(
        "BUTTON",
        "跳过开场动画 (-skipToIIS)",
        "Skip Intro Movies (-skipToIIS)",
        BS_AUTOCHECKBOX | wm::WS_TABSTOP,
        0,
        44,
        468,
        396,
        24,
        ID_SKIP_INTRO,
        f,
    ));
    p0.push(mk(
        "BUTTON",
        "终极版 (Ultimate Edition · 9PN4LLBR8RCH)",
        "Ultimate Edition (9PN4LLBR8RCH)",
        BS_AUTOCHECKBOX | wm::WS_TABSTOP,
        0,
        44,
        502,
        396,
        24,
        ID_ULTIMATE_EDITION,
        f,
    ));
    p0.push(mk(
        "BUTTON",
        "罪恶城内容包 (Vice City Pack · 9PLVSSH8849X)",
        "Vice City Pack (9PLVSSH8849X)",
        BS_AUTOCHECKBOX | wm::WS_TABSTOP,
        0,
        44,
        536,
        396,
        24,
        ID_VICE_CITY_PACK,
        f,
    ));

    // Right bottom group: Controls + External Script Runtime (VISE)
    p0.push(mk("BUTTON", "输入与控制", "Input & Controls", BS_GROUPBOX, 0, 476, 312, 438, 162, 0, fb));
    p0.push(mk("STATIC", "控制器模式：", "Controller:", SS_LEFT, 0, 494, 342, 96, 20, 0, f));
    p0.push(create_child(h, "COMBOBOX", "", wm::WS_TABSTOP | CBS_DROPDOWNLIST | wm::WS_VSCROLL, 0, 594, 338, 300, 160, ID_CONTROLS, f, d));

    p0.push(mk(
        "BUTTON",
        "启用键盘与鼠标游玩 (VICTORY_MNK=1)",
        "Enable Mouse & Keyboard (VICTORY_MNK=1)",
        BS_AUTOCHECKBOX | wm::WS_TABSTOP,
        0,
        494,
        376,
        390,
        24,
        ID_MNK,
        f,
    ));
    p0.push(mk(
        "BUTTON",
        "游戏窗口强制英文输入法 (防止中文输入法拦截按键)",
        "Force English IME (Prevent IME Key Intercept)",
        BS_AUTOCHECKBOX | wm::WS_TABSTOP,
        0,
        494,
        406,
        406,
        24,
        ID_IME_EN,
        f,
    ));
    p0.push(mk(
        "BUTTON",
        "窗口内自动捕获隐藏鼠标 (VICTORY_MOUSE_CAPTURE)",
        "Auto-Capture & Hide Cursor (VICTORY_MOUSE_CAPTURE)",
        BS_AUTOCHECKBOX | wm::WS_TABSTOP,
        0,
        494,
        436,
        410,
        24,
        ID_MOUSE_CAP,
        f,
    ));

    // External Script Runtime / Mod Loader (VISE) — off-repo, disabled by default
    p0.push(mk(
        "BUTTON",
        "外部脚本运行时 / 游戏内修改器（仓库外通用插件）",
        "External Script Runtime / Trainer (Off-Repo Plugin)",
        BS_GROUPBOX,
        0,
        476,
        482,
        438,
        106,
        0,
        fb,
    ));
    p0.push(mk(
        "BUTTON",
        "启用外部脚本运行时 (VISE · 默认 <VICTORY_HOME>/vise-daily)",
        "Enable Script Runtime (VISE · Default <VICTORY_HOME>/vise-daily)",
        BS_AUTOCHECKBOX | wm::WS_TABSTOP,
        0,
        494,
        508,
        410,
        24,
        ID_SCRIPT_RUNTIME_ON,
        f,
    ));
    p0.push(create_child(h, "EDIT", "", wm::WS_TABSTOP | ES_AUTOHSCROLL, wm::WS_EX_CLIENTEDGE, 494, 542, 266, 24, ID_SCRIPT_RUNTIME_DIR, fm, d));
    p0.push(mk("BUTTON", "浏览...", "Browse", BS_PUSHBUTTON | wm::WS_TABSTOP, 0, 766, 541, 66, 26, ID_BROWSE_SCRIPT_RUNTIME, f));
    p0.push(mk("BUTTON", "脚本目录", "Scripts", BS_PUSHBUTTON | wm::WS_TABSTOP, 0, 838, 541, 66, 26, ID_OPEN_SCRIPT_DIR, f));

    // ---- Page 1: Resolution / DLSS / Frame Generation / Ray Tracing ----
    let p1 = &mut st.pages[1];

    // Top-left: Resolution & FPS cap
    p1.push(mk("BUTTON", "分辨率与帧率", "Resolution & Frame Rate", BS_GROUPBOX, 0, 26, 90, 434, 232, 0, fb));
    p1.push(mk("STATIC", "输出分辨率：", "Output Res:", SS_LEFT, 0, 44, 124, 96, 20, 0, f));
    p1.push(create_child(h, "COMBOBOX", "", wm::WS_TABSTOP | CBS_DROPDOWNLIST | wm::WS_VSCROLL, 0, 144, 120, 296, 180, ID_RES_PRESET, f, d));

    p1.push(mk("STATIC", "自定义宽×高：", "Custom Size:", SS_LEFT, 0, 44, 164, 96, 20, 0, f));
    p1.push(create_child(h, "EDIT", "2560", wm::WS_TABSTOP | ES_AUTOHSCROLL, wm::WS_EX_CLIENTEDGE, 144, 160, 126, 24, ID_CUSTOM_W, fm, d));
    p1.push(create_child(h, "STATIC", "×", SS_RIGHT, 0, 274, 164, 16, 20, 0, f, d));
    p1.push(create_child(h, "EDIT", "1440", wm::WS_TABSTOP | ES_AUTOHSCROLL, wm::WS_EX_CLIENTEDGE, 298, 160, 142, 24, ID_CUSTOM_H, fm, d));

    p1.push(mk("STATIC", "帧率上限：", "FPS Cap:", SS_LEFT, 0, 44, 204, 96, 20, 0, f));
    p1.push(create_child(h, "COMBOBOX", "", wm::WS_TABSTOP | CBS_DROPDOWNLIST | wm::WS_VSCROLL, 0, 144, 200, 296, 180, ID_FPS_CAP, f, d));

    p1.push(create_child(h, "STATIC", "", SS_LEFT, 0, 44, 248, 396, 48, ID_RENDER_RES_LABEL, fb, d));

    // Top-right: DLSS
    p1.push(mk("BUTTON", "NVIDIA DLSS 超分辨率", "NVIDIA DLSS Super Resolution", BS_GROUPBOX, 0, 476, 90, 438, 232, 0, fb));
    p1.push(mk("STATIC", "DLSS 模式：", "DLSS Mode:", SS_LEFT, 0, 494, 124, 96, 20, 0, f));
    p1.push(create_child(h, "COMBOBOX", "", wm::WS_TABSTOP | CBS_DROPDOWNLIST | wm::WS_VSCROLL, 0, 594, 120, 300, 200, ID_DLSS_MODE, f, d));

    p1.push(mk("STATIC", "DLSS 模型：", "DLSS Model:", SS_LEFT, 0, 494, 166, 96, 20, 0, f));
    p1.push(create_child(h, "COMBOBOX", "", wm::WS_TABSTOP | CBS_DROPDOWNLIST | wm::WS_VSCROLL, 0, 594, 162, 300, 200, ID_DLSS_PRESET, f, d));

    p1.push(mk("BUTTON", "下载 / 更新 NVIDIA DLSS SDK", "Get / Update NVIDIA DLSS SDK", BS_PUSHBUTTON | wm::WS_TABSTOP, 0, 494, 212, 268, 28, ID_GET_DLSS, f));
    p1.push(mk(
        "STATIC",
        "支持运行中热切换：更改 DLSS 模式/模型或帧生成倍率会自动保存，游戏内 0.5 秒内免重启动态生效。",
        "Live hot-toggle: changing DLSS mode/model or Frame Gen auto-saves and applies in-game within 0.5s.",
        SS_LEFT,
        0,
        494,
        252,
        400,
        46,
        0,
        f,
    ));

    // Bottom-left: Frame Generation
    p1.push(mk("BUTTON", "帧生成 (Frame Generation)", "Frame Generation", BS_GROUPBOX, 0, 26, 336, 434, 254, 0, fb));
    p1.push(mk("STATIC", "帧生成倍率：", "Multiplier:", SS_LEFT, 0, 44, 370, 96, 20, 0, f));
    p1.push(create_child(h, "COMBOBOX", "", wm::WS_TABSTOP | CBS_DROPDOWNLIST | wm::WS_VSCROLL, 0, 144, 366, 296, 200, ID_FG_MULT, f, d));

    p1.push(mk("STATIC", "帧生成后端：", "Backend:", SS_LEFT, 0, 44, 412, 96, 20, 0, f));
    p1.push(create_child(h, "COMBOBOX", "", wm::WS_TABSTOP | CBS_DROPDOWNLIST | wm::WS_VSCROLL, 0, 144, 408, 296, 180, ID_FG_TYPE, f, d));

    p1.push(mk(
        "BUTTON",
        "过场动画期间暂停帧生成 (VICTORY_MOVIE_GATE)",
        "Pause FG During Movies (VICTORY_MOVIE_GATE)",
        BS_AUTOCHECKBOX | wm::WS_TABSTOP,
        0,
        44,
        454,
        396,
        24,
        ID_MOVIE_GATE,
        f,
    ));
    p1.push(mk(
        "BUTTON",
        "启用 MFG Unlocker（RTX 20/30 第三方 Mod）",
        "Enable MFG Unlocker (RTX 20/30 Third-Party Mod)",
        BS_AUTOCHECKBOX | wm::WS_TABSTOP,
        0,
        44,
        488,
        396,
        24,
        ID_MFG_UNLOCK,
        f,
    ));
    p1.push(mk("BUTTON", "下载 / 更新 AMD FSR 3 SDK", "Get / Update AMD FSR 3 SDK", BS_PUSHBUTTON | wm::WS_TABSTOP, 0, 44, 530, 258, 28, ID_GET_FSR, f));

    // Bottom-right: Ray Tracing, Lighting & GPU Recording
    p1.push(mk("BUTTON", "光线追踪、光照与录屏", "Ray Tracing, Lighting & Recording", BS_GROUPBOX, 0, 476, 336, 438, 254, 0, fb));
    p1.push(mk("STATIC", "光追模式：", "RT Mode:", SS_LEFT, 0, 494, 370, 96, 20, 0, f));
    p1.push(create_child(h, "COMBOBOX", "", wm::WS_TABSTOP | CBS_DROPDOWNLIST | wm::WS_VSCROLL, 0, 594, 366, 300, 160, ID_RT_MODE, f, d));

    p1.push(mk(
        "BUTTON",
        "启动时开启高性能 GPU 录屏（HEVC CQ=20 → videos/）",
        "Record Gameplay on Launch (GPU NVENC HEVC CQ=20 → videos/)",
        BS_AUTOCHECKBOX | wm::WS_TABSTOP,
        0,
        494,
        408,
        402,
        24,
        ID_RECORD_VIDEO,
        fb,
    ));

    p1.push(mk(
        "STATIC",
        "内置默认项（无需手动勾选）：\n\
         • 水体深度光照与 NaN / Inf 防黑块清理已默认直接应用；\n\
         • 硬件 / 软件光追开启时自动使用游戏原生光追光照；\n\
         • 录屏默认关闭；勾选后走异步 NV12 NVENC 直录，视频自动按时间戳存入 videos 目录。\n\
         • 高级引擎开关可前往「4. 高级配置与自定义 ENV」。",
        "Built-in defaults:\n\
         • Water depth lighting & NaN/Inf blotch scrub enabled;\n\
         • Native title RT lighting used when HW/SW RT is on;\n\
         • Recording is off by default; when checked, async NV12 NVENC saves timestamped MP4s into videos/.\n\
         • Advanced overrides live in Tab 4.",
        SS_LEFT,
        0,
        494,
        440,
        400,
        138,
        0,
        f,
    ));

    // ---- Page 2: Performance HUD + Live 1:1 WYSIWYG Preview ----
    let p2 = &mut st.pages[2];
    p2.push(mk(
        "BUTTON",
        "性能统计 HUD 配置（游戏内按 F3 一键显隐）",
        "Performance HUD (Press F3 In-Game to Toggle)",
        BS_GROUPBOX,
        0,
        26,
        90,
        344,
        502,
        0,
        fb,
    ));
    p2.push(mk(
        "BUTTON",
        "启动时默认显示性能 HUD（游戏内 F3 切换）",
        "Show HUD on Startup (F3 Toggle)",
        BS_AUTOCHECKBOX | wm::WS_TABSTOP,
        0,
        44,
        124,
        314,
        24,
        ID_HUD_ENABLE,
        fb,
    ));

    p2.push(mk("STATIC", "屏幕停靠位置：", "Anchor Corner:", SS_LEFT, 0, 44, 164, 108, 20, 0, f));
    p2.push(create_child(h, "COMBOBOX", "", wm::WS_TABSTOP | CBS_DROPDOWNLIST | wm::WS_VSCROLL, 0, 156, 160, 198, 160, ID_HUD_POS, f, d));

    p2.push(mk("STATIC", "CPU 核心视图：", "CPU Core View:", SS_LEFT, 0, 44, 204, 108, 20, 0, f));
    p2.push(create_child(h, "COMBOBOX", "", wm::WS_TABSTOP | CBS_DROPDOWNLIST | wm::WS_VSCROLL, 0, 156, 200, 198, 160, ID_HUD_CPU_MODE, f, d));

    p2.push(mk("STATIC", "显示的监测模块：", "Visible Telemetry Modules:", SS_LEFT, 0, 44, 246, 240, 20, 0, fb));
    p2.push(mk(
        "BUTTON",
        "当前帧率 / 1% Low / 帧生成与帧时间波形",
        "Base FPS, 1% Low, FG FPS & Frametime Graph",
        BS_AUTOCHECKBOX | wm::WS_TABSTOP,
        0,
        44,
        274,
        314,
        22,
        ID_HUD_FPS,
        f,
    ));
    p2.push(mk(
        "BUTTON",
        "光追 / DLSS / 帧生成特性状态徽章",
        "RT / DLSS / Frame Gen Feature Badges",
        BS_AUTOCHECKBOX | wm::WS_TABSTOP,
        0,
        44,
        302,
        314,
        22,
        ID_HUD_FEATURES,
        f,
    ));
    p2.push(mk(
        "BUTTON",
        "当前输出分辨率 与 DLSS 内部渲染分辨率",
        "Output & DLSS Internal Render Resolution",
        BS_AUTOCHECKBOX | wm::WS_TABSTOP,
        0,
        44,
        330,
        314,
        22,
        ID_HUD_RES,
        f,
    ));
    p2.push(mk(
        "BUTTON",
        "GPU 占用、帧间隔与传输层耗时 (ms)",
        "GPU Load, Frame Gap & Transport Time (ms)",
        BS_AUTOCHECKBOX | wm::WS_TABSTOP,
        0,
        44,
        358,
        314,
        22,
        ID_HUD_GPU,
        f,
    ));
    p2.push(mk(
        "BUTTON",
        "显存 (VRAM)、真实内存与进程/系统提交内存",
        "VRAM, Real RAM & Process/System Commit",
        BS_AUTOCHECKBOX | wm::WS_TABSTOP,
        0,
        44,
        386,
        314,
        22,
        ID_HUD_MEM,
        f,
    ));
    p2.push(mk(
        "BUTTON",
        "着色器 / 管线库 / 贴图队列 / BVH 内存明细",
        "Shaders / PSO Lib / Tex Queue / BVH Memory",
        BS_AUTOCHECKBOX | wm::WS_TABSTOP,
        0,
        44,
        414,
        314,
        22,
        ID_HUD_ENGINE,
        f,
    ));
    p2.push(mk(
        "BUTTON",
        "CPU 耗时 (ms) 与按核心实时负载分布",
        "CPU Frame Time (ms) & Per-Core Load Bars",
        BS_AUTOCHECKBOX | wm::WS_TABSTOP,
        0,
        44,
        442,
        314,
        22,
        ID_HUD_CPU,
        f,
    ));
    p2.push(mk(
        "STATIC",
        "说明：游戏内按 F3 可实时显隐性能 HUD；勾选更改自动热同步到运行中的游戏，右侧预览与游戏内像素 1:1 一致。",
        "Note: Press F3 in-game to toggle HUD; checkbox edits hot-sync live to running games. Preview matches 1:1.",
        SS_LEFT,
        0,
        44,
        476,
        314,
        94,
        0,
        f,
    ));

    // Right side: Live 1:1 WYSIWYG HUD Preview Viewport
    p2.push(mk(
        "BUTTON",
        "性能统计 HUD 实时预览（随画面与勾选动态刷新）",
        "Performance HUD Live Preview (Updates Dynamically)",
        BS_GROUPBOX,
        0,
        384,
        90,
        530,
        502,
        0,
        fb,
    ));
    st.preview_hwnd = create_child(h, "VictoryHudPreview", "", 0, 0, 398, 118, 502, 460, ID_HUD_PREVIEW, f, d);
    p2.push(st.preview_hwnd);

    // ---- Page 3: Advanced Run Mode & Custom ENV Editor + Live Preview ----
    let p3 = &mut st.pages[3];
    p3.push(mk(
        "BUTTON",
        "引擎运行模式（全部实测稳定加速与内存优化已内置默认启用）",
        "Engine Run Mode (Proven Speed & Memory Optimisations Enabled by Default)",
        BS_GROUPBOX,
        0,
        26,
        90,
        888,
        72,
        0,
        fb,
    ));
    p3.push(mk("STATIC", "运行模式：", "Run Mode:", SS_LEFT, 0, 42, 122, 84, 20, 0, f));
    p3.push(create_child(h, "COMBOBOX", "", wm::WS_TABSTOP | CBS_DROPDOWNLIST | wm::WS_VSCROLL, 0, 128, 118, 488, 160, ID_RUN_MODE, f, d));
    p3.push(mk(
        "STATIC",
        "日常保持默认即可；\n单项微调请在下方 ENV 添加。",
        "Keep Optimal for daily play;\nadd single overrides in ENV below.",
        SS_LEFT,
        0,
        632,
        112,
        266,
        38,
        0,
        f,
    ));

    p3.push(mk(
        "BUTTON",
        "自定义环境变量覆写（最高优先级，可逐条启停）",
        "Custom Environment Overrides (Highest Priority, Toggleable Per Entry)",
        BS_GROUPBOX,
        0,
        26,
        170,
        888,
        218,
        0,
        fb,
    ));
    p3.push(mk("STATIC", "变量名：", "Key:", SS_LEFT, 0, 42, 202, 60, 20, 0, f));
    p3.push(create_child(h, "EDIT", "", wm::WS_TABSTOP | ES_AUTOHSCROLL, wm::WS_EX_CLIENTEDGE, 104, 198, 280, 24, ID_ENV_KEY, fm, d));
    p3.push(mk("STATIC", "值：", "Val:", SS_LEFT, 0, 394, 202, 30, 20, 0, f));
    p3.push(create_child(h, "EDIT", "", wm::WS_TABSTOP | ES_AUTOHSCROLL, wm::WS_EX_CLIENTEDGE, 426, 198, 166, 24, ID_ENV_VAL, fm, d));
    p3.push(mk("BUTTON", "添加 / 更新", "Add / Update", BS_PUSHBUTTON | wm::WS_TABSTOP, 0, 602, 197, 100, 26, ID_ENV_ADD, f));
    p3.push(mk("BUTTON", "启停切换", "Toggle", BS_PUSHBUTTON | wm::WS_TABSTOP, 0, 710, 197, 94, 26, ID_ENV_TOGGLE, f));
    p3.push(mk("BUTTON", "删除选中", "Remove", BS_PUSHBUTTON | wm::WS_TABSTOP, 0, 812, 197, 86, 26, ID_ENV_DEL, f));

    p3.push(create_child(
        h,
        "LISTBOX",
        "",
        wm::WS_TABSTOP | wm::WS_VSCROLL | LBS_NOTIFY | LBS_NOINTEGRALHEIGHT,
        wm::WS_EX_CLIENTEDGE,
        42,
        234,
        856,
        142,
        ID_ENV_LIST,
        fm,
        d,
    ));

    p3.push(mk(
        "BUTTON",
        "最终生效环境变量实时预览（只读）",
        "Effective Launch Environment Preview (Read-Only)",
        BS_GROUPBOX,
        0,
        26,
        396,
        888,
        196,
        0,
        fb,
    ));
    p3.push(create_child(
        h,
        "EDIT",
        "",
        wm::WS_TABSTOP | wm::WS_VSCROLL | ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL,
        wm::WS_EX_CLIENTEDGE,
        42,
        422,
        856,
        158,
        ID_ENV_PREVIEW,
        fm,
        d,
    ));

    // ---- Page 4: Hidden Engine Graphics Settings (All 88 settings in `settings.ini`) ----
    let p4 = &mut st.pages[4];
    p4.push(mk(
        "BUTTON",
        "隐藏画质预设与 settings.ini 管理（兼容 Larp 格式与全部 88 项引擎参数）",
        "Hidden Quality Preset & settings.ini Manager (Larp-Compatible, All 88 Engine Settings)",
        BS_GROUPBOX,
        0,
        26,
        90,
        888,
        96,
        0,
        fb,
    ));
    p4.push(mk("STATIC", "全局预设：", "Global Preset:", SS_LEFT, 0, 42, 119, 104, 20, 0, f));
    p4.push(create_child(
        h,
        "COMBOBOX",
        "",
        wm::WS_TABSTOP | CBS_DROPDOWNLIST | wm::WS_VSCROLL,
        0,
        148,
        115,
        248,
        180,
        ID_GFX_PRESET,
        f,
        d,
    ));
    p4.push(mk(
        "BUTTON",
        "写入 settings.ini",
        "Write to INI",
        BS_PUSHBUTTON | wm::WS_TABSTOP,
        0,
        404,
        114,
        136,
        26,
        ID_GFX_APPLY_PRESET,
        f,
    ));
    p4.push(mk(
        "BUTTON",
        "编辑 INI...",
        "Open INI...",
        BS_PUSHBUTTON | wm::WS_TABSTOP,
        0,
        548,
        114,
        104,
        26,
        ID_GFX_OPEN_INI,
        f,
    ));
    p4.push(mk(
        "BUTTON",
        "导入 Larp INI",
        "Import Larp",
        BS_PUSHBUTTON | wm::WS_TABSTOP,
        0,
        660,
        114,
        116,
        26,
        ID_GFX_IMPORT_LARP,
        f,
    ));
    p4.push(mk(
        "BUTTON",
        "全部恢复默认",
        "Reset All",
        BS_PUSHBUTTON | wm::WS_TABSTOP,
        0,
        784,
        114,
        116,
        26,
        ID_GFX_RESET_INI,
        f,
    ));
    p4.push(create_child(
        h,
        "STATIC",
        "",
        SS_LEFT | SS_NOPREFIX | SS_ENDELLIPSIS,
        0,
        42,
        155,
        584,
        20,
        ID_GFX_STATUS,
        f,
        d,
    ));
    p4.push(mk(
        "BUTTON",
        "允许 F6 热重载 Reset 项（实验）",
        "Allow F6 Live Reset (Exp.)",
        BS_AUTOCHECKBOX | wm::WS_TABSTOP,
        0,
        634,
        152,
        266,
        24,
        ID_GFX_LIVE_RESET,
        f,
    ));

    // Bottom full 88-setting browser & inspector
    p4.push(mk(
        "BUTTON",
        "全部 88 项引擎隐藏画质浏览与编辑（修改实时写入 settings.ini · 双击行可快速切换 · 游戏内按 F6 热重载）",
        "All 88 Hidden Engine Settings (Auto-Saved to settings.ini · Double-Click Row to Cycle · Press F6 In-Game)",
        BS_GROUPBOX,
        0,
        26,
        194,
        888,
        398,
        0,
        fb,
    ));
    p4.push(mk("STATIC", "分类：", "Cat:", SS_LEFT, 0, 40, 224, 46, 20, 0, f));
    p4.push(create_child(
        h,
        "COMBOBOX",
        "",
        wm::WS_TABSTOP | CBS_DROPDOWNLIST | wm::WS_VSCROLL,
        0,
        88,
        220,
        228,
        260,
        ID_GFX_FILTER,
        f,
        d,
    ));
    p4.push(mk("STATIC", "搜索：", "Find:", SS_LEFT, 0, 326, 224, 46, 20, 0, f));
    p4.push(create_child(
        h,
        "EDIT",
        "",
        wm::WS_TABSTOP | ES_AUTOHSCROLL,
        wm::WS_EX_CLIENTEDGE,
        374,
        220,
        234,
        24,
        ID_GFX_SEARCH,
        f,
        d,
    ));
    p4.push(mk(
        "BUTTON",
        "清除筛选",
        "Clear",
        BS_PUSHBUTTON | wm::WS_TABSTOP,
        0,
        616,
        219,
        84,
        26,
        ID_GFX_CLEAR_FILTER,
        f,
    ));
    p4.push(create_child(
        h,
        "STATIC",
        "",
        SS_RIGHT,
        0,
        708,
        224,
        192,
        20,
        ID_GFX_FILTER_COUNT,
        f,
        d,
    ));

    // Left pane: scrollable 88-setting ListBox
    p4.push(create_child(
        h,
        "LISTBOX",
        "",
        wm::WS_TABSTOP | wm::WS_VSCROLL | LBS_NOTIFY | LBS_NOINTEGRALHEIGHT,
        wm::WS_EX_CLIENTEDGE,
        40,
        254,
        516,
        322,
        ID_GFX_LIST,
        f,
        d,
    ));

    // Right pane: Selected Setting Inspector & Batch Category Controls
    p4.push(mk(
        "BUTTON",
        "当前选中项配置与说明",
        "Selected Setting Editor",
        BS_GROUPBOX,
        0,
        568,
        250,
        332,
        326,
        0,
        fb,
    ));
    p4.push(create_child(
        h,
        "STATIC",
        "",
        SS_LEFT | SS_NOPREFIX | SS_ENDELLIPSIS,
        0,
        582,
        274,
        304,
        22,
        ID_GFX_SEL_TITLE,
        fb,
        d,
    ));
    p4.push(create_child(
        h,
        "STATIC",
        "",
        SS_LEFT | SS_NOPREFIX,
        0,
        582,
        298,
        304,
        32,
        ID_GFX_SEL_META,
        fm,
        d,
    ));
    p4.push(create_child(
        h,
        "STATIC",
        "",
        SS_LEFT | SS_NOPREFIX,
        0,
        582,
        332,
        304,
        46,
        ID_GFX_SEL_TIMING,
        f,
        d,
    ));
    p4.push(create_child(
        h,
        "STATIC",
        "",
        SS_LEFT | SS_NOPREFIX,
        0,
        582,
        380,
        304,
        46,
        ID_GFX_SEL_ABOUT,
        f,
        d,
    ));
    p4.push(mk("STATIC", "当前值：", "Value:", SS_LEFT, 0, 582, 434, 68, 20, 0, f));
    p4.push(create_child(
        h,
        "COMBOBOX",
        "",
        wm::WS_TABSTOP | CBS_DROPDOWNLIST | wm::WS_VSCROLL,
        0,
        652,
        430,
        234,
        220,
        ID_GFX_SEL_VALUE,
        f,
        d,
    ));
    p4.push(mk(
        "BUTTON",
        "← 上一档",
        "< Prev",
        BS_PUSHBUTTON | wm::WS_TABSTOP,
        0,
        582,
        466,
        94,
        26,
        ID_GFX_SEL_PREV,
        f,
    ));
    p4.push(mk(
        "BUTTON",
        "下一档 →",
        "Next >",
        BS_PUSHBUTTON | wm::WS_TABSTOP,
        0,
        684,
        466,
        94,
        26,
        ID_GFX_SEL_NEXT,
        f,
    ));
    p4.push(mk(
        "BUTTON",
        "恢复默认",
        "Default",
        BS_PUSHBUTTON | wm::WS_TABSTOP,
        0,
        786,
        466,
        100,
        26,
        ID_GFX_SEL_RESET,
        f,
    ));
    p4.push(mk(
        "STATIC",
        "批量设置当前列表可见项（自动纠偏反向项）：",
        "Batch-Set Filtered Items (Inverted-Safe):",
        SS_LEFT,
        0,
        582,
        504,
        304,
        20,
        0,
        f,
    ));
    p4.push(mk(
        "BUTTON",
        "性能",
        "Perf",
        BS_PUSHBUTTON | wm::WS_TABSTOP,
        0,
        582,
        530,
        70,
        26,
        ID_GFX_BATCH_PERF,
        f,
    ));
    p4.push(mk(
        "BUTTON",
        "高",
        "High",
        BS_PUSHBUTTON | wm::WS_TABSTOP,
        0,
        660,
        530,
        70,
        26,
        ID_GFX_BATCH_HIGH,
        f,
    ));
    p4.push(mk(
        "BUTTON",
        "极致",
        "Ultra",
        BS_PUSHBUTTON | wm::WS_TABSTOP,
        0,
        738,
        530,
        70,
        26,
        ID_GFX_BATCH_ULTRA,
        f,
    ));
    p4.push(mk(
        "BUTTON",
        "默认",
        "Reset",
        BS_PUSHBUTTON | wm::WS_TABSTOP,
        0,
        816,
        530,
        70,
        26,
        ID_GFX_BATCH_DEFAULT,
        f,
    ));

    // ---- Persistent Footer Bar ----
    mk("BUTTON", "预热着色器 ▾", "Preload Shaders ▾", BS_PUSHBUTTON | wm::WS_TABSTOP, 0, 16, 624, 152, 34, ID_BTN_PRELOAD, f);
    mk("BUTTON", "下载 D3D12", "Get D3D12", BS_PUSHBUTTON | wm::WS_TABSTOP, 0, 176, 624, 108, 34, ID_BTN_GET_D3D12, f);
    mk("BUTTON", "打开配置目录", "Open Data Dir", BS_PUSHBUTTON | wm::WS_TABSTOP, 0, 292, 624, 114, 34, ID_BTN_OPEN_DIR, f);
    mk("BUTTON", "恢复默认", "Reset", BS_PUSHBUTTON | wm::WS_TABSTOP, 0, 414, 624, 92, 34, ID_BTN_RESET, f);

    mk("BUTTON", "保存配置", "Save Config", BS_PUSHBUTTON | wm::WS_TABSTOP, 0, 648, 624, 116, 34, ID_BTN_SAVE, f);
    mk("BUTTON", "▶ 启动游戏", "▶ Launch Game", BS_PUSHBUTTON | wm::WS_TABSTOP, 0, 774, 624, 154, 34, ID_BTN_LAUNCH, fb);
}

/// Opens the native Windows GUI launcher and runs its Win32 message loop.
pub(crate) fn run(config_override: Option<PathBuf>) -> Result<()> {
    // SAFETY: enabling Per-Monitor V2 DPI awareness and STA COM once at GUI start.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(std::ptr::null_mut(), COINIT_APARTMENTTHREADED);
        let icc = InitCommonControlsEx {
            size: size_of::<InitCommonControlsEx>() as u32,
            icc: ICC_TAB_CLASSES | ICC_STANDARD_CLASSES,
        };
        InitCommonControlsEx(&icc);
    }

    let config_path = match config_override {
        Some(p) => p,
        None => LauncherConfig::default_path()?,
    };
    let mut cfg = LauncherConfig::load_or_default(&config_path);
    let program_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_default();
    if cfg.game_exe.is_empty() {
        let beside = program_dir.join("game_scarlett_master.exe");
        if beside.is_file() {
            cfg.game_exe = beside.to_string_lossy().into_owned();
        }
    }

    let mut adapters = vec![(
        String::new(),
        tr(
            cfg.language,
            "自动选择（主显示器 / 最大显存独显）",
            "Auto (Primary / Max-VRAM GPU)",
        )
        .to_owned(),
    )];
    for (name, vram) in victory_hle::streamline::enumerate_adapters() {
        let gb = (vram + (512 << 20)) >> 30;
        adapters.push((name.clone(), format!("{name} ({gb} GB)")));
    }
    let logical_cores = std::thread::available_parallelism()
        .map_or(16, |n| n.get())
        .clamp(4, 32);

    let main_cls = wide("VictoryLauncherWindow");
    let preview_cls = wide("VictoryHudPreview");
    // SAFETY: registering our two local Win32 window classes for this process.
    let (hinstance, brush_bg, brush_card) = unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let brush_bg = CreateSolidBrush(rgb(245, 247, 250));
        let brush_card = CreateSolidBrush(rgb(255, 255, 255));
        let arrow = wm::LoadCursorW(std::ptr::null_mut(), wm::IDC_ARROW);

        let wc_main = wm::WNDCLASSEXW {
            cbSize: size_of::<wm::WNDCLASSEXW>() as u32,
            style: wm::CS_HREDRAW | wm::CS_VREDRAW,
            lpfnWndProc: Some(main_wnd_proc),
            hInstance: hinstance,
            hCursor: arrow,
            hbrBackground: brush_bg,
            lpszClassName: main_cls.as_ptr(),
            ..std::mem::zeroed()
        };
        wm::RegisterClassExW(&wc_main);

        let wc_preview = wm::WNDCLASSEXW {
            cbSize: size_of::<wm::WNDCLASSEXW>() as u32,
            style: wm::CS_HREDRAW | wm::CS_VREDRAW,
            lpfnWndProc: Some(preview_wnd_proc),
            hInstance: hinstance,
            hCursor: arrow,
            hbrBackground: std::ptr::null_mut(),
            lpszClassName: preview_cls.as_ptr(),
            ..std::mem::zeroed()
        };
        wm::RegisterClassExW(&wc_preview);
        (hinstance, brush_bg, brush_card)
    };

    let title = wide(tr(
        cfg.language,
        "VIctory Launcher — 原生启动器与性能 HUD 配置",
        "VIctory Launcher — Native Launcher & Performance HUD",
    ));
    let style = wm::WS_OVERLAPPED | wm::WS_CAPTION | wm::WS_SYSMENU | wm::WS_MINIMIZEBOX;
    // Create at initial size, then query true monitor DPI and centre cleanly.
    // SAFETY: creating our top-level launcher window with registered class.
    let hwnd = unsafe {
        wm::CreateWindowExW(
            0,
            main_cls.as_ptr(),
            title.as_ptr(),
            style,
            wm::CW_USEDEFAULT,
            wm::CW_USEDEFAULT,
            960,
            720,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        )
    };
    anyhow::ensure!(!hwnd.is_null(), "creating launcher window failed");

    // SAFETY: computing DPI-scaled outer window frame and creating crisp UI fonts.
    let (dpi, font_ui, font_bold, font_mono) = unsafe {
        let dpi = GetDpiForWindow(hwnd).max(96);
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: scale(940, dpi),
            bottom: scale(674, dpi),
        };
        wm::AdjustWindowRectEx(&mut rect, style, 0, 0);
        let win_w = rect.right - rect.left;
        let win_h = rect.bottom - rect.top;
        let scr_w = wm::GetSystemMetrics(wm::SM_CXSCREEN);
        let scr_h = wm::GetSystemMetrics(wm::SM_CYSCREEN);
        let wx = ((scr_w - win_w) / 2).max(20);
        let wy = ((scr_h - win_h) / 2).max(20);
        wm::SetWindowPos(hwnd, std::ptr::null_mut(), wx, wy, win_w, win_h, wm::SWP_NOZORDER);

        let face_ui = wide("Microsoft YaHei UI");
        let face_mono = wide("Consolas");
        let h_ui = -scale(14, dpi);
        let h_mono = -scale(13, dpi);
        let font_ui = CreateFontW(h_ui, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, face_ui.as_ptr());
        let font_bold = CreateFontW(h_ui, 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, 5, 0, face_ui.as_ptr());
        let font_mono = CreateFontW(h_mono, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, face_mono.as_ptr());
        (dpi, font_ui, font_bold, font_mono)
    };

    BG_BRUSH.with(|c| c.set(brush_bg));
    UI_FONT.with(|c| c.set(font_ui));
    UI_DPI.with(|c| c.set(dpi));

    let mut st = LauncherState {
        hwnd,
        dpi,
        font_ui,
        font_bold,
        font_mono,
        brush_bg,
        brush_card,
        config_path,
        program_dir,
        cfg,
        adapters,
        logical_cores,
        tab: std::ptr::null_mut(),
        status_label: std::ptr::null_mut(),
        summary_label: std::ptr::null_mut(),
        preview_hwnd: std::ptr::null_mut(),
        pages: Default::default(),
        i18n_ctrls: Vec::new(),
        current_page: 0,
        gfx_ini: IniFile::default_template(),
        gfx_ini_path: None,
        gfx_filter: GfxFilter::All,
        gfx_search: String::new(),
        gfx_filtered: Vec::new(),
        gfx_selected_setting: None,
    };
    {
        let _init_guard = SuppressGuard::enter();
        build_controls(&mut st);
        st.sync_ui_from_cfg();
        st.show_page(0);
    }

    STATE.with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            *slot = Some(st);
        }
    });

    // SAFETY: standard Win32 message loop until WM_QUIT, followed by COM cleanup.
    unsafe {
        wm::ShowWindow(hwnd, wm::SW_SHOWNORMAL);
        let mut msg: wm::MSG = std::mem::zeroed();
        while wm::GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            if wm::IsDialogMessageW(hwnd, &msg) == 0 {
                wm::TranslateMessage(&msg);
                wm::DispatchMessageW(&msg);
            }
        }
        CoUninitialize();
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/launcher.rs"]
mod tests;
