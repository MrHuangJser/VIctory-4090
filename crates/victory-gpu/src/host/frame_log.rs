//! Per-frame CSV logging: compact benchmark log (`VICTORY_BENCH_CSV`) and
//! opt-in FrameView/ViceMon-compatible telemetry export (`VICTORY_FRAME_CSV`).

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

pub(super) struct FrameLog {
    file: BufWriter<File>,
    start: Instant,
    last: Instant,
    drawn: u64,
    frame: u64,
}

impl FrameLog {
    pub(super) fn open(now: Instant, drawn: u64) -> Option<Self> {
        let path = std::env::var_os("VICTORY_BENCH_CSV")?;
        let path = Path::new(&path);
        Self::create(path, now, drawn)
            .inspect_err(|error| {
                tracing::warn!(path = %path.display(), %error, "cannot create frame CSV");
            })
            .ok()
    }

    fn create(path: &Path, now: Instant, drawn: u64) -> io::Result<Self> {
        let mut file = BufWriter::new(File::create_new(path)?);
        writeln!(file, "frame,elapsed_ms,frame_ms,draws")?;
        Ok(Self {
            file,
            start: now,
            last: now,
            drawn,
            frame: 0,
        })
    }

    pub(super) fn present(&mut self, now: Instant, drawn: u64) -> io::Result<()> {
        self.frame += 1;
        let elapsed = now.duration_since(self.start).as_secs_f64() * 1000.0;
        let ms = now.duration_since(self.last).as_secs_f64() * 1000.0;
        writeln!(
            self.file,
            "{},{elapsed:.3},{ms:.3},{}",
            self.frame,
            drawn.saturating_sub(self.drawn)
        )?;
        if self.frame.is_multiple_of(16) {
            self.file.flush()?;
        }
        self.last = now;
        self.drawn = drawn;
        Ok(())
    }
}

/// Opt-in FrameView / ViceMon-compatible per-frame CSV exporter
/// (`VICTORY_FRAME_CSV=1` for `<VICTORY_HOME>/logs/frametimes-<pid>.csv`, or an
/// explicit path outside the repository). Uses 1-Hz cached telemetry updated by
/// `Meter` so each `Present()` adds zero D3D12/DXGI syscalls.
pub(super) struct FrameViewCsv {
    file: BufWriter<File>,
    start: Instant,
    last: Instant,
    frame: u64,
    gpu_active_ms: f64,
    cpu_submit_ms: f64,
    vram_used_mb: u64,
    ram_commit_mb: u64,
}

impl FrameViewCsv {
    fn resolve_path(raw: &str, home_dir: Option<&Path>, pid: u32) -> Option<PathBuf> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "0" {
            return None;
        }
        if trimmed == "1" {
            let base = home_dir?.join("logs");
            Some(base.join(format!("frametimes-{pid}.csv")))
        } else {
            Some(PathBuf::from(trimmed))
        }
    }

    pub(super) fn open(now: Instant) -> Option<Self> {
        let raw = std::env::var("VICTORY_FRAME_CSV").ok()?;
        let home = std::env::var_os("VICTORY_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("victory")));
        let path = Self::resolve_path(&raw, home.as_deref(), std::process::id())?;
        if super::recorder::is_inside_repo(&path) {
            tracing::warn!(path = %path.display(), "refused VICTORY_FRAME_CSV inside repo");
            return None;
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match Self::create(&path, now) {
            Ok(csv) => {
                tracing::info!(path = %path.display(), "writing FrameView-compatible frametime CSV (VICTORY_FRAME_CSV)");
                Some(csv)
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "cannot create VICTORY_FRAME_CSV");
                None
            }
        }
    }

    fn create(path: &Path, now: Instant) -> io::Result<Self> {
        let mut file = BufWriter::with_capacity(64 << 10, File::create(path)?);
        writeln!(
            file,
            "TimeInSeconds,MsBetweenPresents,GPUActiveMs,CPUSubmitMs,VRAMUsedMB,RAMCommitMB,FPS"
        )?;
        Ok(Self {
            file,
            start: now,
            last: now,
            frame: 0,
            gpu_active_ms: 0.0,
            cpu_submit_ms: 0.0,
            vram_used_mb: 0,
            ram_commit_mb: 0,
        })
    }

    pub(super) fn update_telemetry(
        &mut self,
        gpu_active_ms: f64,
        cpu_submit_ms: f64,
        vram_used_mb: u64,
        ram_commit_mb: u64,
    ) {
        self.gpu_active_ms = gpu_active_ms;
        self.cpu_submit_ms = cpu_submit_ms;
        self.vram_used_mb = vram_used_mb;
        self.ram_commit_mb = ram_commit_mb;
    }

    pub(super) fn present(&mut self, now: Instant) -> io::Result<()> {
        self.frame += 1;
        let time_s = now.duration_since(self.start).as_secs_f64();
        let dt_ms = now.duration_since(self.last).as_secs_f64() * 1000.0;
        let fps = if dt_ms > 0.001 { 1000.0 / dt_ms } else { 0.0 };
        writeln!(
            self.file,
            "{time_s:.4},{dt_ms:.3},{:.3},{:.3},{},{},{fps:.1}",
            self.gpu_active_ms, self.cpu_submit_ms, self.vram_used_mb, self.ram_commit_mb,
        )?;
        if self.frame.is_multiple_of(60) {
            self.file.flush()?;
        }
        self.last = now;
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/host/frame_log.rs"]
mod tests;
