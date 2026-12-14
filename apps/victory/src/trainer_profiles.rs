//! The public build ships the original trainer, not the title-specific
//! VISE profiles. Resolve just two data files from a verified local copy or
//! a fixed upstream revision. No script, plugin or user-selected URL can be
//! supplied by this path. Both files must pass before publishing the cache.
//! https://github.com/letilav0/VISE/releases/tag/v0.4.0
//! https://learn.microsoft.com/windows/win32/winhttp/option-flags
//! https://learn.microsoft.com/windows/win32/api/winhttp/nf-winhttp-winhttpreaddata

use super::{directory, pin};
use anyhow::{Context, Result, ensure};
use std::ffi::c_void;
use std::io::Read;
use std::path::Path;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Networking::WinHttp::*;
use windows_sys::core::w;

const REVISION: &str = "2f4381534b6f142341bb7283e406e90b96cc3905";

pub(super) struct Profile {
    pub name: &'static str,
    bytes: usize,
    digest: &'static str,
}

pub(super) const PROFILES: &[Profile] = &[
    Profile {
        name: "profiles/1.0.2.1.json",
        bytes: 13697,
        digest: "19816372024532586128ed56390764f89ae736b6770d9daf2b40c143c7dbb086",
    },
    Profile {
        name: "profiles/natives.1.0.2.1.json",
        bytes: 910519,
        digest: "e25d20ad21f30efe3b021715843d44c182b929ced7a357755567f6f148d1bb38",
    },
];

impl Profile {
    fn valid(&self, data: &[u8]) -> bool {
        data.len() == self.bytes && blake3::hash(data).to_hex().as_str() == self.digest
    }

    fn cached(&self, root: &Path) -> Option<Vec<u8>> {
        directory(root).ok()?;
        directory(&root.join("profiles")).ok()?;
        let file = pin(&root.join(self.name)).ok()?;
        let mut data = Vec::new();
        file.take(self.bytes as u64 + 1).read_to_end(&mut data).ok()?;
        self.valid(&data).then_some(data)
    }

    // Upstream source is LF; its Windows release uses CRLF. Compare
    // the actual bytes to the approved Windows file, not just JSON shape.
    fn normalise(&self, source: Vec<u8>) -> Result<Vec<u8>> {
        if self.valid(&source) {
            return Ok(source);
        }
        ensure!(source.len() <= self.bytes, "oversized VISE profile");
        let mut data = Vec::with_capacity(self.bytes);
        for byte in source {
            if byte == b'\n' {
                data.push(b'\r');
            }
            data.push(byte);
        }
        ensure!(self.valid(&data), "VISE profile integrity check failed: {}", self.name);
        Ok(data)
    }
}

pub(super) fn resolve(home: &Path, allow_download: bool) -> Result<Option<Vec<Vec<u8>>>> {
    let mut files = Vec::with_capacity(PROFILES.len());
    for profile in PROFILES {
        let cached = home.join("trainer");
        let current = directory(&cached).ok().and_then(|_| profile.cached(&cached.join("v13")));
        if let Some(data) = current.or_else(|| profile.cached(&home.join("vise-daily"))) {
            files.push(data);
        } else if allow_download {
            println!("trainer        checking VISE 0.4.0 profile from GitHub");
            let source = download(profile).context("getting VISE data; check network access and retry trainer-check --prepare")?;
            files.push(profile.normalise(source)?);
        } else {
            return Ok(None);
        }
    }
    Ok(Some(files))
}

struct Handle(*mut c_void);

impl Handle {
    fn new(raw: *mut c_void) -> Result<Self> {
        if raw.is_null() { return Err(std::io::Error::last_os_error().into()); }
        Ok(Self(raw))
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: each non-null handle is owned once and requests are synchronous.
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

fn success(ok: i32) -> Result<()> {
    if ok == 0 { return Err(std::io::Error::last_os_error().into()); }
    Ok(())
}

fn download(profile: &Profile) -> Result<Vec<u8>> {
    let path: Vec<u16> = format!("/letilav0/VISE/{REVISION}/{}", profile.name)
        .encode_utf16().chain([0]).collect();
    // SAFETY: fixed NUL-terminated UTF-16 arguments, synchronous handles
    // dropped in reverse order, no callbacks, no custom TLS trust policy.
    unsafe {
        let session = Handle::new(WinHttpOpen(
            w!("VIctory/Trainer"), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, null(), null(), 0,
        ))?;
        success(WinHttpSetTimeouts(session.0, 8000, 10000, 10000, 20000))?;
        let host = Handle::new(WinHttpConnect(
            session.0, w!("raw.githubusercontent.com"), INTERNET_DEFAULT_HTTPS_PORT, 0,
        ))?;
        let request = Handle::new(WinHttpOpenRequest(
            host.0, w!("GET"), path.as_ptr(), null(), null(), null(), WINHTTP_FLAG_SECURE,
        ))?;
        let policy = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        success(WinHttpSetOption(request.0, WINHTTP_OPTION_REDIRECT_POLICY,
            (&raw const policy).cast(), size_of::<u32>() as u32))?;
        success(WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0))?;
        success(WinHttpReceiveResponse(request.0, null_mut()))?;
        let mut status = 0u32;
        let mut size = size_of::<u32>() as u32;
        success(WinHttpQueryHeaders(request.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(), (&raw mut status).cast(), &mut size, null_mut()))?;
        ensure!(status == 200, "VISE profile request returned HTTP {status}");
        let mut data = Vec::with_capacity(profile.bytes);
        let mut buf = [0u8; 16384];
        loop {
            let mut n = 0;
            success(WinHttpReadData(request.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut n))?;
            if n == 0 { break; }
            ensure!(data.len() + n as usize <= profile.bytes, "oversized VISE response");
            data.extend_from_slice(&buf[..n as usize]);
        }
        Ok(data)
    }
}

#[cfg(test)]
#[path = "../tests/unit/trainer_profiles.rs"]
mod tests;
