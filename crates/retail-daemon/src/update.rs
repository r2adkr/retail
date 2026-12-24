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
/// The first time the main app could not be added, it is tried again after this
const ADD_AGAIN: Duration = Duration::from_secs(600);
/// Installing cuts every connection for some seconds, so an update nobody
/// asked for waits until this many minutes in a row were quiet, but not for
/// ever: it may fix something that matters
const QUIET_MINUTES: u32 = 5;
const WAIT_AT_MOST: Duration = Duration::from_secs(3 * 24 * 3600);
/// Less than this in a minute is quiet. The sound of a remote desktop alone,
/// with a still picture, is several times as much; checks of the links and
/// keepalives are far below.
const QUIET_BYTES: u64 = 1 << 20;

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
    /// Looks for a release now, rather than hours later
    pub look: Notify,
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
            look: Notify::new(),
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
    /// the running programs, then asks the daemon to restart. `busy` is asked
    /// once more in between; the error is `Busy` then, and nothing has changed.
    async fn install_unless(&self, busy: &(dyn Fn() -> bool + Sync)) -> Result<()> {
        let latest = self.begin()?;
        self.finish(latest, busy).await
    }

    /// `install` in the background, so the caller sees `installing` at once
    pub fn start_install(self: &std::sync::Arc<Self>) -> Result<()> {
        let latest = self.begin()?;
        let me = self.clone();
        tokio::spawn(async move {
            if let Err(e) = me.finish(latest, &|| false).await {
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

    async fn finish(&self, latest: String, busy: &(dyn Fn() -> bool + Sync)) -> Result<()> {
        let result = self.install_version(&latest, busy).await;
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
                if !e.is::<Busy>() {
                    s.error = Some(format!("{e:#}"));
                }
                Err(e)
            }
        }
    }

    async fn install_version(&self, version: &str, busy: &(dyn Fn() -> bool + Sync)) -> Result<()> {
        let bin = std::env::current_exe()?
            .parent()
            .context("the daemon has no folder")?
            .to_path_buf();
        // Only the programs that are installed here: a server-only machine may have no tray
        let files: Vec<String> = programs()
            .into_iter()
            .filter(|f| bin.join(f).is_file() || (*f == exe(APP) && lacks_app(&bin)))
            .collect();
        self.fetch(version, &bin, &files, busy).await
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
            .fetch(env!("CARGO_PKG_VERSION"), &bin, &[exe(APP)], &|| false)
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
    async fn fetch(
        &self,
        version: &str,
        bin: &Path,
        files: &[String],
        busy: &(dyn Fn() -> bool + Sync),
    ) -> Result<()> {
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
        if busy() {
            let _ = std::fs::remove_dir_all(&dir);
            bail!(Busy);
        }
        stage(UpdateStage::Replacing, 0, None);
        for f in files {
            replace(&dir.join(f), &bin.join(f))
                .with_context(|| format!("replacing {}", bin.join(f).display()))?;
        }
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}

/// `retaild newest`, for an installer. Tells it `newer VERSION` before the
/// download and `error WHY` if that fails; nothing when there is none.
pub async fn newest(than: &str, dir: &Path, files: &[String]) {
    if !OFFICIAL.contains(&variant().as_str()) || releases::base().is_none() {
        return;
    }
    let got = async {
        // Someone is waiting in front of it, maybe offline
        let latest = tokio::time::timeout(Duration::from_secs(15), releases::latest_version())
            .await
            .context("checking took too long")??;
        if !releases::newer(&latest, than) {
            return Ok(());
        }
        println!("newer {latest}");
        releases::fetch_version(&latest, &variant(), files, dir).await
    };
    if let Err(e) = got.await {
        println!("error {}", format!("{e:#}").replace('\n', " "));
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
        let out = std::process::Command::new(bin.join("retail-tray"))
            .arg("--refresh-app")
            .output();
        let said = out.map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string());
        match said {
            Ok(s) if s.is_empty() => {}
            Ok(s) => tracing::warn!("retail.app: {s}"),
            Err(e) => tracing::warn!("retail.app: {e}"),
        }
    }
}

/// Tells from the traffic so far, taken once a minute, when nobody is using
/// the network
#[derive(Default)]
struct Quiet {
    last: Option<u64>,
    minutes: u32,
}

/// How long until the next round, after the main app could not be added
/// `failures` times in a row: opening retail shows only the popup until then.
/// Each try may download an installer, so they get rarer.
fn next_round(failures: u32) -> Duration {
    match failures {
        0 => CHECK_EVERY,
        n => ADD_AGAIN
            .saturating_mul(2u32.saturating_pow(n - 1))
            .min(CHECK_EVERY),
    }
}

impl Quiet {
    fn minute(&mut self, total: u64) -> bool {
        let before = self.last.replace(total);
        // Counters that went back were reset, which says nothing
        let moved = before.and_then(|b| total.checked_sub(b));
        self.minutes = match moved {
            Some(n) if n < QUIET_BYTES => self.minutes + 1,
            _ => 0,
        };
        self.minutes >= QUIET_MINUTES
    }
}

/// A terminal was opened while the update was on its way
#[derive(Debug)]
struct Busy;

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a terminal is open or a file is on its way")
    }
}

impl std::error::Error for Busy {}

async fn wait_until_quiet(backend: &crate::backend::Backend, start: tokio::time::Instant) {
    let mut quiet = Quiet::default();
    // An open terminal would close with the daemon, however little it sends
    while (!quiet.minute(backend.traffic().await) || backend.in_use())
        && start.elapsed() < WAIT_AT_MOST
    {
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

/// Checks now and then, and installs on its own when the user turned that on
pub fn spawn(backend: std::sync::Arc<crate::backend::Backend>) {
    tokio::spawn(async move {
        tokio::time::sleep(FIRST_CHECK).await;
        let mut failures = 0u32;
        loop {
            // Each round in its own task: a panic in one ends that round, not updating for good
            let b = backend.clone();
            let round = tokio::spawn(async move {
                let backend = b;
                let u = &backend.updater;
                let added = u.add_app().await;
                if let Err(e) = &added {
                    tracing::warn!("could not add the main app: {e:#}");
                }
                if u.status().supported
                    && u.check().await.is_ok()
                    && u.status().available
                    && backend.auto_update().await
                {
                    let start = tokio::time::Instant::now();
                    loop {
                        wait_until_quiet(&backend, start).await;
                        // Meanwhile a newer one may be out, the user may have
                        // installed it or turned this off
                        if u.check().await.is_err()
                            || !u.status().available
                            || u.status().installing
                            || !backend.auto_update().await
                        {
                            break;
                        }
                        let busy = || backend.in_use() && start.elapsed() < WAIT_AT_MOST;
                        match u.install_unless(&busy).await {
                            Err(e) if e.is::<Busy>() => continue,
                            Err(e) => tracing::warn!("automatic update failed: {e:#}"),
                            Ok(()) => {}
                        }
                        break;
                    }
                }
                added.is_ok()
            });
            match round.await {
                Ok(true) => failures = 0,
                Ok(false) => failures = failures.saturating_add(1),
                Err(e) => tracing::error!("automatic update check stopped: {e}"),
            }
            tokio::select! {
                _ = tokio::time::sleep(next_round(failures)) => {}
                _ = backend.updater.look.notified() => {}
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_main_app_that_could_not_be_added_is_tried_again_soon() {
        let minutes = |failures| next_round(failures).as_secs() / 60;
        assert_eq!(minutes(0), 6 * 60, "nothing to add");
        assert_eq!([1, 2, 3].map(minutes), [10, 20, 40]);
        assert_eq!([7, 40, u32::MAX].map(minutes), [6 * 60; 3], "never later");
    }

    #[test]
    fn an_update_waits_for_five_quiet_minutes_in_a_row() {
        // What a still remote desktop with sound moves in a minute
        const STREAM: u64 = 4 << 20;
        let (mut q, mut total) = (Quiet::default(), 1 << 30);
        assert!(!q.minute(total), "nothing to compare with yet");
        let mut after = |bytes: u64| {
            total += bytes;
            q.minute(total)
        };
        assert!((0..60).all(|_| !after(STREAM)));
        assert!((0..4).all(|_| !after(1000)));
        assert!(!after(STREAM), "used again: it starts over");
        assert!((0..4).all(|_| !after(1000)));
        assert!(after(1000));
        // Reset counters are no quiet minute
        assert!(!q.minute(0));
    }
}
