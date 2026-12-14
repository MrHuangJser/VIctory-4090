//! Per-launch receipts. A short lived, anonymous-to-the-user mapping belongs
//! to just the GUI and its child. Neither key presses nor requests become files.
//! No readback from a previous run; a failed launch can't look like success.
//! https://learn.microsoft.com/windows/win32/memory/creating-named-shared-memory

use std::ptr::null;
use std::sync::OnceLock;
use std::sync::atomic::{
    AtomicU32,
    Ordering::{Acquire, Release},
};

use anyhow::{Result, ensure};
use victory_core::launcher_config::TrainerSettings;
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, INVALID_HANDLE_VALUE},
    System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW,
        PAGE_READWRITE, UnmapViewOfFile,
    },
};

pub(crate) const ENV: &str = "VICTORY_LAUNCH_SESSION";
const PREFIX: &str = "Local\\VIctory.Night.2.";
pub(crate) const SKIPPED: u32 = 1;
pub(crate) const LOADED: u32 = 2;
pub(crate) const MISSING: u32 = 3;
pub(crate) const REJECTED: u32 = 4;
pub(crate) const FAILED: u32 = 5;
pub(crate) const HOST_ONLY: u32 = 6;
pub(crate) const STARTED: u32 = 7;
pub(crate) const GAMMA: [Option<u8>; 7] = [None, Some(10), Some(13), Some(15), Some(18), Some(22), Some(26)];
pub(crate) const BLUR: [Option<u8>; 7] = [None, Some(25), Some(50), Some(75), Some(100), Some(150), Some(200)];

/// Never store pointers, enum discriminants, paths, actions or unbounded
/// lengths here. Every shared value has a valid zero representation.
#[repr(C)]
#[derive(Default)]
pub(crate) struct Page {
    pub mfg: AtomicU32,
    pub load_error: AtomicU32,
    pub presented: AtomicU32,
    pub trainer: AtomicU32,
    pub controls: AtomicU32,
    // Script readiness is not the status of the independent host panel.
    pub menu: AtomicU32,
}

pub(crate) struct Link {
    name: String,
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

// SAFETY: the two handles are owned, not thread-affine. Only atomics are shared.
unsafe impl Send for Link {}
// SAFETY: no mutable references escape; Drop requires exclusive ownership.
unsafe impl Sync for Link {}

impl Link {
    pub fn create(trainer: TrainerSettings) -> Result<Self> {
        use std::hash::{BuildHasher, RandomState};
        let seed = RandomState::new().hash_one((std::process::id(), std::time::Instant::now()));
        let link = Self::open(format!("{PREFIX}{}.{seed:016x}", std::process::id()), true)?;
        link.page().controls.store(pack(trainer), Release);
        Ok(link)
    }

    fn open(name: String, create: bool) -> Result<Self> {
        ensure!(
            name.starts_with(PREFIX)
                && name.len() <= 96
                && name[PREFIX.len()..].bytes().all(|c| c.is_ascii_hexdigit() || c == b'.'),
            "invalid launcher session"
        );
        let wide: Vec<_> = name.encode_utf16().chain([0]).collect();
        let len = size_of::<Page>();
        // SAFETY: the private name is NUL terminated, storage is pagefile-backed
        // and Windows maps at least len bytes on a successful MapViewOfFile.
        unsafe {
            let handle = if create {
                let h = CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    null(),
                    PAGE_READWRITE,
                    0,
                    len as u32,
                    wide.as_ptr(),
                );
                if !h.is_null() && GetLastError() == ERROR_ALREADY_EXISTS {
                    CloseHandle(h);
                    anyhow::bail!("launcher session name already in use");
                }
                h
            } else {
                OpenFileMappingW(FILE_MAP_WRITE, 0, wide.as_ptr())
            };
            if handle.is_null() {
                return Err(std::io::Error::last_os_error().into());
            }
            let view = MapViewOfFile(handle, FILE_MAP_WRITE, 0, 0, len);
            if view.Value.is_null() {
                let err = std::io::Error::last_os_error();
                CloseHandle(handle);
                return Err(err.into());
            }
            Ok(Self { name, handle, view })
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn page(&self) -> &Page {
        // SAFETY: the view is page-aligned, live for the lifetime of self and
        // the mapping contains only naturally aligned zero-valid AtomicU32s.
        unsafe { &*self.view.Value.cast::<Page>() }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        // SAFETY: both resources were created and are owned solely by Self.
        unsafe {
            UnmapViewOfFile(self.view);
            CloseHandle(self.handle);
        }
    }
}

pub(crate) fn child() -> Option<&'static Page> {
    static LINK: OnceLock<Option<Link>> = OnceLock::new();
    LINK.get_or_init(|| Link::open(std::env::var(ENV).ok()?, false).ok()).as_ref().map(Link::page)
}

pub(crate) fn report(status: u32, error: u32) {
    if let Some(page) = child() {
        page.load_error.store(error, Release);
        page.mfg.store(status, Release);
    }
}

pub(crate) fn pack(t: TrainerSettings) -> u32 {
    let index = |choices: &[Option<u8>], x| choices.iter().position(|v| *v == x).unwrap_or(0) as u8;
    u32::from_le_bytes([
        t.movement.clamp(25, 100),
        t.throttle.clamp(25, 100),
        t.look.clamp(25, 200),
        u8::from(t.quiet_pad)
            | (u8::from(t.free_look) << 1)
            | index(&GAMMA, t.scene_gamma) << 2
            | index(&BLUR, t.blur_percent) << 5,
    ])
}

pub(crate) fn unpack(settings: &mut TrainerSettings, word: u32) {
    let [movement, throttle, look, flags] = word.to_le_bytes();
    settings.movement = movement.clamp(25, 100);
    settings.throttle = throttle.clamp(25, 100);
    settings.look = look.clamp(25, 200);
    settings.quiet_pad = flags & 1 != 0;
    settings.free_look = flags & 2 != 0;
    settings.scene_gamma = GAMMA.get(((flags >> 2) & 7) as usize).copied().flatten();
    settings.blur_percent = BLUR.get((flags >> 5) as usize).copied().flatten();
}

impl Page {
    pub fn snapshot(&self) -> [u32; 6] {
        [&self.mfg, &self.load_error, &self.presented, &self.trainer, &self.controls, &self.menu]
            .map(|word| word.load(Acquire))
    }
}

#[cfg(test)]
#[path = "../tests/unit/session.rs"]
mod tests;
