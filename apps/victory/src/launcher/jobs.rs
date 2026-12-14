//! Background work stays off the window thread. Spawn is not success: wait for
//! exit, re-read the actual candidate and verify the component before offering
//! activation. Cancellation owns the whole downloader process tree (including
//! PowerShell and curl), never just the launcher helper process.
//! https://learn.microsoft.com/windows/win32/procthread/job-objects

use super::*;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::windows::{io::AsRawHandle, process::CommandExt};
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    mpsc,
};
use std::time::Duration;
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE},
    System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
        TerminateJobObject,
    },
};

use crate::play::NVIDIA;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Component {
    Nvidia,
    Mfg,
    Amd,
    D3d,
    Scan,
    Clear,
    Preload,
}

impl Component {
    pub fn name(self, lang: UiLanguage) -> &'static str {
        match self {
            Self::Nvidia => "NVIDIA DLSS · FG / MFG",
            Self::Mfg => "MFG Unlocker",
            Self::Amd => "AMD FidelityFX",
            Self::D3d => "Direct3D 12",
            Self::Scan => tr(lang, "组件检查", "Component scan"),
            Self::Clear => tr(lang, "清理缓存", "Clear cache"),
            Self::Preload => tr(lang, "预热着色器", "Preload"),
        }
    }
    fn cli(self) -> &'static str {
        match self {
            Self::Nvidia => "get-dlss",
            Self::Mfg => "get-mfg",
            Self::Amd => "get-fsr",
            Self::D3d => "get-d3d12",
            _ => "",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Health {
    #[default]
    Unknown,
    Missing,
    Bad,
    Verified,
}

#[derive(Default)]
pub(super) struct Inventory {
    pub nvidia: Health,
    pub files: usize,
    pub native_notes: Vec<String>,
    pub mfg: Health,
    pub mfg_reason: String,
    pub amd: bool,
    pub d3d: bool,
    pub cache: u64,
}

impl Inventory {
    pub fn scan(cfg: &LauncherConfig, program: &Path) -> Result<Self> {
        let home = cfg.effective_home_dir()?;
        victory_core::ensure_outside_repo(&home)?;
        let cache = cfg.effective_cache_dir()?;
        victory_core::ensure_outside_repo(&cache)?;
        let mut inv = Self {
            d3d: program.join("D3D12").join("D3D12Core.dll").is_file(),
            amd: play::fidelityfx_dir(program, Some(&home)).is_some(),
            ..Self::default()
        };
        let dir = play::streamline_dir(program, Some(&home))
            .unwrap_or_else(|| home.join("nvidia-sdk/Streamline/bin/x64"));
        for name in NVIDIA {
            let file = dir.join(name);
            if !file.is_file() {
                inv.native_notes.push(format!("– {name}"));
            } else if victory_hle::streamline::verify_signature(&file).is_err() {
                inv.native_notes.push(format!("! {name}"));
            } else {
                inv.files += 1;
            }
        }
        inv.nvidia = if inv.files == NVIDIA.len() {
            Health::Verified
        } else if inv.native_notes.iter().all(|s| s.starts_with('–')) && inv.files == 0 {
            Health::Missing
        } else {
            Health::Bad
        };
        let module = home.join("mfg-unlocker").join(play::MFG_DLL);
        inv.mfg = if !module.is_file() {
            Health::Missing
        } else if let Err(err) = play::checked_mfg(&module) {
            inv.mfg_reason = err.to_string();
            Health::Bad
        } else {
            Health::Verified
        };
        inv.cache = play::shader_cache_bytes(&cache);
        Ok(inv)
    }

    fn ready(&self, component: Component) -> bool {
        match component {
            Component::Mfg => self.mfg == Health::Verified,
            Component::Nvidia => self.nvidia == Health::Verified,
            Component::D3d => self.d3d,
            Component::Amd => self.amd,
            _ => true,
        }
    }
}

pub(super) struct Running {
    pub process: Child,
    pub link: session::Link,
    pub trainer: bool,
    pub snapshot: [u32; 6],
}

struct ProcessGroup(HANDLE);
impl ProcessGroup {
    fn attach(child: &Child) -> Result<Self> {
        // SAFETY: job attributes and the optional name are null. The child
        // still waits for our gate byte, so cannot have started any helpers.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(std::io::Error::last_os_error().into());
            }
            let group = Self(job);
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            ) == 0
                || AssignProcessToJobObject(job, child.as_raw_handle()) == 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(group)
        }
    }

    fn cancel(&self) {
        // SAFETY: the job contains only the helper we created and its children.
        unsafe {
            TerminateJobObject(self.0, 1);
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        // SAFETY: this is the sole owner of this job handle.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

#[derive(Default)]
struct Progress {
    bytes: AtomicU64,
    checking: AtomicBool,
    cancel: AtomicBool,
}

pub(super) struct Job {
    pub what: Component,
    progress: Arc<Progress>,
    rx: mpsc::Receiver<Result<Inventory>>,
    last: String,
}

pub(super) fn clean_command() -> Result<Command> {
    let mut cmd = Command::new(std::env::current_exe()?);
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().get(..8).is_some_and(|prefix| prefix.eq_ignore_ascii_case("VICTORY_")) {
            cmd.env_remove(k);
        }
    }
    Ok(cmd)
}

pub(super) fn mfg_version() -> &'static str {
    play::pin(play::FETCH_MFG, "$version").unwrap_or("?")
}

fn fetch(component: Component, home: &Path, progress: &Progress) -> Result<()> {
    victory_core::ensure_outside_repo(home)?;
    let mut child = clean_command()?
        .arg(component.cli())
        .env("VICTORY_HOME", home)
        .env("VICTORY_FETCH_GATE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .creation_flags(0x0800_0000)
        .spawn()?;
    let group = ProcessGroup::attach(&child).context("creating cancellable component job")?;
    let stderr = child.stderr.take().context("missing helper diagnostics")?;
    let output = std::thread::Builder::new().name("victory-fetch-output".into()).spawn(move || {
        let mut log = Vec::new();
        let mut reader = stderr;
        let mut buffer = [0; 2048];
        while let Ok(n) = reader.read(&mut buffer) {
            if n == 0 {
                break;
            }
            if log.len() + n > 8192 {
                log.clear();
            }
            log.extend_from_slice(&buffer[..n]);
        }
        String::from_utf8_lossy(&log).into_owned()
    })?;
    child.stdin.take().context("missing start gate")?.write_all(&[1])?;
    let dir = home.join("mfg-unlocker");
    let part = dir.join(format!("MFGUnlocker-v{}.zip.part", mfg_version()));
    let cancelled = loop {
        if let Some(result) = child.try_wait()? {
            let tail = output.join().unwrap_or_default();
            ensure!(result.success(), "{}: {} · {}", component.cli(), result, tail.trim());
            break false;
        }
        if progress.cancel.load(Relaxed) {
            group.cancel();
            let _ = child.wait();
            let _ = output.join();
            break true;
        }
        if component == Component::Mfg {
            if let Ok(meta) = part.metadata() {
                progress.bytes.store(meta.len(), Relaxed);
            }
            if dir.join("MFGUnlocker.dll.part").exists() {
                progress.checking.store(true, Relaxed);
            }
        }
        std::thread::sleep(Duration::from_millis(80));
    };
    ensure!(!cancelled, "取消下载 / Download cancelled");
    Ok(())
}

impl Job {
    fn start(
        what: Component,
        cfg: LauncherConfig,
        program: PathBuf,
        args: Option<(Vec<String>, BTreeMap<String, String>)>,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let progress = Arc::new(Progress::default());
        let work = Arc::clone(&progress);
        std::thread::Builder::new().name("victory-launcher-worker".into()).spawn(move || {
            let run = || -> Result<Inventory> {
                match what {
                    Component::Scan => {}
                    Component::Clear => {
                        let cache = cfg.effective_cache_dir()?;
                        victory_core::ensure_outside_repo(&cache)?;
                        let data = cfg.effective_data_dir()?;
                        ensure!(
                            !victory_core::policy::is_within(&data, &cache)?,
                            "unsafe cache location: contains the save folder"
                        );
                        for name in ["shaders", "pipelines"] {
                            let path = cache.join(name);
                            victory_core::ensure_outside_repo(&path)?;
                            ensure!(
                                victory_core::policy::is_within(&path, &cache)?,
                                "refusing to clear a redirected cache directory"
                            );
                            ensure!(
                                cfg.game_exe.is_empty()
                                    || !victory_core::policy::is_within(Path::new(&cfg.game_exe), &path)?,
                                "unsafe cache location: contains the executable"
                            );
                        }
                        play::clear_shaders_in(&cache)?;
                    }
                    Component::Preload => {
                        let (argv, env) = args.context("missing preload settings")?;
                        let code = clean_command()?.args(argv).envs(env).creation_flags(0x0000_0010).status()?;
                        ensure!(code.success(), "preload: {code}");
                    }
                    _ => fetch(what, &cfg.effective_home_dir()?, &work)?,
                }
                work.checking.store(true, Relaxed);
                let inv = Inventory::scan(&cfg, &program)?;
                ensure!(inv.ready(what), "{}: post-install check failed", what.cli());
                Ok(inv)
            };
            let _ = tx.send(run());
        })?;
        Ok(Self { what, progress, rx, last: String::new() })
    }

    pub fn cancellable(&self) -> bool {
        !self.what.cli().is_empty() && !self.progress.checking.load(Relaxed)
    }

    pub fn text(&self, lang: UiLanguage) -> String {
        let status = if self.progress.cancel.load(Relaxed) {
            tr(lang, "正在取消", "Cancelling")
        } else if self.what == Component::Scan || self.progress.checking.load(Relaxed) {
            tr(lang, "正在校验", "Verifying")
        } else if matches!(self.what, Component::Clear | Component::Preload) {
            tr(lang, "进行中", "In progress")
        } else {
            tr(lang, "下载中", "Downloading")
        };
        let n = self.progress.bytes.load(Relaxed);
        let bytes = if n > 0 { format!(" · {:.2} MiB", n as f64 / 1048576.0) } else { String::new() };
        format!("{} · {status}{bytes}", self.what.name(lang))
    }

    pub fn cancel(&self) {
        self.progress.cancel.store(true, Relaxed);
    }
}

impl App {
    pub(super) fn begin(&mut self, what: Component, scope: Option<PreloadScope>) -> Result<()> {
        ensure!(self.job.is_none(), "已有任务 / Job already running");
        ensure!(self.running.is_none() || what == Component::Scan, "请先退出游戏 / Exit the game first");
        let args = if let Some(scope) = scope {
            let exe = self.cfg.validate_for_launch()?;
            let folder = exe.parent().context("no title folder")?;
            let mut env = self.env();
            env.remove("VICTORY_TRAINER");
            env.remove("VICTORY_MFG_UNLOCKER");
            Some((build_preload_args(&folder.to_string_lossy(), scope), env))
        } else {
            None
        };
        self.job = Some(Job::start(what, self.cfg.clone(), self.program.clone(), args)?);
        if self.failed_job == Some(what) {
            self.failed_job = None;
        }
        self.note("");
        Ok(())
    }

    pub(super) fn tick(&mut self) -> bool {
        let mut repaint = false;
        if let Some(job) = self.job.as_mut() {
            let now = job.text(self.cfg.language);
            if now != job.last {
                job.last = now;
                repaint = true;
            }
            let what = job.what;
            let done = match job.rx.try_recv() {
                Ok(r) => Some(r),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(anyhow::anyhow!("worker stopped"))),
                Err(mpsc::TryRecvError::Empty) => None,
            };
            if let Some(result) = done {
                let cancelled = job.progress.cancel.load(Relaxed);
                self.job = None;
                match result {
                    Ok(inv) => {
                        if self.failed_job.is_some_and(|what| inv.ready(what)) {
                            self.failed_job = None;
                        }
                        self.inventory = inv;
                        if what != Component::Scan {
                            self.note(format!("{} · {}", what.name(self.cfg.language), self.t("已完成", "Done")));
                        }
                    }
                    Err(e) => {
                        if !cancelled && !what.cli().is_empty() {
                            self.failed_job = Some(what);
                        }
                        if what != Component::Scan {
                            let _ = self.begin(Component::Scan, None);
                        }
                        self.fail(e);
                    }
                }
                repaint = true;
            }
        }
        if let Some(game) = self.running.as_mut() {
            match game.process.try_wait() {
                Ok(Some(status)) => {
                    let menu = game.link.page().snapshot()[5];
                    self.running = None;
                    if matches!(menu, session::FAILED | session::REJECTED) {
                        self.fail(anyhow::anyhow!(if menu == session::REJECTED {
                            self.t("修改器不支持此游戏版本，可用启动菜单仅本次跳过。", "Unsupported trainer build. Use Play → Skip trainer this time.")
                        } else if pack::ON_DEMAND {
                            self.t("修改器启动失败。检查网络，运行 trainer-check --prepare，或仅本次跳过。", "Trainer failed. Check network, run trainer-check --prepare or skip once.")
                        } else {
                            self.t("原版修改器启动失败。关闭其他实例或仅本次跳过。", "Trainer failed. Close other instances or skip it this time.")
                        }));
                    } else if status.success() {
                        self.note(self.t("游戏已退出", "Game exited"));
                    } else {
                        self.fail(anyhow::anyhow!("{}: {status}", self.t("游戏退出", "Game exited")));
                    }
                    repaint = true;
                }
                Ok(None) => {
                    let snapshot = game.link.page().snapshot();
                    if snapshot != game.snapshot {
                        game.snapshot = snapshot;
                        repaint = true;
                    }
                }
                Err(err) => {
                    self.fail(err.into());
                }
            }
        }
        repaint
    }
}

#[cfg(test)]
#[path = "../../tests/unit/launcher/jobs.rs"]
mod tests;
