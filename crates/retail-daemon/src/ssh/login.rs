//! The system's own SSH server, started for one connection that has been
//! allowed already. It gets the accepted TCP socket itself (macOS ends a login
//! whose server has none), runs as the account it opens and never as root,
//! and reads a configuration made for this connection only: nothing of the
//! system's SSH, nor of the user's `~/.ssh`, is read or changed.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use retail_proto::Key;
use retail_proto::api::SshUnavailable;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::store::Account;
use super::wire::{OneKey, plain_account, public_line};
use processes::Process;

/// The daemon runs itself with this to become the account (macOS)
const BECOME: &str = "ssh-login";
/// How long what a terminal started may take to end by itself
const GRACE: Duration = Duration::from_millis(500);
/// How often at most it is looked into what the server says: how much that is
/// is up to the device
const HEAR: Duration = Duration::from_millis(50);
/// How long a login's first process is looked for almost without a pause
const BUSY: Duration = Duration::from_millis(200);
/// How often the numbers of sessions that have ended are dropped
const TIDY: Duration = Duration::from_secs(5);

fn sshd() -> Option<&'static str> {
    ["/usr/sbin/sshd", "/usr/bin/sshd"]
        .into_iter()
        .find(|p| Path::new(p).is_file())
}

fn root() -> bool {
    // SAFETY: geteuid has no preconditions
    unsafe { libc::geteuid() == 0 }
}

pub fn unavailable() -> Option<SshUnavailable> {
    if cfg!(target_os = "android") {
        return Some(SshUnavailable::System);
    }
    if sshd().is_none() {
        return Some(SshUnavailable::NoSshd);
    }
    // retaild's own service may do so little that no login could work inside
    let systemd = Path::new("/run/systemd/system").is_dir();
    (cfg!(target_os = "linux") && root() && !systemd).then_some(SshUnavailable::NoSystemd)
}

/// The account of a user of this computer. Without root there is only one
/// that can be opened, the daemon's own.
pub fn account(uid: &Option<u32>, named: Option<&str>) -> Result<Account> {
    let uid = *uid;
    // SAFETY: geteuid has no preconditions
    let me = unsafe { libc::geteuid() };
    let account = match (me, uid, named) {
        (0, Some(0), Some(name)) => by_name(name)?,
        (0, Some(0), None) => bail!("root has no terminal to give: name an account"),
        (0, Some(uid), _) => by_uid(uid)?,
        (0, None, _) => bail!("cannot tell which account is asking"),
        (me, ..) => by_uid(me)?,
    };
    // Not in one's own instead: the other may have been named because it can
    // do less
    let by_name = me == 0 && uid == Some(0);
    ensure!(
        by_name || named.is_none_or(|n| n == account.name),
        "only root can open terminals in another account than its own (use sudo)"
    );
    ensure!(account.uid != 0, "terminals never open as root");
    ensure!(
        plain_account(&account.name),
        "the account name {:?} cannot be used for this",
        account.name
    );
    ensure!(
        !expired(&account.name),
        "the account {} has expired",
        account.name
    );
    Ok(account)
}

/// Whether the administrator let the account expire. The system's own SSH
/// server looks, but this one runs as the account, which may not.
#[cfg(target_os = "linux")]
fn expired(name: &str) -> bool {
    let Ok(name) = std::ffi::CString::new(name) else {
        return true;
    };
    // One at a time: the answer is in memory the next call writes to
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ONE.lock().unwrap();
    // SAFETY: null, or an entry that stays valid until the next call
    let day = unsafe { libc::getspnam(name.as_ptr()).as_ref() }.map(|s| s.sp_expire);
    let today = (super::now() / 86_400) as libc::c_long;
    // Some systems let not even root's services read this
    if day.is_none()
        && let Err(e) = std::fs::File::open("/etc/shadow")
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::warn!("cannot tell whether an account has expired: /etc/shadow: {e}")
        });
    }
    // Negative: never. No entry, or none this service may read: not known.
    day.is_some_and(|day| day >= 0 && today >= day)
}

#[cfg(not(target_os = "linux"))]
fn expired(_name: &str) -> bool {
    false
}

fn entry(
    look: impl Fn(*mut libc::passwd, *mut libc::c_char, usize, *mut *mut libc::passwd) -> i32,
) -> Result<Account> {
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    // SAFETY: an all-zero passwd is valid, and is only read once filled in
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found = std::ptr::null_mut();
    let e = look(&mut pw, buf.as_mut_ptr(), buf.len(), &mut found);
    ensure!(e == 0 && !found.is_null(), "no such account");
    // SAFETY: filled in, and its strings are in `buf`
    let name = unsafe { std::ffi::CStr::from_ptr(pw.pw_name) };
    Ok(Account {
        name: name.to_str().context("the account's name")?.to_string(),
        uid: pw.pw_uid,
        sid: None,
    })
}

fn by_uid(uid: u32) -> Result<Account> {
    // SAFETY: the pointers come from `entry` and are valid for the call
    entry(|pw, buf, len, out| unsafe { libc::getpwuid_r(uid, pw, buf, len, out) })
}

fn by_name(name: &str) -> Result<Account> {
    let name = std::ffi::CString::new(name)?;
    // SAFETY: as above
    entry(|pw, buf, len, out| unsafe { libc::getpwnam_r(name.as_ptr(), pw, buf, len, out) })
}

/// Every switch is written out, whatever this sshd's defaults are
fn config(dir: &Path, account: &str, client: &Key) -> String {
    let key = public_line(client);
    format!(
        "HostKey \"{}\"
AuthorizedKeysFile none
AuthorizedKeysCommand /bin/echo restrict,pty {key}
AuthorizedKeysCommandUser {account}
AllowUsers {account}
AuthenticationMethods publickey
PubkeyAuthentication yes
PasswordAuthentication no
KbdInteractiveAuthentication no
HostbasedAuthentication no
PermitEmptyPasswords no
PermitRootLogin no
UsePAM no
LoginGraceTime 30
DisableForwarding yes
AllowAgentForwarding no
AllowTcpForwarding no
AllowStreamLocalForwarding no
X11Forwarding no
PermitTunnel no
GatewayPorts no
PermitUserRC no
PermitUserEnvironment no
AcceptEnv LANG LC_*
UseDNS no
PidFile none
ClientAliveInterval 15
ClientAliveCountMax 3
MaxSessions 1
LogLevel DEBUG1
",
        dir.join("host").display()
    )
}

/// What one connection needs, in a folder of its own
pub struct Login {
    dir: PathBuf,
    account: Account,
    pub host: Key,
}

/// Dropped before its end, it takes everything along
pub struct Running {
    child: tokio::process::Child,
    login: Login,
    /// The unit, where systemd runs it. It ends with all that is in it.
    unit: Option<String>,
    /// Elsewhere what was seen of it: the server, then the first process of
    /// the login, which leads a session that its children stay in when their
    /// parents are gone
    seen: Vec<Process>,
    says: Arc<Says>,
    log: JoinHandle<()>,
    /// When that was last looked into
    heard: Instant,
    /// Since when that first process is looked for
    looking: Option<Instant>,
    /// When it was last said that one begins, and looked for without a pause
    begun: Option<Instant>,
    /// When `seen` was last gone through
    tidied: Instant,
    /// Closed by itself: what is left only hears so
    closed: bool,
    over: bool,
}

/// What the server tells about the first process of a login
#[derive(Debug, PartialEq)]
enum Said {
    /// It is started now
    Begins,
    /// It has ended, and may have left others behind. Often it was too short
    /// to be seen: `ssh host 'program &'`.
    Over(u32),
}

/// A device can put such lines there too: sshd repeats some of what it is sent,
/// line breaks included. So they only say when, and where, to look.
fn said(line: &str) -> Option<Said> {
    match line.strip_prefix("debug1: session_by_pid: pid ") {
        Some(pid) => pid.parse().ok().filter(|p| *p > 1).map(Said::Over),
        None => (line.starts_with("Starting session: ")).then_some(Said::Begins),
    }
}

/// What the server has said and nobody has looked into yet. Only so much of
/// it: a device can have it write a hundred thousand lines a second.
#[derive(Default)]
struct Says {
    told: Mutex<Told>,
    new: Notify,
}

#[derive(Default)]
struct Told {
    begins: bool,
    over: Vec<u32>,
}

impl Says {
    fn tell(&self, said: Said) {
        let mut told = self.told.lock().unwrap();
        match said {
            Said::Begins => told.begins = true,
            // A login has one. What a device leaves out by naming others it
            // could have hidden without: by a session of its own.
            Said::Over(pid) if told.over.len() < 8 && !told.over.contains(&pid) => {
                told.over.push(pid)
            }
            Said::Over(_) => return,
        }
        self.new.notify_one();
    }
}

/// Where those folders are. As root in one that other accounts can enter,
/// since the server runs as one of them.
pub fn dir(state_dir: &Path) -> PathBuf {
    if !root() {
        state_dir.join("ssh")
    } else if cfg!(target_os = "macos") {
        "/private/var/retail/ssh".into()
    } else {
        "/run/retail-ssh".into()
    }
}

fn this_program() -> std::io::Result<PathBuf> {
    // Tests are another program, without its `main`
    #[cfg(test)]
    if let Some(retaild) = std::env::var_os("RETAILD") {
        return Ok(retaild.into());
    }
    std::env::current_exe()
}

fn unit(id: &str) -> String {
    format!("retail-ssh-{id}.service")
}

impl Login {
    pub fn new(base: &Path, id: &str, account: &Account, client: &Key) -> Result<Self> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, chown};
        ensure!(
            !expired(&account.name),
            "the account {} has expired",
            account.name
        );
        if root() {
            retail_proto::programs::make_root_only(base).map_err(|e| {
                // Updates replace the programs, not the service they run in
                match e.kind() {
                    std::io::ErrorKind::ReadOnlyFilesystem => anyhow::anyhow!(
                        "the service here is an older one; run `sudo retaild service register` once"
                    ),
                    _ => anyhow::Error::from(e).context(format!("the folder {}", base.display())),
                }
            })?;
        } else {
            std::fs::create_dir_all(base)?;
        }
        let dir = base.join(id);
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let host = OneKey::new()?;
        let login = Login {
            dir,
            account: account.clone(),
            host: host.public,
        };
        for (name, text) in [
            ("host", host.private()),
            ("config", config(&login.dir, &account.name, client)),
        ] {
            use std::io::Write;
            let path = login.dir.join(name);
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            f.write_all(text.as_bytes())?;
            if root() {
                chown(&path, Some(account.uid), None)?;
            }
        }
        if root() {
            // Read by the account, but not its to put anything in
            std::fs::set_permissions(&login.dir, std::fs::Permissions::from_mode(0o711))?;
        }
        Ok(login)
    }

    /// Whether the system's sshd takes such a configuration, to say so when
    /// it is turned on rather than when someone connects
    pub fn check(base: &Path, account: &Account) -> Result<()> {
        let id = format!("check-{:016x}", rand::random::<u64>());
        let login = Login::new(base, &id, account, &super::wire::random())?;
        let (mut c, _) = login.command(&["-t"])?;
        let out = c.stdin(Stdio::null()).output()?;
        let said = String::from_utf8_lossy(&out.stderr);
        ensure!(
            out.status.success(),
            "the system's SSH server does not start: {}",
            said.trim()
        );
        Ok(())
    }

    /// The server with its configuration, run as the account
    fn command(&self, args: &[&str]) -> Result<(Command, Option<String>)> {
        let sshd = sshd().context("no SSH server (sshd) is installed")?;
        let config = self.dir.join("config");
        if !root() {
            let mut c = Command::new(sshd);
            c.args(args).arg("-f").arg(config);
            return Ok((c, None));
        }
        if cfg!(target_os = "macos") {
            let mut c = Command::new(this_program()?);
            c.args([BECOME, &self.account.uid.to_string()]);
            c.arg(sshd).args(args).arg("-f").arg(config);
            return Ok((c, None));
        }
        // In a service of its own: this one's may do next to nothing, and so
        // would the terminal. It ends with everything started in it.
        let id = self.dir.file_name().unwrap_or_default().to_string_lossy();
        let unit = unit(&id);
        let mut c = Command::new("systemd-run");
        c.args(["--quiet", "--collect", "--no-ask-password", "--pipe"]);
        // Says so if the server cannot be started
        c.arg("--service-type=exec");
        c.arg(format!("--unit={unit}"));
        c.arg(format!("--uid={}", self.account.name));
        c.args([
            "--property=TimeoutStopSec=1",
            "--property=SuccessExitStatus=255",
        ]);
        c.arg(sshd).args(args).arg("-f").arg(config);
        Ok((c, Some(unit)))
    }

    /// Hands the connection over
    pub fn start(self, conn: &std::net::TcpStream) -> Result<Running> {
        use std::os::fd::OwnedFd;
        conn.set_nonblocking(false)?;
        let (mut c, unit) = self.command(&["-i", "-e"])?;
        c.env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .current_dir("/")
            .stdin(OwnedFd::from(conn.try_clone()?))
            .stdout(OwnedFd::from(conn.try_clone()?))
            .stderr(Stdio::piped());
        let mut child = tokio::process::Command::from(c)
            .spawn()
            .context("starting the SSH server")?;
        let says = Arc::new(Says::default());
        let err = child.stderr.take().context("what the server says")?;
        let seen = child.id().and_then(processes::one).into_iter().collect();
        let now = Instant::now();
        let running = Running {
            child,
            login: self,
            looking: unit.is_none().then_some(now),
            begun: None,
            unit,
            seen,
            log: tokio::spawn(log(err, says.clone())),
            says,
            // The first thing it says counts at once
            heard: now - HEAR,
            tidied: now,
            closed: false,
            over: false,
        };
        running.note()?;
        Ok(running)
    }
}

impl Drop for Login {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn log(err: tokio::process::ChildStderr, says: Arc<Says>) {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut lines = BufReader::new(err).lines();
    let mut left = 100;
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(said) = said(line.trim_end()) {
            says.tell(said);
        }
        if left > 0 && !line.starts_with("debug1: ") {
            left -= 1;
            tracing::debug!("sshd: {}", line.escape_debug());
        }
    }
}

impl Running {
    /// The files are of no use once someone has logged in, or can no longer
    pub fn forget_files(&self) {
        for name in ["host", "config"] {
            let _ = std::fs::remove_file(self.login.dir.join(name));
        }
    }

    /// For a daemon started after this one was killed
    fn note(&self) -> std::io::Result<()> {
        std::fs::write(
            self.login.dir.join("pids"),
            noted(&processes::boot(), &self.seen),
        )
    }

    /// Remembers the first processes of logins, and no longer those that have
    /// left nothing behind, since their numbers are given out again. Says
    /// whether one of these is new and has.
    fn remember(&mut self, first: Vec<Process>) -> bool {
        self.tidied = Instant::now();
        let before = self.seen.clone();
        for f in first {
            if !self.seen.iter().any(|s| s.pid == f.pid) {
                self.seen.push(f);
            }
        }
        let left = processes::left(&self.seen);
        let server = before.first().map(|s| s.pid);
        self.seen
            .retain(|s| Some(s.pid) == server || left.contains(&s.pid));
        if self.seen == before {
            return false;
        }
        if let Err(e) = self.note() {
            tracing::debug!("noting a terminal's processes: {e}");
        }
        self.seen.iter().any(|s| !before.contains(s))
    }

    /// Looks into what the server has said since the last time
    fn hear(&mut self) {
        self.heard = Instant::now();
        let told = std::mem::take(&mut *self.says.told.lock().unwrap());
        let Some(server) = self.seen.first().filter(|_| self.unit.is_none()) else {
            return;
        };
        let (since, uid) = (server.started, self.login.account.uid);
        let over: Vec<Process> = (told.over.iter())
            .map(|pid| Process::ended(*pid, since, uid))
            .collect();
        if !over.is_empty() && self.remember(over) {
            self.looking = None;
        }
        // One that begins comes after those that have ended
        if told.begins {
            let now = self.heard;
            if self.begun.is_none_or(|b| now - b > BUSY * 10) {
                self.begun = Some(now);
                self.looking = Some(now);
            } else {
                // A device can say so all the time
                self.looking.get_or_insert(now - BUSY);
            }
            self.look();
        }
    }

    fn look(&mut self) {
        if let Some(first) = processes::login(&self.seen) {
            self.looking = None;
            self.remember(vec![first]);
        }
    }

    /// When the terminal is closed at either end
    pub async fn ended(&mut self) {
        loop {
            // Often at first: a login takes a moment, and a connection lost
            // before it was seen leaves its command running
            let wait = self.looking.map(|since| match since.elapsed() {
                e if e < BUSY => Duration::from_millis(2),
                e if e < BUSY * 15 => Duration::from_millis(20),
                _ => Duration::from_millis(200),
            });
            let (says, heard) = (self.says.clone(), self.heard);
            let told = async {
                tokio::time::sleep_until(heard + HEAR).await;
                says.new.notified().await;
            };
            let tidy = tokio::time::sleep_until(self.tidied + TIDY);
            tokio::select! {
                _ = self.child.wait() => break,
                _ = told => self.hear(),
                _ = tokio::time::sleep(wait.unwrap_or_default()), if wait.is_some() => self.look(),
                _ = tidy, if self.unit.is_none() => {
                    self.remember(Vec::new());
                }
            }
        }
        // What it said last
        if !self.log.is_finished() {
            let _ = tokio::time::timeout(Duration::from_secs(1), &mut self.log).await;
        }
        self.hear();
    }

    /// It ended by itself. What was started in it hears so, as when a
    /// terminal's window is closed: a command that had no terminal would
    /// otherwise go on, with nobody to see or end it.
    pub fn hang_up(mut self) {
        if self.unit.is_some() {
            self.over = true;
            return;
        }
        self.closed = true;
        self.forget_files();
        tokio::spawn(async move {
            // What is started to outlive its terminal gets to say so first:
            // `ssh host 'nohup program &'` is over before that program runs
            tokio::time::sleep(GRACE).await;
            drop(self);
        });
    }

    /// Ends it now, with whatever was started in it and is still its own. Not
    /// just the server: a command without a terminal goes on without it.
    pub async fn end(mut self, conn: &std::net::TcpStream) {
        // Listed before the connection is cut: the server leaves at once, and
        // without it the others cannot be found any more
        let all = match self.unit {
            Some(_) => Vec::new(),
            None => self.hold().await,
        };
        let _ = conn.shutdown(std::net::Shutdown::Both);
        match &self.unit {
            Some(unit) => stop_unit(unit).await,
            None => end_all([&self.seen[..], &all].concat()).await,
        }
        self.over = true;
        let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
    }

    /// All that belongs to it, with the server stopped: it could be about to
    /// start the login's first process
    async fn hold(&mut self) -> Vec<Process> {
        let session = self.seen.first().map(|s| s.session);
        let mut all: Vec<Process> = Vec::new();
        let mut quiet = 0;
        for _ in 0..50 {
            let new: Vec<Process> = (processes::family(&[&self.seen[..], &all].concat())
                .into_iter())
            .filter(|p| !(all.iter()).any(|a| a.pid == p.pid && a.started == p.started))
            .collect();
            (new.iter().filter(|p| Some(p.session) == session))
                .for_each(|p| p.signal(libc::SIGSTOP));
            quiet = if new.is_empty() { quiet + 1 } else { 0 };
            all.extend(new);
            if quiet == 3 {
                break;
            }
            // Only once it is stopped, or a device that keeps it talking would
            // keep its terminal
            self.hear();
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        all
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.over {
            return;
        }
        match self.unit.take() {
            Some(unit) => {
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    rt.spawn(async move { stop_unit(&unit).await });
                }
            }
            None => {
                self.hear();
                let left = processes::family(&self.seen);
                match self.closed {
                    true => left.iter().for_each(|p| p.signal(libc::SIGHUP)),
                    false => processes::kill(&[&self.seen[..], &left].concat()),
                }
            }
        }
    }
}

async fn stop_unit(unit: &str) {
    let out = tokio::process::Command::new("systemctl")
        .args(["--no-ask-password", "stop", unit])
        .stdin(Stdio::null())
        .output()
        .await;
    match out {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            let said = String::from_utf8_lossy(&o.stderr);
            tracing::debug!("ending a terminal: {}", said.trim());
        }
        Err(e) => tracing::warn!("ending a terminal: {e}"),
    }
}

/// With the first processes of logins, also those that are gone: by them is
/// found what the others start when they are told to end
async fn end_all(all: Vec<Process>) {
    for signal in [libc::SIGHUP, libc::SIGTERM] {
        all.iter().for_each(|p| p.signal(signal));
    }
    tokio::time::sleep(GRACE).await;
    processes::kill(&all);
}

/// As `clean_up` reads it
pub fn noted(boot: &str, seen: &[Process]) -> String {
    let line = |p: &Process| {
        let heard = u8::from(p.heard);
        format!("{} {} {} {} {heard}\n", p.pid, p.started, p.session, p.uid)
    };
    format!("{boot}\n{}", seen.iter().map(line).collect::<String>())
}

/// What a daemon that was killed left running, before anyone can use it again
pub async fn clean_up(base: &Path) {
    // Whatever is in the folder: systemd empties it when the service ends
    if cfg!(target_os = "linux") && root() && Path::new("/run/systemd/system").is_dir() {
        stop_unit(&unit("*")).await;
    }
    let left = std::fs::read_dir(base).into_iter().flatten().flatten();
    for dir in left.map(|e| e.path()) {
        let was = std::fs::read_to_string(dir.join("pids")).unwrap_or_default();
        let mut lines = was.lines();
        // The numbers mean something else after a restart of the computer
        let now = lines.next() == Some(&processes::boot());
        let seen: Vec<Process> = (lines.filter(|_| now))
            .filter_map(|l| {
                let mut n = l.split(' ').map(|n| n.parse::<u64>().ok());
                let mut next = || n.next().flatten();
                Some(Process {
                    pid: next()? as u32,
                    started: next()?,
                    session: next()? as u32,
                    uid: next()? as u32,
                    heard: next()? != 0,
                    parent: 0,
                })
            })
            .collect();
        let all = processes::family(&seen);
        if !all.is_empty() {
            tracing::info!("ending a terminal the last run left open");
            end_all([seen, all].concat()).await;
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// `retaild ssh-login <uid> <program> <args...>`: becomes the account for
/// good, then the program. In a process of its own, since looking up an
/// account's groups is not safe between fork and exec.
pub fn become_account() -> Option<anyhow::Error> {
    let mut args = std::env::args_os().skip(1);
    if args.next()? != BECOME {
        return None;
    }
    let run = move || -> Result<()> {
        use std::os::unix::process::CommandExt;
        let uid = args.next().and_then(|u| u.to_str()?.parse::<u32>().ok());
        let uid = uid.context("which account?")?;
        ensure!(uid != 0, "terminals never open as root");
        // SAFETY: getpwuid returns null or an entry that stays valid until the
        // next call; nothing else runs in this process
        unsafe {
            let pw = libc::getpwuid(uid);
            ensure!(!pw.is_null(), "no such account");
            let gid = (*pw).pw_gid;
            #[cfg(target_os = "macos")]
            let group = gid as libc::c_int;
            #[cfg(not(target_os = "macos"))]
            let group = gid;
            ensure!(
                libc::initgroups((*pw).pw_name, group) == 0
                    && libc::setgid(gid) == 0
                    && libc::setuid(uid) == 0,
                "becoming the account: {}",
                std::io::Error::last_os_error()
            );
            ensure!(libc::setuid(0) != 0, "still root");
        }
        let program = args.next().context("which program?")?;
        Err(Command::new(program).args(args).exec().into())
    };
    run().err()
}

pub mod processes {
    use std::collections::{HashMap, HashSet};

    /// A process, told apart from a later one with the same number
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct Process {
        pub pid: u32,
        /// 0 if not known
        pub parent: u32,
        pub session: u32,
        pub started: u64,
        /// The account it was started by, also where it can do more by now
        /// (macOS; elsewhere retaild only looks for its own account's)
        pub uid: u32,
        /// Only the server told of it, or of the one it was found by. A device
        /// may have said so, and is to end nothing that its terminal could
        /// not: with this one, only what runs in the same account counts.
        pub heard: bool,
    }

    impl Process {
        /// One that led a session, of this account and begun after `since`,
        /// and is gone: all that is known if only the server told of it
        pub fn ended(pid: u32, since: u64, uid: u32) -> Self {
            Process {
                pid,
                parent: 0,
                session: pid,
                started: since,
                uid,
                heard: true,
            }
        }

        fn is(&self, p: &Process) -> bool {
            (self.pid, self.started) == (p.pid, p.started)
        }

        fn alive(&self) -> bool {
            one(self.pid).is_some_and(|p| p.started == self.started)
        }

        pub fn signal(&self, signal: libc::c_int) {
            if self.pid > 1 && self.alive() {
                // SAFETY: a plain system call; the process was just seen
                unsafe { libc::kill(self.pid as libc::pid_t, signal) };
            }
        }
    }

    pub fn now() -> Vec<Process> {
        all().into_iter().filter_map(one).collect()
    }

    /// Those of `now` that are one of `seen` or in a session that one of them
    /// began, with that one
    fn direct(seen: &[Process], now: &[Process]) -> Vec<(Process, Process)> {
        let seen: HashMap<u32, &Process> = seen.iter().map(|s| (s.pid, s)).collect();
        let there: HashMap<u32, &Process> = now.iter().map(|p| (p.pid, p)).collect();
        let its = |p: &Process| {
            if let Some(s) = seen.get(&p.pid).filter(|s| s.is(p)) {
                return Some(**s);
            }
            // The daemon's own session, which the server is in, is not one
            let s = seen.get(&p.session).filter(|s| s.session == s.pid)?;
            let sure = match there.get(&s.pid) {
                Some(first) => s.is(first),
                // The number is given out again only once nothing is left of
                // the session, but then it can be anyone's
                None => p.started >= s.started,
            };
            sure.then_some(**s)
        };
        (now.iter())
            .filter_map(|p| {
                its(p).filter(|s| !s.heard || p.uid == s.uid).map(|s| {
                    (
                        s,
                        Process {
                            heard: s.heard,
                            ..*p
                        },
                    )
                })
            })
            .collect()
    }

    /// The numbers of those of `seen` that are there, or have left something
    /// in the session they began
    pub fn left(seen: &[Process]) -> HashSet<u32> {
        let direct = direct(seen, &now());
        direct.into_iter().map(|(s, _)| s.pid).collect()
    }

    /// Those of `seen` that are still there, and all they started, directly
    /// or not. A process whose parent is gone is found by its session, if one
    /// of `seen` began that.
    pub fn family(seen: &[Process]) -> Vec<Process> {
        family_in(seen, &now())
    }

    pub fn family_in(seen: &[Process], now: &[Process]) -> Vec<Process> {
        let direct = direct(seen, now);
        let (mut out, mut there) = (Vec::<Process>::new(), HashSet::new());
        for heard in [false, true] {
            let mut i = out.len();
            let begin = direct.iter().map(|(_, p)| p).filter(|p| p.heard == heard);
            out.extend(begin.filter(|p| there.insert(p.pid)));
            while i < out.len() {
                let of = out[i];
                for p in now {
                    let its = p.parent == of.pid && (!heard || p.uid == of.uid);
                    if its && there.insert(p.pid) {
                        out.push(Process { heard, ..*p });
                    }
                }
                i += 1;
            }
        }
        out
    }

    /// The first process of what runs in a login, once the server, the first
    /// of `seen`, has begun one: it leads a session of its own, and one of the
    /// server's own processes started it. What it starts in a session of its
    /// own in turn is meant to outlive the terminal.
    pub fn login(seen: &[Process]) -> Option<Process> {
        let server = seen.first()?;
        let all = family(&[*server]);
        let servers = |pid: u32| (all.iter()).any(|p| p.pid == pid && p.session == server.session);
        (all.iter())
            .filter(|p| p.session == p.pid && p.session != server.session && servers(p.parent))
            .find(|p| !seen.iter().any(|s| s.is(p)))
            .copied()
    }

    /// Another one each time the computer starts
    #[cfg(target_os = "macos")]
    pub fn boot() -> String {
        let mut buf = [0u8; 64];
        let mut len = buf.len();
        // SAFETY: the buffer is as large as said
        let e = unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        let text = &buf[..if e == 0 { len } else { 0 }];
        let text = String::from_utf8_lossy(text);
        text.trim_end_matches('\0').to_string()
    }

    #[cfg(not(target_os = "macos"))]
    pub fn boot() -> String {
        let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id");
        id.unwrap_or_default().trim().to_string()
    }

    /// Nothing `seen` started is left after this, not even by what starts
    /// others as fast as they end: all are stopped first, until there is no
    /// new one
    pub fn kill(seen: &[Process]) {
        let mut all = seen.to_vec();
        let mut stopped = HashSet::new();
        for _ in 0..50 {
            let new: Vec<Process> = (family(&all).into_iter())
                .filter(|p| stopped.insert((p.pid, p.started)))
                .collect();
            if new.is_empty() {
                break;
            }
            new.iter().for_each(|p| p.signal(libc::SIGSTOP));
            all.extend(new);
        }
        all.iter().for_each(|p| p.signal(libc::SIGKILL));
    }

    #[cfg(target_os = "macos")]
    fn all() -> Vec<u32> {
        // SAFETY: with no buffer it only says how many there are
        let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        // More may start before the second call
        let mut pids = vec![0i32; n.max(0) as usize + 64];
        let size = (pids.len() * size_of::<i32>()) as libc::c_int;
        // SAFETY: the buffer is as large as said
        let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
        pids.truncate(n.max(0) as usize);
        pids.into_iter()
            .filter(|p| *p > 0)
            .map(|p| p as u32)
            .collect()
    }

    #[cfg(target_os = "macos")]
    pub fn one(pid: u32) -> Option<Process> {
        // SAFETY: all-zero is a valid value of this plain struct
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: the buffer is as large as said
        let n = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDTBSDINFO,
                0,
                (&raw mut info).cast(),
                size,
            )
        };
        (n == size).then(|| Process {
            pid,
            parent: info.pbi_ppid,
            // SAFETY: a plain system call
            session: unsafe { libc::getsid(pid as libc::pid_t) }.max(0) as u32,
            started: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
            uid: info.pbi_ruid,
            heard: false,
        })
    }

    #[cfg(not(target_os = "macos"))]
    fn all() -> Vec<u32> {
        let Ok(dir) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        dir.flatten()
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .collect()
    }

    #[cfg(not(target_os = "macos"))]
    pub fn one(pid: u32) -> Option<Process> {
        use std::os::unix::fs::MetadataExt;
        let dir = format!("/proc/{pid}");
        let stat = std::fs::read_to_string(format!("{dir}/stat")).ok()?;
        // The name, in brackets, may hold anything, brackets too
        let rest = stat.rsplit_once(") ")?.1;
        let f: Vec<&str> = rest.split(' ').collect();
        // Ended, and only not collected yet
        if f[0] == "Z" {
            return None;
        }
        Some(Process {
            pid,
            parent: f.get(1)?.parse().ok()?,
            session: f.get(3)?.parse().ok()?,
            started: f.get(19)?.parse().ok()?,
            uid: std::fs::metadata(dir).ok()?.uid(),
            heard: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_but_the_key_is_off() {
        let key = Key([4; 32]);
        let c = config(Path::new("/x y"), "joe", &key);
        assert!(c.contains("HostKey \"/x y/host\"\n"));
        assert!(c.contains(&format!("restrict,pty {}\n", public_line(&key))));
        for off in [
            "PasswordAuthentication",
            "KbdInteractiveAuthentication",
            "PermitRootLogin",
            "AllowTcpForwarding",
            "PermitUserRC",
        ] {
            assert!(c.contains(&format!("\n{off} no\n")), "{off}");
        }
        assert!(c.contains("\nAllowUsers joe\n") && c.contains("\nDisableForwarding yes\n"));
    }

    #[test]
    fn what_the_server_says_of_its_session() {
        for (line, what) in [
            ("debug1: session_by_pid: pid 46122", Some(Said::Over(46122))),
            ("debug1: session_by_pid: pid 1", None),
            ("debug1: session_by_pid: pid 12 x", None),
            ("x debug1: session_by_pid: pid 12", None),
            (
                "Starting session: command for joe from 100.64.0.2 port 1 id 0",
                Some(Said::Begins),
            ),
        ] {
            assert_eq!(said(line), what, "{line}");
        }
    }

    /// Starts it in a session of its own
    fn apart(c: &mut Command) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        // On macOS a fork does not survive that another thread is looking up
        // an account for the first time, as another test may be: after this
        // it is not the first. The daemon itself starts nothing by forking.
        let _ = account(&None, None);
        // SAFETY: setsid may be called between fork and exec
        unsafe {
            c.pre_exec(|| match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        c.spawn().unwrap()
    }

    /// Of a session only its number is known, which something else has later
    #[test]
    fn a_number_given_out_again_is_nobody_s_session() {
        let mut other = apart(Command::new("/bin/sleep").arg("60"));
        let now = processes::one(other.id()).unwrap();
        assert_eq!(now.session, now.pid);
        for started in [0, now.started - 1] {
            let before = Process { started, ..now };
            assert_eq!(processes::family(&[before]), []);
            assert!(processes::left(&[before]).is_empty());
        }
        assert_eq!(processes::family(&[now]), [now]);
        assert!(processes::left(&[now]).contains(&now.pid));
        other.kill().unwrap();
        other.wait().unwrap();
        assert!(processes::left(&[now]).is_empty());
    }

    /// Of a session only the server told of, what is ended is what the
    /// terminal could have ended itself
    #[test]
    fn what_is_only_heard_of_is_judged_one_by_one() {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", "sleep 60 >/dev/null & echo $!"]);
        let sh = apart(c.stdout(Stdio::piped()));
        let number = sh.id();
        let said = sh.wait_with_output().unwrap().stdout;
        let pid = String::from_utf8(said).unwrap().trim().parse().unwrap();
        let its = processes::one(pid).unwrap();
        assert_eq!(its.session, number);
        let family = |s: Process| processes::family(&[s]);
        let heard = Process::ended(number, its.started, its.uid);
        assert_eq!(family(heard), [Process { heard: true, ..its }]);
        assert!(processes::left(&[heard]).contains(&number));
        // Not one of a terminal opened later, nor one in another account
        let later = Process::ended(number, its.started + 1, its.uid);
        let another = Process::ended(number, its.started, its.uid + 1);
        for not in [later, another] {
            assert_eq!(family(not), []);
            assert!(processes::left(&[not]).is_empty());
        }
        // One that was seen to begin it leaves no doubt about what became
        // another account's since (`sudo program &`)
        let seen = Process {
            heard: false,
            ..another
        };
        assert_eq!(family(seen), [its]);
        its.signal(libc::SIGKILL);
    }

    /// Neither is what such a process started as someone else, even once that
    /// process itself is known
    #[test]
    fn what_is_only_heard_of_ends_no_other_account_s() {
        let p = |pid, parent, session, uid| Process {
            pid,
            parent,
            session,
            started: 20,
            uid,
            heard: false,
        };
        // A script, the sudo it runs, and what that started; the terminal's
        // own sudo, and what that started
        let (script, sudo, deep) = (
            p(501, 1, 500, 501),
            p(502, 501, 500, 0),
            p(503, 502, 503, 0),
        );
        let (shell, own, work) = (
            p(601, 100, 601, 501),
            p(602, 601, 601, 0),
            p(603, 602, 603, 0),
        );
        // Another of the script's, with a session of its own, and a sudo there
        let (tmux, there) = (p(504, 501, 504, 501), p(505, 504, 504, 0));
        let now = [script, sudo, deep, tmux, there, shell, own, work];
        let mut seen = vec![Process::ended(500, 10, 501), shell];
        for _ in 0..3 {
            let found = processes::family_in(&seen, &now);
            let pids: Vec<u32> = found.iter().map(|p| p.pid).collect();
            assert_eq!(pids, [601, 602, 603, 501, 504]);
            seen.extend(found);
        }
        // The script itself is another account's now
        let now = [p(501, 1, 500, 0), sudo, deep];
        assert!(processes::family_in(&seen, &now).is_empty());
    }

    /// After a crash, as before it
    #[tokio::test]
    async fn a_terminal_the_last_run_left_ends() {
        let base = std::env::temp_dir().join(format!("retail-left-{}", std::process::id()));
        for (heard, uid) in [(true, 0), (true, 1), (false, 1)] {
            let mut c = Command::new("/bin/sh");
            c.args(["-c", "sleep 60 >/dev/null & echo $!"]);
            let sh = apart(c.stdout(Stdio::piped()));
            let number = sh.id();
            let said = sh.wait_with_output().unwrap().stdout;
            let pid = String::from_utf8(said).unwrap().trim().parse().unwrap();
            let its = processes::one(pid).unwrap();
            let dir = base.join("one");
            std::fs::create_dir_all(&dir).unwrap();
            let first = Process {
                heard,
                ..Process::ended(number, its.started, its.uid + uid)
            };
            let text = noted(&processes::boot(), &[first]);
            std::fs::write(dir.join("pids"), text).unwrap();
            clean_up(&base).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            let there = processes::one(pid).is_some_and(|p| p.started == its.started);
            assert_eq!(there, heard && uid == 1, "{heard} {uid}");
            assert!(!dir.exists());
            its.signal(libc::SIGKILL);
        }
        let _ = std::fs::remove_dir_all(base);
    }

    /// What a login starts in a session of its own, such as an installer that
    /// goes on without it, is not taken for another login
    #[test]
    fn a_login_is_what_the_server_starts() {
        // A server that starts a login, which starts something apart
        let login = "setsid(); fork() or setsid(); sleep(60)";
        let mut server = Command::new("/bin/sh")
            .args(["-c", "perl -MPOSIX=setsid -e \"$0\"; true", login])
            .spawn()
            .unwrap();
        let of = processes::one(server.id()).unwrap();
        let leads = |p: &&Process| p.session == p.pid && p.session != of.session;
        let all = loop {
            let all = processes::family(&[of]);
            if all.iter().filter(leads).count() == 2 {
                break all;
            }
            assert!(server.try_wait().unwrap().is_none(), "no perl?");
            std::thread::sleep(Duration::from_millis(5));
        };
        let first = processes::login(&[of]).unwrap();
        assert_eq!(first.parent, of.pid);
        assert_eq!(processes::login(&[of, first]), None);
        processes::kill(&all);
        server.wait().unwrap();
    }

    /// However much the server says, little of it is kept
    #[test]
    fn a_flood_leaves_little() {
        let says = Says::default();
        for i in 0..100_000 {
            says.tell(Said::Begins);
            says.tell(Said::Over(2 + i % 50_000));
        }
        let told = says.told.lock().unwrap();
        assert!(told.begins);
        assert_eq!(told.over, [2, 3, 4, 5, 6, 7, 8, 9]);
    }

    #[test]
    fn terminals_never_open_as_root() {
        assert!(account(&Some(0), None).is_err() || !root());
        let me = account(&None, None);
        // SAFETY: geteuid has no preconditions
        assert!(root() || me.unwrap().uid == unsafe { libc::geteuid() });
    }

    #[tokio::test]
    async fn what_a_terminal_started_ends_with_it() {
        let mut sh = Command::new("/bin/sh")
            .args(["-c", "trap '' HUP TERM; sh -c 'sleep 60; true' & wait"])
            .spawn()
            .unwrap();
        let root = processes::one(sh.id()).unwrap();
        let mut tree = Vec::new();
        for _ in 0..50 {
            tree = processes::family(&[root]);
            if tree.len() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(tree.len() >= 3, "{tree:?}");
        end_all(tree.clone()).await;
        let _ = sh.wait();
        tokio::time::sleep(Duration::from_millis(100)).await;
        for p in tree {
            // One nobody has collected yet has no parent left but the first
            let now = processes::one(p.pid).filter(|n| n.started == p.started);
            assert!(now.is_none(), "{p:?} is still there: {now:?}");
        }
    }
}
