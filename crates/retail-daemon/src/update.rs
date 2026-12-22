//! Updates to new official releases. The daemon checks the newest release
//! now and then; when asked (or on its own with `auto_update`) it downloads
//! the programs for this system, checks them against the release's
//! `SHA256SUMS`, puts them in place of the running ones and restarts. The
//! service manager starts the new daemon (systemd, launchd, Task Scheduler),
//! and the tray app restarts itself when it sees the daemon's new version.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use retail_proto::api::{UpdateStage, UpdateStatus};
use tokio::sync::Notify;

use crate::releases;

/// The first check waits for the network to settle after boot
const FIRST_CHECK: Duration = Duration::from_secs(60);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);

/// Systems with official builds
const OFFICIAL: [&str; 6] = [
    "windows-x86_64",
    "linux-x86_64",
    "linux-aarch64",
    "linux-arm",
    "macos-aarch64",
    "macos-x86_64",
];

pub struct Updater {
    status: Mutex<UpdateStatus>,
    state_dir: PathBuf,
    /// Set once new programs are in place; the daemon then restarts
    restarting: AtomicBool,
    pub restart: Notify,
}

fn variant() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

fn exe(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

/// The main app, since 1.3
const APP: &str = "retail-app";

/// Whether the main app belongs in `bin` but is not there: retail was updated
/// by a daemon from before 1.3, which knows only the programs it had itself.
/// It goes where the tray app is (a server may have neither). There is none
/// for 32-bit ARM.
fn lacks_app(bin: &Path) -> bool {
    variant() != "linux-arm"
        && bin.join(exe("retail-tray")).is_file()
        && !bin.join(exe(APP)).is_file()
}

/// The programs an update replaces, in the folder of the running daemon
fn programs() -> Vec<String> {
    ["retaild", "retail", "retail-tray", APP]
        .into_iter()
        .map(exe)
        .collect()
}

impl Updater {
    pub fn new(state_dir: &Path) -> Self {
        let supported = OFFICIAL.contains(&variant().as_str()) && releases::base().is_some();
        Updater {
            status: Mutex::new(UpdateStatus {
                current: env!("CARGO_PKG_VERSION").into(),
                supported,
                ..Default::default()
            }),
            state_dir: state_dir.to_path_buf(),
            restarting: AtomicBool::new(false),
            restart: Notify::new(),
        }
    }

    pub fn status(&self) -> UpdateStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn restarting(&self) -> bool {
        self.restarting.load(Ordering::Relaxed)
    }

    /// Looks up the newest release
    pub async fn check(&self) -> Result<()> {
        // The app for Android only says that there is one
        if !self.status().supported && !cfg!(target_os = "android") {
            bail!("there are no official builds for {}", variant());
        }
        match releases::latest_version().await {
            Ok(latest) => {
                let mut s = self.status.lock().unwrap();
                s.available = releases::newer(&latest, &s.current);
                if s.available && s.latest.as_deref() != Some(latest.as_str()) {
                    tracing::info!("retail {latest} is available (this is {})", s.current);
                }
                s.latest = Some(latest);
                s.error = None;
                Ok(())
            }
            Err(e) => {
                self.status.lock().unwrap().error = Some(format!("{e:#}"));
                Err(e)
            }
        }
    }

    /// Downloads the newest release for this system and puts it in place of
    /// the running programs, then asks the daemon to restart
    pub async fn install(&self) -> Result<()> {
        let latest = self.begin()?;
        self.finish(latest).await
    }

    /// `install` in the background, so the caller sees `installing` at once
    pub fn start_install(self: &std::sync::Arc<Self>) -> Result<()> {
        let latest = self.begin()?;
        let me = self.clone();
        tokio::spawn(async move {
            if let Err(e) = me.finish(latest).await {
                tracing::warn!("update failed: {e:#}");
            }
        });
        Ok(())
    }

    fn begin(&self) -> Result<String> {
        let mut s = self.status.lock().unwrap();
        if s.installing {
            bail!("an update is already being installed");
        }
        if !s.available {
            bail!("there is no newer version to install");
        }
        let latest = s.latest.clone().context("no release found yet")?;
        s.installing = true;
        s.error = None;
        Ok(latest)
    }

    async fn finish(&self, latest: String) -> Result<()> {
        let result = self.install_version(&latest).await;
        let mut s = self.status.lock().unwrap();
        match result {
            // Still installing to whoever asks until the restart
            Ok(()) => {
                tracing::info!("updated to {latest}; restarting");
                s.stage = Some(UpdateStage::Restarting);
                self.restarting.store(true, Ordering::Relaxed);
                self.restart.notify_one();
                Ok(())
            }
            Err(e) => {
                s.installing = false;
                s.stage = None;
                s.error = Some(format!("{e:#}"));
                Err(e)
            }
        }
    }

    async fn install_version(&self, version: &str) -> Result<()> {
        let bin = std::env::current_exe()?
            .parent()
            .context("the daemon has no folder")?
            .to_path_buf();
        // Only the programs that are installed here: a server-only machine may have no tray
        let files: Vec<String> = programs()
            .into_iter()
            .filter(|f| bin.join(f).is_file() || (*f == exe(APP) && lacks_app(&bin)))
            .collect();
        self.fetch(version, &bin, &files).await
    }

    /// Puts the main app of the running version in place where an older
    /// daemon's update left it out
    async fn add_app(&self) -> Result<()> {
        let bin = std::env::current_exe()?
            .parent()
            .context("the daemon has no folder")?
            .to_path_buf();
        if !self.status().supported || !lacks_app(&bin) {
            return Ok(());
        }
        // Not while an update is at work in the same folders
        {
            let mut s = self.status.lock().unwrap();
            if s.installing {
                return Ok(());
            }
            s.installing = true;
        }
        let result = self
            .fetch(env!("CARGO_PKG_VERSION"), &bin, &[exe(APP)])
            .await;
        {
            let mut s = self.status.lock().unwrap();
            s.installing = false;
            s.stage = None;
        }
        result?;
        refresh_mac_app(&bin);
        tracing::info!("added the main app");
        Ok(())
    }

    /// Takes `files` out of the release `version` and puts them into `bin`
    async fn fetch(&self, version: &str, bin: &Path, files: &[String]) -> Result<()> {
        // What lands there runs as root: not in a folder someone else can change
        #[cfg(target_os = "macos")]
        if unsafe { libc::geteuid() } == 0 && !retail_proto::programs::root_only(bin) {
            bail!(
                "other users can change {}; run the installer from the releases page once",
                bin.display()
            );
        }
        let dir = self.state_dir.join("update").join(format!("v{version}"));
        // Every file is fetched and checked now; none already there is trusted
        let _ = std::fs::remove_dir_all(&dir);
        let stage = |st: UpdateStage, done: u64, total: Option<u64>| {
            let mut s = self.status.lock().unwrap();
            s.stage = Some(st);
            s.done_bytes = done;
            s.total_bytes = total;
        };
        stage(UpdateStage::Downloading, 0, None);
        releases::fetch_version_with(
            version,
            &variant(),
            files,
            &dir,
            &|d, t| stage(UpdateStage::Downloading, d, t),
            || stage(UpdateStage::Checking, 0, None),
        )
        .await?;
        stage(UpdateStage::Replacing, 0, None);
        for f in files {
            replace(&dir.join(f), &bin.join(f))
                .with_context(|| format!("replacing {}", bin.join(f).display()))?;
        }
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}

/// Puts `new` in place of `target`, which may be running. Unix: a rename over
/// it (the running program keeps its old file). Windows refuses to overwrite a
/// running program but lets it be renamed, so the old one moves aside to
/// `.old`, removed at the next start.
fn replace(new: &Path, target: &Path) -> std::io::Result<()> {
    let staged = target.with_extension(if cfg!(windows) { "exe.new" } else { "new" });
    std::fs::copy(new, &staged)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(windows)]
    {
        let old = target.with_extension("exe.old");
        let _ = std::fs::remove_file(&old);
        if target.exists() {
            std::fs::rename(target, &old)?;
        }
    }
    std::fs::rename(&staged, target)
}

/// Removes what an earlier update or installer left behind
pub fn clean_up(state_dir: &Path) {
    if let Some(bin) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        for f in programs() {
            let _ = std::fs::remove_file(bin.join(&f).with_extension(if cfg!(windows) {
                "exe.old"
            } else {
                "old"
            }));
        }
        // The installer moves it aside while a daemon still has it loaded
        #[cfg(windows)]
        let _ = std::fs::remove_file(bin.join("wintun.dll.old"));
        refresh_mac_app(&bin);
    }
    let _ = std::fs::remove_dir_all(state_dir.join("update"));
}

/// retail.app holds its own copies of the tray and main app, which may be older
fn refresh_mac_app(bin: &Path) {
    if cfg!(target_os = "macos")
        && bin.join("retail-tray").is_file()
        && Path::new("/Applications/retail.app").is_dir()
    {
        let _ = std::process::Command::new(bin.join("retail-tray"))
            .arg("--refresh-app")
            .output();
    }
}

/// Checks now and then, and installs on its own when the user turned that on
pub fn spawn(backend: std::sync::Arc<crate::backend::Backend>) {
    tokio::spawn(async move {
        tokio::time::sleep(FIRST_CHECK).await;
        loop {
            // Each round in its own task: a panic in one ends that round, not updating for good
            let backend = backend.clone();
            let round = tokio::spawn(async move {
                let u = &backend.updater;
                if let Err(e) = u.add_app().await {
                    tracing::warn!("could not add the main app: {e:#}");
                }
                if u.status().supported
                    && u.check().await.is_ok()
                    && u.status().available
                    && backend.auto_update().await
                    && let Err(e) = u.install().await
                {
                    tracing::warn!("automatic update failed: {e:#}");
                }
            });
            if let Err(e) = round.await {
                tracing::error!("automatic update check stopped: {e}");
            }
            tokio::time::sleep(CHECK_EVERY).await;
        }
    });
}

/// After the daemon has shut down for an update: have the service manager
/// start the new program. systemd (`Restart=on-failure`) and launchd
/// (`KeepAlive`) do so on a failure exit; Task Scheduler only a minute later,
/// so the task is also started again a few seconds after this exits.
pub fn restart_after_exit() -> ! {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED: u32 = 0x0000_0008 | 0x0800_0000; // DETACHED_PROCESS | CREATE_NO_WINDOW
        const BREAKAWAY: u32 = 0x0100_0000; // CREATE_BREAKAWAY_FROM_JOB
        // Out of the task's job where it allows that, so ending the task does
        // not end this too. The task's one-minute trigger starts the daemon
        // should this not.
        let restart = || {
            let mut c = std::process::Command::new("cmd");
            c.args([
                "/C",
                "ping -n 3 127.0.0.1 >NUL & schtasks /Run /TN retail\\retaild",
            ]);
            c
        };
        match restart().creation_flags(DETACHED | BREAKAWAY).spawn() {
            Ok(_) => tracing::info!("restarting through Task Scheduler"),
            Err(e) => {
                tracing::info!("restarting through Task Scheduler, inside the task's job ({e})");
                if let Err(e) = restart().creation_flags(DETACHED).spawn() {
                    tracing::warn!(
                        "could not ask Task Scheduler to restart: {e}; its one-minute trigger will"
                    );
                }
            }
        }
    }
    std::process::exit(75)
}
