//! Self-install for client packages (`retail_proto::package`). Run as a
//! package, the tray app asks to install, raises itself to administrator
//! once, unpacks the daemon and CLI next to a plain copy of itself, has the
//! daemon start at boot (Windows Task Scheduler, systemd, launchd), joins with
//! the invite inside if there is one, then registers and starts the tray app
//! for the user.
//!
//! The official installer of a release is such a package without an invite:
//! it installs (or updates) retail, and the tray app then offers to join.
//! A package a server made joins its network; on a device already in another
//! network it asks whether to switch, and the daemon then leaves that network
//! (keeping it among the saved servers) and joins this one.
//!
//! Flags: `--install` (the raised step), `--switch` (it may leave another
//! network), `--invite CODE` (join with this code), `--yes` (ask nothing),
//! `--uninstall`, `--package-info`, `--invite-file` and `--result` (how the
//! raised step and what started it talk), and for tests `--prefix DIR` (install
//! under DIR), `--no-service` (start the daemon directly instead of
//! registering it), `--no-autostart`. `--no-update` stays with the version of
//! this installer though a newer one is out.

use std::fs::File;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use retail_client::local::Failure;
use retail_proto::api::BackendState;
use retail_proto::package::{Manifest, PackedFile, read_manifest, safe_name};

use crate::i18n::{tr, trf};
use crate::setup;

const API_WAIT: Duration = Duration::from_secs(30);

/// How far installing has come, for the installer window's checklist
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    /// Waiting for the system to grant administrator rights
    Permission = 0,
    /// Fetching a newer version than this installer has, if there is one
    Newest = 1,
    Copying = 2,
    Service = 3,
    Joining = 4,
}

impl Stage {
    fn from_u8(n: u8) -> Stage {
        match n {
            1 => Stage::Newest,
            2 => Stage::Copying,
            3 => Stage::Service,
            4 => Stage::Joining,
            _ => Stage::Permission,
        }
    }
}

static STAGE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// The stage of the installation running from this window
pub fn stage() -> Stage {
    Stage::from_u8(STAGE.load(std::sync::atomic::Ordering::Relaxed))
}

/// What a raised step writes in its result file while it works, for the
/// window waiting on it; the final answer replaces it
const STAGE_PREFIX: &str = "stage:";

/// Moves the checklist on: here, or for the window that raised this step
fn set_stage(s: Stage, o: &Opts) {
    STAGE.store(s as u8, std::sync::atomic::Ordering::Relaxed);
    if !o.raised_window
        && let Some(f) = &o.result
    {
        write_result(f, &format!("{STAGE_PREFIX}{}", s as u8));
    }
}

/// Reads a raised step's progress from its result file
fn read_stage(result: &Path) {
    if let Some(n) = std::fs::read_to_string(result)
        .ok()
        .and_then(|s| s.strip_prefix(STAGE_PREFIX)?.trim().parse::<u8>().ok())
    {
        STAGE.store(n, std::sync::atomic::Ordering::Relaxed);
    }
}

#[derive(Clone)]
struct Opts {
    prefix: Option<PathBuf>,
    service: bool,
    autostart: bool,
    /// Install the newest version though this installer has an older one
    newest: bool,
    /// The user agreed to leave the network this device is in
    switch: bool,
    /// Typed, or given on the command line, in place of the package's
    invite: Option<String>,
    /// Where the raised step finds that code: a command line can be read by
    /// everyone on the computer while it runs, and may be logged
    invite_file: Option<PathBuf>,
    yes: bool,
    /// The raised step writes its error here for the window that started it
    result: Option<PathBuf>,
    /// This is the window, raised to administrator at the start (Windows);
    /// the user's own process that raised it does the per-user steps
    raised_window: bool,
}

impl Opts {
    fn parse(args: &[String]) -> Self {
        let value = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .and_then(|i| args.get(i + 1))
                .cloned()
        };
        Opts {
            prefix: value("--prefix").map(PathBuf::from),
            service: !args.iter().any(|a| a == "--no-service"),
            autostart: !args.iter().any(|a| a == "--no-autostart"),
            newest: !args.iter().any(|a| a == "--no-update"),
            switch: args.iter().any(|a| a == "--switch"),
            invite: value("--invite").filter(|i| !i.trim().is_empty()),
            invite_file: value("--invite-file").map(PathBuf::from),
            yes: args.iter().any(|a| a == "--yes")
                || std::env::var_os("RETAIL_INSTALL_YES").is_some(),
            result: value("--result").map(PathBuf::from),
            raised_window: args.iter().any(|a| a == "--raised-window"),
        }
    }

    /// The code to join with: the one given, else the package's. None in the
    /// official installer.
    fn code<'a>(&'a self, m: &'a Manifest) -> Option<&'a str> {
        (self.invite.as_deref()).or(Some(m.invite.as_str()).filter(|i| !i.is_empty()))
    }

    /// These for a raised step, which answers in `result`. The code goes in a
    /// file of its own, which lasts as long as what comes with it.
    fn raised(&self, result: &Path) -> Result<(Opts, Option<Handed>), String> {
        let code = self.invite.as_deref().map(Handed::new).transpose()?;
        let opts = Opts {
            result: Some(result.to_path_buf()),
            invite: None,
            invite_file: code.as_ref().map(|c| c.0.clone()),
            ..self.clone()
        };
        Ok((opts, code))
    }

    /// Hands the same flags to the raised step
    fn forward(&self) -> Vec<String> {
        let mut out = Vec::new();
        let paths = [
            ("--prefix", &self.prefix),
            ("--invite-file", &self.invite_file),
            ("--result", &self.result),
        ];
        for (flag, path) in paths {
            if let Some(p) = path {
                out.push(flag.into());
                out.push(p.display().to_string());
            }
        }
        if self.yes {
            out.push("--yes".into());
        }
        if !self.service {
            out.push("--no-service".into());
        }
        if !self.newest {
            out.push("--no-update".into());
        }
        if self.switch {
            out.push("--switch".into());
        }
        out
    }
}

/// An invite code on its way to the raised step, in a file only this user
/// (and the administrator) can read. It goes with this.
struct Handed(PathBuf);

impl Handed {
    fn new(code: &str) -> Result<Self, String> {
        let (mut file, path) = private_file("invite")?;
        let handed = Handed(path);
        (file.write_all(code.as_bytes())).map_err(|e| format!("{}: {e}", handed.0.display()))?;
        Ok(handed)
    }

    fn read(path: &Path) -> Result<String, String> {
        let mut o = std::fs::OpenOptions::new();
        o.read(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut o, libc::O_NOFOLLOW);
        let mut code = String::new();
        o.open(path)
            .and_then(|f| f.take(64 << 10).read_to_string(&mut code))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(code)
    }
}

impl Drop for Handed {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn exe(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

/// Where the programs go
fn bin_dir(o: &Opts) -> PathBuf {
    if let Some(p) = &o.prefix {
        return p.join("bin");
    }
    if cfg!(windows) {
        PathBuf::from(
            std::env::var_os("ProgramFiles").unwrap_or_else(|| "C:\\Program Files".into()),
        )
        .join("retail")
    } else if cfg!(target_os = "macos") {
        PathBuf::from(retail_proto::programs::MACOS_DIR)
    } else {
        PathBuf::from("/usr/local/bin")
    }
}

fn api_addr() -> SocketAddr {
    std::env::var("RETAIL_API")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            retail_proto::LOCAL_API_ADDR
                .parse()
                .expect("valid default address")
        })
}

/// The package this program is, or on macOS the one in the app it runs from
/// (`retail.app/Contents/Resources/retail.package`, next to `MacOS/retail`)
fn package(me: &Path) -> Option<(PathBuf, Manifest)> {
    let read = |p: &Path| {
        File::open(p)
            .ok()
            .and_then(|mut f| read_manifest(&mut f))
            .map(|m| (p.to_path_buf(), m))
    };
    read(me).or_else(|| {
        let macos = me
            .parent()
            .filter(|d| cfg!(target_os = "macos") && d.ends_with("Contents/MacOS"))?;
        read(&macos.parent()?.join("Resources").join("retail.package"))
    })
}

/// Handles the installer flags, or this executable being a package. Returns
/// the exit code when it did; `None` means start the tray app as usual.
pub fn run(args: &[String]) -> Option<i32> {
    let mut opts = Opts::parse(args);
    let me = std::env::current_exe().ok()?;
    if args.iter().any(|a| a == "--uninstall") {
        crate::i18n::set(crate::config::Config::load().language);
        QUIET.store(opts.yes, std::sync::atomic::Ordering::Relaxed);
        // From Settings → Installed apps, which starts it unraised: the raised
        // copy does the work and tells how it went
        #[cfg(windows)]
        if !is_admin() {
            return Some(
                elevate_with(&me, "--uninstall", &opts, || {}).unwrap_or_else(|e| {
                    tell(&e);
                    1
                }),
            );
        }
        // The package's own script knows this code
        if opts.service && retail_proto::programs::through_retail() {
            eprintln!("retail: {}", retail_proto::programs::NOT_HERE);
            // Packages before 1.4 go anyway, and leave the programs behind
            if std::env::var_os("DPKG_MAINTSCRIPT_NAME").is_some() {
                eprintln!("If the package is gone by then: sudo retail-tray --uninstall");
            }
            return Some(4);
        }
        // A window on Windows (Settings → Installed apps starts it); on Linux
        // and macOS it runs from a terminal or the package manager
        let r = uninstall(&opts, &me);
        let done = tr(
            "retail was removed from this computer. Its settings and keys stay, should you install it again.",
        );
        return Some(match r {
            Ok(()) if cfg!(windows) => {
                tell(done);
                0
            }
            Ok(()) => {
                println!("{done}");
                0
            }
            Err(e) if cfg!(windows) => report(Err(e.into())),
            Err(e) => {
                eprintln!("retail: {e}");
                3
            }
        });
    }
    let found = package(&me);
    if args.iter().any(|a| a == "--package-info") {
        match &found {
            Some((_, m)) => println!("{}", serde_json::to_string_pretty(m).unwrap_or_default()),
            None => println!("not a package"),
        }
        return Some(0);
    }
    let (source, manifest) = found?;
    #[cfg(target_os = "macos")]
    if args.iter().any(|a| a == "--finish-install") {
        // The shell installer runs its system-wide step with sudo, then
        // registers and starts the tray in the invoking user's session.
        after_install(&opts, true);
        return Some(0);
    }
    crate::i18n::set(crate::config::Config::load().language);
    QUIET.store(opts.yes, std::sync::atomic::Ordering::Relaxed);
    if let Some(f) = opts.invite_file.take() {
        match Handed::read(&f) {
            Ok(code) => opts.invite = Some(code),
            Err(e) => {
                match &opts.result {
                    Some(f) if !opts.raised_window => write_result(f, &e),
                    _ => tell(&e),
                }
                return Some(2);
            }
        }
    }
    let code = opts.code(&manifest).map(str::to_string);
    let invite = match code.as_deref().map(retail_proto::invite::Invite::decode) {
        None => None,
        Some(Ok(i)) => Some(i),
        Some(Err(_)) => {
            tell(tr(
                "This installer is damaged: its invite code is unreadable.",
            ));
            return Some(2);
        }
    };
    if args.iter().any(|a| a == "--install") {
        let r = privileged(&source, &manifest, &opts);
        // For the window that raised this step, which shows the error itself
        if let Some(f) = &opts.result {
            write_result(f, &r.as_ref().err().map_or(String::new(), written));
            return Some(if r.is_ok() { 0 } else { 3 });
        }
        return Some(report(r));
    }
    let network = if manifest.network.is_empty() {
        tr("a retail network").to_string()
    } else {
        trf(
            "the retail network \"{name}\"",
            &[("name", &manifest.network)],
        )
    };
    let status = retail_client::local::status_blocking(api_addr()).ok();
    let installed = status.is_some() || bin_dir(&opts).join(exe("retaild")).is_file();
    // retail already here and in another network: switch rather than install
    let current = invite.as_ref().and_then(|invite| {
        let target = format!("https://{}", invite.addrs[0]);
        status
            .as_ref()
            .filter(|s| s.state != BackendState::NeedsLogin)
            .and_then(|s| s.server.clone())
            .filter(|s| *s != target)
    });
    let version = env!("CARGO_PKG_VERSION");
    opts.switch = current.is_some();
    // The installer's own window where there is a desktop to show it on
    if !opts.yes && has_desktop() {
        // Windows asks for administrator rights as the installer opens; this
        // process waits and then sets up the tray app for the user. Declined,
        // the window opens here and asks again when installing.
        #[cfg(windows)]
        if !opts.raised_window
            && !is_admin()
            && let Some(code) = raised_window(&me, &opts, installed)
        {
            return Some(code);
        }
        let kind = match (&invite, &current) {
            (Some(_), Some(cur)) => setup::Kind::Switch {
                current: retail_client::words::server_label(cur),
                network: network.clone(),
            },
            (Some(_), None) => setup::Kind::Join {
                network: network.clone(),
            },
            (None, _) if installed => setup::Kind::Update,
            (None, _) => setup::Kind::Install,
        };
        let joined = status
            .as_ref()
            .is_some_and(|s| s.state != BackendState::NeedsLogin && s.server.is_some());
        let dir = bin_dir(&opts).display().to_string();
        let work_opts = opts.clone();
        let (me, source, manifest) = (me.clone(), source.clone(), manifest.clone());
        let work = move |typed: Option<String>| -> Result<(), Failure> {
            let mut o = work_opts.clone();
            if typed.is_some() {
                o.invite = typed;
            }
            install_now(&me, &source, &manifest, &o)?;
            match (&o.result, o.raised_window) {
                // Tells the user's process waiting for this window
                (Some(f), true) => write_result(f, INSTALLED),
                _ => {
                    after_install(&o, installed);
                }
            }
            Ok(())
        };
        let elevated = is_admin();
        if let Some(code) =
            setup::run_window(kind, version, &dir, joined, elevated, code, Box::new(work))
        {
            // The installer closed: the app takes over, as its popup
            if code == 0 && !opts.raised_window {
                show_tray(&opts);
            }
            return Some(code);
        }
        // No window could open: ask in dialogs as below
    }
    let (question, yes) = match (&invite, &current) {
        (Some(_), Some(cur)) => (
            trf(
                "This computer is connected to {current}. Leave it and switch to {network}? You can switch back in retail's settings.",
                &[
                    ("current", &retail_client::words::server_label(cur)),
                    ("network", &network),
                ],
            ),
            tr("Switch"),
        ),
        (Some(_), None) => (
            trf(
                "Install retail on this computer and join {network}?",
                &[("network", &network)],
            ),
            tr("Install"),
        ),
        (None, _) if installed => (
            trf(
                "Update retail on this computer to version {version}?",
                &[("version", &version)],
            ),
            tr("Update"),
        ),
        (None, _) => (
            trf(
                "Install retail {version} on this computer?",
                &[("version", &version)],
            ),
            tr("Install"),
        ),
    };
    if !opts.yes && !confirm("retail", &question, yes) {
        return Some(1);
    }
    let code = report(install_now(&me, &source, &manifest, &opts));
    if code != 0 {
        return Some(code);
    }
    let desktop = after_install(&opts, installed);
    if desktop && !installed {
        show_tray(&opts);
    }
    let done = match (&invite, opts.switch) {
        (Some(_), true) => trf("This computer switched to {network}.", &[("network", &network)]),
        (Some(_), false) => trf("retail is installed and this computer joined {network}.", &[("network", &network)]),
        (None, _) if installed => trf("retail is updated to version {version}.", &[("version", &installed_version())]),
        (None, _) if desktop => tr("retail is installed. Join a network from the retail icon.").to_string(),
        (None, _) => tr("retail is installed. Join a network with `retail up --invite <code>`, or host one with `retail server start`.").to_string(),
    };
    tell(&done);
    Some(0)
}

/// The file the raised step answers in, made by the user beforehand
fn result_file(what: &str) -> Result<PathBuf, String> {
    private_file(what).map(|(_, path)| path)
}

/// A new file for this user alone, under a name nobody can guess: in a shared
/// temporary folder (Linux `/tmp`) another user's link of a known name would
/// have root write wherever it points
fn private_file(what: &str) -> Result<(File, PathBuf), String> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    for _ in 0..8 {
        // Keys from the system's random source, new for each RandomState
        let nonce = std::hash::BuildHasher::hash_one(
            &std::collections::hash_map::RandomState::new(),
            std::process::id(),
        );
        let path = std::env::temp_dir().join(format!("retail-{what}-{nonce:016x}.txt"));
        match o.open(&path) {
            Ok(f) => return Ok((f, path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
    }
    Err("no temporary file could be made".into())
}

/// Answers in the file `result_file` made: only an existing file, and on
/// Unix not through a link
fn write_result(path: &Path, text: &str) {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut o, libc::O_NOFOLLOW);
    if let Ok(mut f) = o.open(path) {
        let _ = f.write_all(text.as_bytes());
    }
}

/// Between what went wrong and its details in a result file
const DETAIL: char = '\u{1e}';

fn written(e: &Failure) -> String {
    match &e.detail {
        Some(detail) => format!("{}{DETAIL}{detail}", e.text),
        None => e.text.clone(),
    }
}

fn read(answer: &str) -> Failure {
    match answer.split_once(DETAIL) {
        Some((text, detail)) => Failure {
            text: text.into(),
            detail: Some(detail.into()),
        },
        None => answer.to_string().into(),
    }
}

/// What the raised window writes once it has installed
const INSTALLED: &str = "installed";

/// Runs the installer window as administrator and waits for it. When it
/// says it has installed, the tray app is set up here, as the user (a raised
/// process would start it as administrator, in the administrator's sign-in
/// settings). `None` if the user declined.
#[cfg(windows)]
fn raised_window(me: &Path, opts: &Opts, installed: bool) -> Option<i32> {
    let result = result_file("window").ok()?;
    let mut done = false;
    let ended = opts.raised(&result).and_then(|(raised, _code)| {
        elevate_with(me, "--raised-window", &raised, || {
            if !done && std::fs::read_to_string(&result).is_ok_and(|s| s == INSTALLED) {
                done = true;
                after_install(opts, installed);
            }
        })
    });
    let Ok(code) = ended else {
        let _ = std::fs::remove_file(&result);
        return None;
    };
    if !done && std::fs::read_to_string(&result).is_ok_and(|s| s == INSTALLED) {
        done = true;
        after_install(opts, installed);
    }
    let _ = std::fs::remove_file(&result);
    if done && code == 0 {
        show_tray(opts);
    }
    Some(code)
}

/// Installs, raising itself to administrator if it is not one: the raised
/// copy runs `--install` and leaves its error in a file for this one
fn install_now(me: &Path, source: &Path, m: &Manifest, opts: &Opts) -> Result<(), Failure> {
    STAGE.store(
        Stage::Permission as u8,
        std::sync::atomic::Ordering::Relaxed,
    );
    if is_admin() {
        return privileged(source, m, opts);
    }
    let result = result_file("install")?;
    let ended = opts.raised(&result).and_then(|(mut raised, _code)| {
        raised.yes = true;
        elevate(me, &raised, || read_stage(&result))
    });
    let error = std::fs::read_to_string(&result).unwrap_or_default();
    let _ = std::fs::remove_file(&result);
    let code = ended?;
    // Ended before its answer (killed): its last stage is no message
    let error = if error.starts_with(STAGE_PREFIX) {
        String::new()
    } else {
        error
    };
    match (code, error.trim()) {
        (0, _) => Ok(()),
        (_, "") => Err(trf(
            "The installation stopped (code {code}).",
            &[("code", &code)],
        )
        .into()),
        (_, e) => Err(read(e)),
    }
}

/// The user's part after installing: the tray app at sign-in and now.
/// Returns whether there is a desktop for it.
fn after_install(opts: &Opts, installed: bool) -> bool {
    let tray = bin_dir(opts).join(exe("retail-tray"));
    // A server without a desktop gets no tray app
    let desktop = opts.autostart && has_desktop();
    if desktop && let Err(e) = autostart(&tray) {
        eprintln!("retail: could not start the tray app at sign-in: {e}");
    }
    // The macOS installer stops the old tray before replacing its app bundle.
    // On the other platforms a running tray restarts itself into the new one.
    let restarts_tray = cfg!(target_os = "macos") && opts.service && opts.prefix.is_none();
    #[cfg(target_os = "macos")]
    if desktop && restarts_tray && retail_proto::programs::through_retail() && start_agent() {
        return desktop;
    }
    if desktop && (!installed || restarts_tray) {
        // Not on the installer's output, which a script may be reading to its end
        use std::process::Stdio;
        let _ = std::process::Command::new(&tray)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    desktop
}

/// Opens the tray app's popup, as the last thing an installer does (the app
/// opening after its installer, beside its icon). A tray app already running
/// shows its popup and the new copy ends at once.
fn show_tray(opts: &Opts) {
    if !(opts.autostart && has_desktop()) {
        return;
    }
    use std::process::Stdio;
    let _ = std::process::Command::new(bin_dir(opts).join(exe("retail-tray")))
        .arg("--popup")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// Whether a desktop session can show the tray app (Linux may be a server).
/// Under sudo the tray app would be root's, so it is left out: run without
/// sudo on a desktop and the installer asks for the password itself.
fn has_desktop() -> bool {
    if cfg!(target_os = "linux") {
        (std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some())
            && std::env::var_os("SUDO_USER").is_none()
    } else if cfg!(target_os = "macos") {
        !is_admin()
    } else {
        true
    }
}

/// With `--yes` nothing is shown in a window, which would wait for a click
/// (scripted installs, CI); messages go to the terminal
static QUIET: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn tell(text: &str) {
    if QUIET.load(std::sync::atomic::Ordering::Relaxed) {
        println!("{text}");
    } else {
        message("retail", text);
    }
}

fn report(r: Result<(), Failure>) -> i32 {
    match r {
        Ok(()) => 0,
        Err(e) => {
            tell(&match e.detail {
                Some(detail) => format!("{}\n\n{detail}", e.text),
                None => e.text,
            });
            3
        }
    }
}

/// The raised part: files, boot registration, joining
fn privileged(source: &Path, m: &Manifest, o: &Opts) -> Result<(), Failure> {
    let dir = bin_dir(o);
    #[cfg(target_os = "macos")]
    if o.prefix.is_none() {
        retail_proto::programs::make_root_only(&dir)
            .map_err(|e| format!("creating {}: {e}", dir.display()))?;
    }
    set_stage(Stage::Copying, o);
    std::fs::create_dir_all(&dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    let mut src = File::open(source).map_err(|e| format!("reading the installer: {e}"))?;
    if let Some(f) = m.files.iter().find(|f| !safe_name(&f.name)) {
        return Err(format!("the installer contains an unexpected file name: {}", f.name).into());
    }
    let programs = if o.newest && o.service {
        choose(&mut src, m, o, &dir)
    } else {
        Programs::Own
    };
    set_stage(Stage::Copying, o);
    #[cfg(target_os = "macos")]
    if o.service && o.prefix.is_none() && dir.join("retaild").is_file() {
        stop_installed_tray(&[
            dir.join("retail-tray"),
            Path::new(crate::app_entry::APP).join("Contents/MacOS/retail-tray"),
        ])?;
    }
    // Its end would be that of the terminal this runs in, and of this. Linux
    // needs none: files are replaced by renaming, and registering starts it anew.
    let through = retail_proto::programs::through_retail();
    if o.service && !through && !cfg!(target_os = "linux") {
        // A daemon installed before is stopped by its own program
        let _ = daemon_service(&dir.join(exe("retaild")), "stop");
    }
    let tray = PackedFile {
        name: exe("retail-tray"),
        ..m.tray()
    };
    for f in std::iter::once(&tray).chain(&m.files) {
        let to = dir.join(&f.name);
        match &programs {
            Programs::Kept(_) => {}
            Programs::Fetched(new, _) if new.join(&f.name).is_file() => {
                put(&to, |out| {
                    std::io::copy(&mut File::open(new.join(&f.name))?, out).map(drop)
                })?;
            }
            _ => copy_out(&mut src, f, &to)?,
        }
    }
    if let Programs::Fetched(new, _) = &programs {
        let _ = std::fs::remove_dir_all(new);
    }
    #[cfg(target_os = "macos")]
    if o.prefix.is_none() {
        retail_proto::programs::link(&dir, Path::new(retail_proto::programs::MACOS_LINKS))
            .map_err(|e| {
                format!(
                    "linking the programs in {}: {e}",
                    retail_proto::programs::MACOS_LINKS
                )
            })?;
    }
    // Before the daemon starts, so it gives the group its token file
    #[cfg(target_os = "linux")]
    if o.service {
        let_user_control();
    }
    // In the system's list of apps (not for a trial install under --prefix)
    if o.service
        && o.prefix.is_none()
        && let Err(e) = crate::app_entry::add(&dir, programs.version())
    {
        eprintln!("retail: could not add retail to the list of apps: {e}");
    }
    let daemon = dir.join(exe("retaild"));
    set_stage(Stage::Service, o);
    if o.service {
        daemon_service(&daemon, "register")?;
        if through {
            println!("{}", retail_proto::programs::SOON);
        }
    } else {
        let state = o.prefix.as_ref().map(|p| p.join("state"));
        let mut cmd = no_window(&daemon);
        if let Some(s) = state {
            cmd.arg("--state-dir").arg(s);
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        cmd.spawn().map_err(|e| format!("starting retaild: {e}"))?;
    }
    match o.code(m) {
        Some(invite) => {
            set_stage(Stage::Joining, o);
            join(invite, o.switch)?
        }
        None => wait_for_daemon().map(|_| ())?,
    }
    Ok(())
}

/// Which programs an installation puts in place
enum Programs {
    /// This installer's
    Own,
    /// Those of a newer version, fetched into this folder
    Fetched(PathBuf, String),
    /// Those there already, which are newer
    Kept(String),
}

impl Programs {
    fn version(&self) -> &str {
        match self {
            Programs::Own => env!("CARGO_PKG_VERSION"),
            Programs::Fetched(_, v) | Programs::Kept(v) => v,
        }
    }
}

/// `1.2.3` as numbers, for comparing
fn numbers(version: &str) -> Option<Vec<u64>> {
    let n: Option<Vec<u64>> = version.split('.').map(|p| p.parse().ok()).collect();
    n.filter(|n| n.len() == 3)
}

/// Starts a program that may have been written just now. Linux refuses to while
/// anything has the file open for writing, as does for a moment any process
/// started from here in the meantime.
fn unless_busy<T>(mut start: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    for _ in 0..50 {
        match start() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            r => return r,
        }
    }
    start()
}

/// The version of the programs in `dir`, if all those of `m` are there
fn version_in(dir: &Path, m: &Manifest) -> Option<String> {
    let whole = dir.join(exe("retail-tray")).is_file()
        && m.files.iter().all(|f| dir.join(&f.name).is_file());
    let out = whole
        .then(|| {
            unless_busy(|| {
                no_window(dir.join(exe("retaild")))
                    .arg("--version")
                    .output()
            })
        })?
        .ok()?;
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    let version = said.trim().strip_prefix("retaild ")?;
    numbers(version).map(|_| version.to_string())
}

/// An installer may be kept for months, and one from a server is as old as the
/// server. Before anything here changes, its own retaild looks for a newer
/// version and fetches it, with the checks of any update. Without one (the
/// computer may be offline) the newer of what is here and in the installer is it.
fn choose(src: &mut File, m: &Manifest, o: &Opts, dir: &Path) -> Programs {
    let own = env!("CARGO_PKG_VERSION");
    let kept = version_in(dir, m).filter(|v| numbers(v) > numbers(own));
    let than = kept.as_deref().unwrap_or(own);
    // In the programs' folder, which only an administrator can change
    let new = dir.join("retail-new");
    let _ = std::fs::remove_dir_all(&new);
    match fetch_newer(src, m, o, &new, than) {
        Ok(Some(version)) => return Programs::Fetched(new, version),
        Ok(None) => {}
        Err(e) => eprintln!("retail: could not get a newer version: {e}"),
    }
    let _ = std::fs::remove_dir_all(&new);
    kept.map_or(Programs::Own, Programs::Kept)
}

/// Puts the programs of the newest release into `new` if it is newer than
/// `than`, and returns its version
fn fetch_newer(
    src: &mut File,
    m: &Manifest,
    o: &Opts,
    new: &Path,
    than: &str,
) -> Result<Option<String>, String> {
    // On Windows a raised step has the environment of the user, whose other
    // programs must not choose what an administrator installs
    if o.result.is_some() && std::env::var_os("RETAIL_RELEASES").is_some() {
        return Ok(None);
    }
    let daemon = exe("retaild");
    let packed = m.files.iter().find(|f| f.name == daemon);
    let packed = packed.ok_or("the installer has no retaild")?;
    std::fs::create_dir(new).map_err(|e| format!("creating {}: {e}", new.display()))?;
    // Under another name than the one fetched
    let asks = new.join(exe("ask"));
    copy_out(src, packed, &asks)?;
    let files = m.files.iter().map(|f| f.name.as_str());
    let mut ask = no_window(&asks);
    ask.args(["newest", than])
        .arg(new)
        .arg(exe("retail-tray"))
        .args(files.filter(|f| !f.ends_with(".dll")))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = unless_busy(|| ask.spawn()).map_err(|e| e.to_string())?;
    let (mut version, mut error) = (None, None);
    let out = child.stdout.take().ok_or("no output")?;
    for line in std::io::BufRead::lines(std::io::BufReader::new(out)).map_while(Result::ok) {
        if let Some(v) = line.strip_prefix("newer ") {
            println!("retail: getting version {v}, which is newer than this installer");
            set_stage(Stage::Newest, o);
            version = Some(v.to_string());
        } else if let Some(e) = line.strip_prefix("error ") {
            error = Some(e.to_string());
        }
    }
    let ended = child.wait().map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&asks);
    match error {
        Some(e) => Err(e),
        None if !ended.success() => Err(format!("it stopped ({ended})")),
        None => Ok(version),
    }
}

/// The version now on this computer, which can be newer than this installer
pub fn installed_version() -> String {
    retail_client::local::status_blocking(api_addr())
        .map(|s| s.update.current)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").into())
}

/// Stops the installing user's tray. Other sessions restart their own trays
/// when they see the executable has been replaced.
#[cfg(target_os = "macos")]
fn stop_installed_tray(paths: &[PathBuf]) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt;

    let is_tray = |pid| {
        let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: the output buffer is writable and sized for proc_pidpath.
        let len = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
        len > 0
            && paths
                .iter()
                .any(|p| p.as_os_str().as_bytes() == &path[..len as usize])
    };
    // SAFETY: geteuid has no preconditions.
    let uid = std::env::var("RETAIL_INSTALL_UID")
        .or_else(|_| std::env::var("SUDO_UID"))
        .ok()
        .and_then(|uid| uid.parse::<libc::uid_t>().ok())
        .unwrap_or_else(|| unsafe { libc::geteuid() });
    let out = std::process::Command::new("/usr/bin/pgrep")
        .args(["-u", &uid.to_string(), "-x", "retail-tray"])
        .output()
        .map_err(|e| format!("finding the running retail app: {e}"))?;
    if !out.status.success() && out.status.code() != Some(1) {
        return Err(format!(
            "finding the running retail app: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let pids: Vec<libc::pid_t> = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .filter_map(|pid| pid.parse().ok())
        .filter(|&pid| pid > 0 && pid as u32 != std::process::id() && is_tray(pid))
        .collect();
    for &pid in &pids {
        // SAFETY: pid is a positive PID whose executable is the installed tray app.
        if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
            let error = std::io::Error::last_os_error();
            if is_tray(pid) {
                return Err(format!("closing the running retail app: {error}"));
            }
        }
    }
    let start = Instant::now();
    while pids.iter().copied().any(is_tray) {
        if start.elapsed() >= Duration::from_secs(5) {
            return Err("the running retail app did not close".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// On Linux the users who may control retail are root and the `retail`
/// group: the group is made if missing, and the user who ran the installer
/// (through pkexec or sudo) joins it, so their tray app works
#[cfg(target_os = "linux")]
fn let_user_control() {
    let quiet = |cmd: &str, args: &[&str]| {
        std::process::Command::new(cmd)
            .args(args)
            .output()
            .is_ok_and(|o| o.status.success())
    };
    if !quiet("getent", &["group", "retail"]) && !quiet("groupadd", &["--system", "retail"]) {
        eprintln!("retail: could not make the retail group");
        return;
    }
    let user = match std::env::var("PKEXEC_UID") {
        Ok(uid) => std::process::Command::new("id")
            .args(["-nu", &uid])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()),
        Err(_) => std::env::var("SUDO_USER").ok(),
    };
    if let Some(user) = user.filter(|u| !u.is_empty() && u != "root")
        && !quiet("usermod", &["-aG", "retail", &user])
    {
        eprintln!("retail: could not add {user} to the retail group");
    }
}

/// Writes `len` bytes from `offset` to `dest`, replacing it atomically
fn copy_out(src: &mut File, file: &PackedFile, dest: &Path) -> Result<(), String> {
    put(dest, |out| file.copy_out(src, out))
}

/// Replaces the program `dest` with what `write` writes, atomically
fn put(dest: &Path, write: impl FnOnce(&mut File) -> std::io::Result<()>) -> Result<(), String> {
    let err = |e: std::io::Error| format!("writing {}: {e}", dest.display());
    let tmp = dest.with_extension("new");
    let mut out = File::create(&tmp).map_err(err)?;
    write(&mut out).map_err(err)?;
    out.flush().map_err(err)?;
    drop(out);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).map_err(err)?;
    }
    // Windows will not overwrite a running program (the tray app, when this
    // installs over itself) but lets it be renamed: it moves aside to `.old`,
    // which the daemon removes when it next starts
    #[cfg(windows)]
    if dest.exists() {
        let old = dest.with_extension(match dest.extension().and_then(|e| e.to_str()) {
            Some(ext) => format!("{ext}.old"),
            None => "old".into(),
        });
        let _ = std::fs::remove_file(&old);
        std::fs::rename(dest, &old).map_err(err)?;
    }
    std::fs::rename(&tmp, dest).map_err(err)
}

/// Waits for the daemon to answer. What answers must be the daemon just
/// started, not a program that took its port first: it would get the invite,
/// or fake a join.
fn wait_for_daemon() -> Result<retail_proto::api::StatusResponse, String> {
    let addr = api_addr();
    let start = Instant::now();
    loop {
        match retail_client::local::trusted_status(addr) {
            Ok(s) => return Ok(s),
            Err(_) if start.elapsed() < API_WAIT => std::thread::sleep(Duration::from_millis(300)),
            Err(e) => return Err(trf("retaild did not start: {error}", &[("error", &e)])),
        }
    }
}

/// Waits for the daemon, then joins. A device in another network leaves it
/// only if the user agreed (`switch`); the daemon keeps it as a saved server.
fn join(invite: &str, switch: bool) -> Result<(), Failure> {
    let addr = api_addr();
    let mut status = wait_for_daemon()?;
    let code = retail_proto::invite::Invite::decode(invite).map_err(|e| e.to_string())?;
    let target = format!("https://{}", code.addrs[0]);
    // Already in this network: the daemon answers before it has reconnected
    // (an update), so give it a moment rather than joining again
    let start = Instant::now();
    while status.server.as_deref() == Some(target.as_str())
        && status.state == BackendState::Stopped
        && start.elapsed() < API_WAIT
    {
        std::thread::sleep(Duration::from_millis(500));
        match retail_client::local::trusted_status(addr) {
            Ok(s) => status = s,
            Err(_) => break,
        }
    }
    match status.server {
        Some(s) if !switch && status.state != BackendState::NeedsLogin && s != target => {
            return Err(trf(
                "retail is installed, but this computer already belongs to another network ({current}). To switch, run this installer again and choose to switch.",
                &[("current", &retail_client::words::server_label(&s))],
            )
            .into());
        }
        Some(s) if s == target && status.state == BackendState::Running => return Ok(()),
        _ => {}
    }
    let body = serde_json::to_string(&retail_proto::api::UpRequest {
        invite: Some(invite.to_string()),
        ..Default::default()
    })
    .map_err(|e| e.to_string())?;
    let wait = Duration::from_secs(60);
    retail_client::local::try_call::<serde_json::Value>(addr, "POST", "/up", Some(&body), wait)
        .map(drop)
        .map_err(|e| Failure {
            text: trf("Joining failed: {error}", &[("error", &e.text)]),
            ..e
        })
}

fn uninstall(o: &Opts, me: &Path) -> Result<(), String> {
    if !is_admin() {
        return Err("run the uninstaller as administrator/root".into());
    }
    let dir = bin_dir(o);
    if o.service {
        let mut daemon = dir.join(exe("retaild"));
        // Installed before 1.0.2, in the folder the links are in now
        if cfg!(target_os = "macos") && o.prefix.is_none() && !daemon.is_file() {
            daemon = Path::new(retail_proto::programs::MACOS_LINKS).join("retaild");
        }
        let _ = daemon_service(&daemon, "remove");
    }
    if o.prefix.is_none() {
        crate::app_entry::remove(&dir);
    }
    end_other_tray_apps();
    for name in ["retaild", "retail", "retail-tray", "retail-app"] {
        let _ = std::fs::remove_file(dir.join(exe(name)));
    }
    if cfg!(windows) {
        let _ = std::fs::remove_file(dir.join("wintun.dll"));
        let _ = std::fs::remove_dir(&dir);
    }
    #[cfg(target_os = "macos")]
    if o.prefix.is_none() {
        retail_proto::programs::unlink(&dir, Path::new(retail_proto::programs::MACOS_LINKS));
        let _ = std::fs::remove_dir(&dir);
        let _ = dir.parent().map(std::fs::remove_dir);
    }
    // Run from the folder it removes (Settings → Installed apps), or a
    // program in it still ending: Windows keeps a running program's file, so
    // the folder goes a moment after this has ended
    #[cfg(windows)]
    if dir.exists() {
        let _ = remove_dir_later(&dir, 3);
    }
    let _ = me;
    remove_autostart();
    Ok(())
}

/// Removes `dir` after about `pings - 1` seconds, from a process of its own
#[cfg(windows)]
fn remove_dir_later(dir: &Path, pings: u32) -> std::io::Result<std::process::Child> {
    use std::os::windows::process::CommandExt;
    // cmd reads its command line as it is: Rust's quoting (\" for a quote)
    // would leave it a path it cannot find
    no_window(system_program("cmd"))
        .raw_arg(format!(
            "/C ping -n {pings} 127.0.0.1 >NUL & rmdir /S /Q \"{}\"",
            dir.display()
        ))
        .spawn()
}

/// The tray and main apps still running, every signed-in user's, but not
/// this process (which is one of the same program)
fn end_other_tray_apps() {
    #[cfg(windows)]
    for name in ["retail-tray.exe", "retail-app.exe"] {
        let me = format!("PID ne {}", std::process::id());
        let _ = run_quiet("taskkill", &["/F", "/IM", name, "/FI", &me]);
    }
    #[cfg(unix)]
    for name in ["retail-tray", "retail-app"] {
        let Ok(out) = std::process::Command::new("pgrep")
            .args(["-x", name])
            .output()
        else {
            continue;
        };
        let me = std::process::id().to_string();
        for pid in String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .filter(|p| *p != me)
        {
            let _ = std::process::Command::new("kill").arg(pid).status();
        }
    }
}

/// A program without a window. This one has no console on Windows, which would
/// open one there for each it starts that wants it; what those start themselves
/// uses the same unseen one.
fn no_window(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

#[cfg(windows)]
fn run_quiet(program: &str, args: &[&str]) -> Result<(), String> {
    let out = no_window(system_program(program))
        .args(args)
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{program} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// Boot registration of the daemon (systemd, launchd, Task Scheduler), done
/// by retaild itself: `retaild service register|stop|remove`
fn daemon_service(daemon: &Path, action: &str) -> Result<(), String> {
    if !daemon.is_file() {
        return Err(format!("{} is missing", daemon.display()));
    }
    let out = no_window(daemon)
        .args(["service", action])
        .output()
        .map_err(|e| format!("{}: {e}", daemon.display()))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr)
            .trim()
            .trim_start_matches("Error: ")
            .to_string())
    }
}

/// Starts retaild as a service, asking for administrator permission: its
/// boot registration is put in place again (the current one) and started.
/// For a daemon that did not come back after an update, or was stopped.
pub fn start_daemon() -> Result<(), String> {
    let mut dir = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .parent()
        .map(Path::to_path_buf)
        .ok_or("no program folder")?;
    // Run as root: the root-only folder's, not one through a link the user can change
    if cfg!(target_os = "macos")
        && Path::new(retail_proto::programs::MACOS_DIR)
            .join("retaild")
            .is_file()
    {
        dir = PathBuf::from(retail_proto::programs::MACOS_DIR);
    }
    let daemon = dir.join(if cfg!(windows) {
        "retaild.exe"
    } else {
        "retaild"
    });
    if !daemon.is_file() {
        return Err(format!("{} is missing", daemon.display()));
    }
    start_daemon_raised(&daemon)
}

#[cfg(windows)]
fn start_daemon_raised(daemon: &Path) -> Result<(), String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, INFINITE, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    let wide = |s: &str| {
        s.encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    };
    let (verb, file, params) = (
        wide("runas"),
        wide(&daemon.display().to_string()),
        wide("service register"),
    );
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = params.as_ptr();
    info.nShow = 0; // SW_HIDE
    if unsafe { ShellExecuteExW(&mut info) } == 0 || info.hProcess.is_null() {
        return Err(tr("Administrator permission was not given.").into());
    }
    let mut code = 1u32;
    unsafe {
        WaitForSingleObject(info.hProcess, INFINITE);
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
    }
    if code == 0 {
        Ok(())
    } else {
        Err(tr("retaild could not be started.").into())
    }
}

#[cfg(target_os = "linux")]
fn start_daemon_raised(daemon: &Path) -> Result<(), String> {
    match std::process::Command::new("pkexec")
        .arg(daemon)
        .args(["service", "register"])
        .status()
    {
        Ok(s) if s.success() => Ok(()),
        Ok(_) => Err(tr("retaild could not be started.").into()),
        Err(_) => Err(format!("sudo {} service register", daemon.display())),
    }
}

#[cfg(target_os = "macos")]
fn start_daemon_raised(daemon: &Path) -> Result<(), String> {
    // The path goes in as an AppleScript string: quotes and backslashes escaped
    let path = daemon
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let script = format!(
        "do shell script quoted form of \"{path}\" & \" service register\" with administrator privileges"
    );
    match std::process::Command::new("osascript")
        .args(["-e", &script])
        .status()
    {
        Ok(s) if s.success() => Ok(()),
        _ => Err(tr("retaild could not be started.").into()),
    }
}

/// Done from the user's own process: a raised process may run as another
/// administrator, whose sign-in settings are not the user's
#[cfg(windows)]
fn autostart(tray: &Path) -> Result<(), String> {
    let value = format!("\"{}\"", tray.display());
    run_quiet(
        "reg",
        &[
            "add",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "retail",
            "/d",
            &value,
            "/f",
        ],
    )
}

#[cfg(windows)]
fn remove_autostart() {
    let _ = run_quiet(
        "reg",
        &[
            "delete",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "retail",
            "/f",
        ],
    );
}

#[cfg(target_os = "linux")]
fn autostart_file() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(config.join("autostart").join("retail-tray.desktop"))
}

#[cfg(target_os = "linux")]
fn autostart(tray: &Path) -> Result<(), String> {
    let file = autostart_file().ok_or("no home directory")?;
    std::fs::create_dir_all(file.parent().unwrap()).map_err(|e| e.to_string())?;
    let desktop = format!(
        "[Desktop Entry]\nType=Application\nName=retail\nExec={}\nX-GNOME-Autostart-enabled=true\n",
        tray.display()
    );
    std::fs::write(&file, desktop).map_err(|e| e.to_string())
}

#[cfg(target_os = "linux")]
fn remove_autostart() {
    if let Some(f) = autostart_file() {
        let _ = std::fs::remove_file(f);
    }
}

#[cfg(target_os = "macos")]
fn agent_file() -> Option<PathBuf> {
    Some(
        PathBuf::from(std::env::var_os("HOME")?).join("Library/LaunchAgents/dev.retail.tray.plist"),
    )
}

#[cfg(target_os = "macos")]
fn autostart(tray: &Path) -> Result<(), String> {
    let file = agent_file().ok_or("no home directory")?;
    std::fs::create_dir_all(file.parent().unwrap()).map_err(|e| e.to_string())?;
    let plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict><key>Label</key><string>dev.retail.tray</string>\
         <key>ProgramArguments</key><array><string>{}</string></array><key>RunAtLoad</key><true/></dict></plist>\n",
        tray.display()
    );
    std::fs::write(&file, plist).map_err(|e| e.to_string())
}

/// Has launchd start the tray app for whoever is signed in at the screen. What
/// is started in a terminal another device opened ends with it.
#[cfg(target_os = "macos")]
fn start_agent() -> bool {
    // SAFETY: a plain system call
    let gui = format!("gui/{}", unsafe { libc::getuid() });
    let launchctl = |args: &[&str]| {
        std::process::Command::new("/bin/launchctl")
            .args(args)
            .output()
            .is_ok_and(|o| o.status.success())
    };
    // Known since the last sign-in, unless it was installed after that
    launchctl(&["kickstart", &format!("{gui}/dev.retail.tray")])
        || agent_file().is_some_and(|f| launchctl(&["bootstrap", &gui, &f.display().to_string()]))
}

#[cfg(target_os = "macos")]
fn remove_autostart() {
    if let Some(f) = agent_file() {
        let _ = std::fs::remove_file(f);
    }
}

#[cfg(windows)]
fn is_admin() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    // SAFETY: the token handle is ours and closed; the buffer is the size given
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

/// A Windows program from System32 (`reg`, `taskkill`, `cmd`, PowerShell),
/// never one of the same name in the folder this runs from, which for an
/// installer is Downloads
#[cfg(windows)]
pub fn system_program(name: &str) -> std::path::PathBuf {
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buf = [0u16; 260];
    // SAFETY: the buffer's length is passed
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    let dir = if n > 0 && n < buf.len() {
        String::from_utf16_lossy(&buf[..n])
    } else {
        r"C:\Windows\System32".to_string()
    };
    let dir = std::path::PathBuf::from(dir);
    match name {
        "powershell" => dir
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe"),
        _ => dir.join(format!("{name}.exe")),
    }
}

#[cfg(unix)]
fn is_admin() -> bool {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
}

/// Runs this executable with `--install` as administrator and waits for it
#[cfg(windows)]
fn elevate(me: &Path, o: &Opts, tick: impl FnMut()) -> Result<i32, String> {
    elevate_with(me, "--install", o, tick)
}

/// Waits for `child`, calling `tick` now and then
#[cfg(unix)]
fn wait_ticking(mut child: std::process::Child, mut tick: impl FnMut()) -> std::io::Result<i32> {
    loop {
        if let Some(s) = child.try_wait()? {
            tick();
            return Ok(s.code().unwrap_or(1));
        }
        tick();
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Runs this executable with `step` as administrator, calling `tick` now
/// and then until it ends
#[cfg(windows)]
fn elevate_with(me: &Path, step: &str, o: &Opts, mut tick: impl FnMut()) -> Result<i32, String> {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    let wide = |s: &str| {
        s.encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    };
    let mut params = vec![step.to_string()];
    params.extend(o.forward().into_iter().map(|a| format!("\"{a}\"")));
    let (verb, file, params) = (
        wide("runas"),
        wide(&me.display().to_string()),
        wide(&params.join(" ")),
    );
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = params.as_ptr();
    // Windows applies this to the program's first window: hidden for the
    // install step, which has none, shown for the installer window
    info.nShow = if step == "--raised-window" { 1 } else { 0 }; // SW_SHOWNORMAL, SW_HIDE
    if unsafe { ShellExecuteExW(&mut info) } == 0 || info.hProcess.is_null() {
        return Err("administrator permission was not given".into());
    }
    while unsafe { WaitForSingleObject(info.hProcess, 300) } == WAIT_TIMEOUT {
        tick();
    }
    let mut code = 1u32;
    unsafe {
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
    }
    Ok(code as i32)
}

#[cfg(target_os = "linux")]
fn elevate(me: &Path, o: &Opts, tick: impl FnMut()) -> Result<i32, String> {
    let mut args = vec![me.display().to_string(), "--install".to_string()];
    args.extend(o.forward());
    match std::process::Command::new("pkexec").args(&args).spawn() {
        Ok(child) => wait_ticking(child, tick).map_err(|e| format!("pkexec: {e}")),
        Err(_) => {
            // Neither the answer's file nor the code's is there by then
            let by_hand = Opts {
                result: None,
                invite_file: None,
                ..o.clone()
            };
            args.truncate(2);
            args.extend(by_hand.forward());
            if o.invite_file.is_some() {
                args.push("--invite <code>".into());
            }
            Err(format!(
                "pkexec was not found. Run as root instead:\n  sudo {}",
                args.join(" ")
            ))
        }
    }
}

#[cfg(target_os = "macos")]
fn elevate(me: &Path, o: &Opts, tick: impl FnMut()) -> Result<i32, String> {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let mut cmd = format!(
        "RETAIL_INSTALL_UID={uid} '{}' --install",
        me.display().to_string().replace('\'', "'\\''")
    );
    for a in o.forward() {
        cmd.push_str(&format!(" '{}'", a.replace('\'', "'\\''")));
    }
    let script = format!(
        "do shell script \"{}\" with administrator privileges",
        cmd.replace('\\', "\\\\").replace('"', "\\\"")
    );
    std::process::Command::new("osascript")
        .args(["-e", &script])
        .spawn()
        .and_then(|child| wait_ticking(child, tick))
        .map_err(|e| format!("osascript: {e}"))
}

#[cfg(windows)]
fn message(title: &str, text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONINFORMATION, MB_OK, MessageBoxW};
    let wide = |s: &str| {
        s.encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    };
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            wide(text).as_ptr(),
            wide(title).as_ptr(),
            MB_OK | MB_ICONINFORMATION,
        )
    };
}

#[cfg(windows)]
fn confirm(title: &str, text: &str, _yes: &str) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IDYES, MB_ICONQUESTION, MB_YESNO, MessageBoxW,
    };
    let wide = |s: &str| {
        s.encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    };
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            wide(text).as_ptr(),
            wide(title).as_ptr(),
            MB_YESNO | MB_ICONQUESTION,
        ) == IDYES
    }
}

#[cfg(target_os = "macos")]
fn message(title: &str, text: &str) {
    let script = format!(
        "display dialog \"{}\" with title \"{title}\" buttons {{\"OK\"}} default button 1",
        text.replace('"', "'")
    );
    let _ = std::process::Command::new("osascript")
        .args(["-e", &script])
        .status();
}

#[cfg(target_os = "macos")]
fn confirm(title: &str, text: &str, yes: &str) -> bool {
    let script = format!(
        "display dialog \"{}\" with title \"{title}\" buttons {{\"{}\", \"{yes}\"}} default button 2 cancel button 1",
        text.replace('"', "'"),
        tr("Cancel")
    );
    std::process::Command::new("osascript")
        .args(["-e", &script])
        .status()
        .is_ok_and(|s| s.success())
}

/// A dialog (zenity) on a desktop, otherwise the terminal
#[cfg(target_os = "linux")]
fn message(title: &str, text: &str) {
    let shown = has_desktop()
        && std::process::Command::new("zenity")
            .args(["--info", "--title", title, "--text", text])
            .status()
            .is_ok_and(|s| s.success());
    if !shown {
        println!("{text}");
    }
}

#[cfg(target_os = "linux")]
fn confirm(title: &str, text: &str, yes: &str) -> bool {
    if std::env::var_os("RETAIL_INSTALL_YES").is_some() {
        return true;
    }
    // zenity exits 1 for "no" and 5 or more when it could not ask
    if has_desktop()
        && let Ok(s) = std::process::Command::new("zenity")
            .args([
                "--question",
                "--title",
                title,
                "--text",
                text,
                "--ok-label",
                yes,
                "--cancel-label",
                tr("Cancel"),
            ])
            .status()
        && matches!(s.code(), Some(0 | 1))
    {
        return s.success();
    }
    print!("{text} [y/N] ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).is_ok() && matches!(line.trim(), "y" | "Y" | "yes")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As under "C:\Program Files": a path with a space
    #[cfg(windows)]
    #[test]
    fn removes_a_folder_with_a_space_later() {
        let dir = std::env::temp_dir().join(format!("retail test {}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("file.txt"), "x").unwrap();
        let status = remove_dir_later(&dir, 1).unwrap().wait().unwrap();
        assert!(status.success());
        assert!(!dir.exists());
    }

    #[test]
    fn a_raised_step_reports_its_stage_through_the_result_file() {
        let f = std::env::temp_dir().join(format!("retail-stage-test-{}", std::process::id()));
        std::fs::write(&f, "").unwrap();
        let o = Opts::parse(&["--result".into(), f.display().to_string()]);
        set_stage(Stage::Service, &o);
        STAGE.store(0, std::sync::atomic::Ordering::Relaxed);
        read_stage(&f);
        assert_eq!(stage(), Stage::Service);
        // The final answer replaces it and is not read as a stage
        write_result(&f, "retaild did not start");
        read_stage(&f);
        assert_eq!(stage(), Stage::Service);
        let _ = std::fs::remove_file(&f);
    }

    #[test]
    fn a_raised_step_passes_on_all_it_knows() {
        let e = Failure {
            text: "No answer\nIs it on?".into(),
            detail: Some("HTTPS: timed out\nREALITY: refused".into()),
        };
        assert_eq!(read(&written(&e)), e);
        assert_eq!(read("disk full"), "disk full".to_string().into());
    }

    #[test]
    fn a_code_is_never_on_the_raised_steps_command_line() {
        let args = |o: &Opts| o.forward().join(" ");
        let manifest = |invite: &str| -> Manifest {
            serde_json::from_value(serde_json::json!({
                "invite": invite, "files": [], "base_len": 0,
            }))
            .unwrap()
        };
        let given = Opts::parse(&["--invite".into(), "retail1typed".into()]);
        assert_eq!(given.code(&manifest("retail1packed")), Some("retail1typed"));
        let (raised, handed) = given.raised(Path::new("answer")).unwrap();
        let file = handed.as_ref().unwrap().0.clone();
        assert!(!args(&raised).contains("retail1") && args(&raised).contains("--invite-file"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // What the raised step makes of them
        let there = Opts::parse(&raised.forward());
        let code = Handed::read(there.invite_file.as_ref().unwrap()).unwrap();
        assert_eq!(code, "retail1typed");
        drop(handed);
        assert!(!file.exists() && Handed::read(&file).is_err());
        // The package's own code is in the package
        let none = Opts::parse(&[]);
        assert_eq!(none.code(&manifest("retail1packed")), Some("retail1packed"));
        assert_eq!(none.code(&manifest("")), None);
        let (raised, handed) = none.raised(Path::new("answer")).unwrap();
        assert!(handed.is_none() && !args(&raised).contains("invite"));
    }

    #[test]
    fn extracts_ranges() {
        let dir = std::env::temp_dir().join(format!("retail-install-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src_path = dir.join("pkg");
        std::fs::write(&src_path, b"TRAYdaemoncli").unwrap();
        let mut src = File::open(&src_path).unwrap();
        let part = |offset, len| PackedFile {
            name: "x".into(),
            offset,
            len,
            size: None,
        };
        copy_out(&mut src, &part(4, 6), &dir.join("retaild")).unwrap();
        copy_out(&mut src, &part(0, 4), &dir.join("retail-tray")).unwrap();
        // One that is cut short does not replace the program there
        assert!(copy_out(&mut src, &part(4, 60), &dir.join("retaild")).is_err());
        assert_eq!(std::fs::read(dir.join("retaild")).unwrap(), b"daemon");
        assert_eq!(std::fs::read(dir.join("retail-tray")).unwrap(), b"TRAY");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Fetched when newer than both, else the newer of the two
    #[cfg(unix)]
    #[test]
    fn the_newest_programs_are_put_in_place() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("retail-choose-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let o = Opts::parse(&[]);
        let choose = |out: &str, there: Option<&str>| {
            // The installer's retaild: `newest THAN DIR FILES...`
            let script = format!(
                "#!/bin/sh\necho \"$2\" > \"{}/than\"\n{out}\n",
                dir.display()
            );
            std::fs::write(dir.join("package"), &script).unwrap();
            for f in ["retaild", "retail-tray"] {
                let to = dir.join(f);
                let _ = std::fs::remove_file(&to);
                if let Some(v) = there {
                    std::fs::write(&to, format!("#!/bin/sh\necho retaild {v}\n")).unwrap();
                    std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o755)).unwrap();
                }
            }
            let file = PackedFile {
                name: "retaild".into(),
                offset: 0,
                len: script.len() as u64,
                size: None,
            };
            let m = Manifest {
                invite: String::new(),
                network: String::new(),
                files: vec![file],
                base_len: 0,
            };
            let mut src = File::open(dir.join("package")).unwrap();
            let got = super::choose(&mut src, &m, &o, &dir);
            let than = std::fs::read_to_string(dir.join("than")).unwrap();
            let kind = match &got {
                Programs::Own => "own",
                Programs::Kept(_) => "kept",
                Programs::Fetched(new, _) => {
                    assert!(new.join("retaild").is_file());
                    "fetched"
                }
            };
            assert_eq!(dir.join("retail-new").exists(), kind == "fetched");
            (kind, got.version().to_string(), than.trim().to_string())
        };
        let own = env!("CARGO_PKG_VERSION");
        let is = |a: &str, b: &str, c: &str| (a.to_string(), b.to_string(), c.to_string());
        let choose = |out: &str, there| {
            let (a, b, c) = choose(out, there);
            is(a, &b, &c)
        };
        let fetch = "echo newer 999.1.0; echo x > \"$3/retaild\"";
        assert_eq!(choose(fetch, None), is("fetched", "999.1.0", own));
        assert_eq!(
            choose(fetch, Some("998.0.0")),
            is("fetched", "999.1.0", "998.0.0")
        );
        // There is none, or it cannot be had
        for out in [
            "",
            "echo error offline",
            "echo newer 999.1.0; echo error cut",
            "exit 1",
        ] {
            assert_eq!(choose(out, None), is("own", own, own), "{out}");
            assert_eq!(choose(out, Some("0.9.0")), is("own", own, own), "{out}");
            assert_eq!(
                choose(out, Some("998.0.0")),
                is("kept", "998.0.0", "998.0.0"),
                "{out}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
