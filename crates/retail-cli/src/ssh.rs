//! `retail ssh`: a terminal on another device. The daemon asks that device
//! and gets the connection and its keys (see retail-daemon's ssh.rs); the
//! system's own `ssh` does the rest, over that connection only.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use retail_client::i18n::{tr, trf};
use retail_proto::api::{
    SshAccess, SshAction, SshAnswer, SshDeviceRequest, SshKnown, SshOpen, SshOpening, SshReady,
    SshRefusal, SshRequest, SshStatus, SshUnavailable, StatusResponse,
};
use serde_json::Value;

use crate::Client;

/// Tells `retail ssh-proxy` which connection it is for. Not on its command
/// line, which other users may see.
const TICKET: &str = "RETAIL_SSH_TICKET";

#[derive(Subcommand)]
pub enum AccessCmd {
    /// Let other devices ask for a terminal in your account
    On {
        /// Account terminals open in; naming another than one's own takes root
        #[arg(long)]
        account: Option<String>,
    },
    /// Refuse everyone, and close open terminals
    Off,
    /// Show the settings, waiting requests, devices and open terminals
    List,
    /// Let in a device that asks now, for this terminal only
    Allow {
        device: String,
        /// Let it in from now on without asking, also if it does not ask now
        #[arg(long)]
        always: bool,
    },
    /// Refuse a device without asking, and close its terminals
    Block { device: String },
    /// Ask again the next time a device wants a terminal
    Forget { device: String },
    /// Let in all devices in 'My devices' without asking, those added later too
    Always {
        #[arg(value_name = "true|false", num_args = 0..=1, default_missing_value = "true", default_value = "true")]
        on: bool,
    },
}

pub async fn access(client: &Client, cmd: Option<AccessCmd>) -> Result<()> {
    let set = |req: SshAccess| async move {
        client
            .post::<_, Value>("/ssh/access", Some(&req))
            .await
            .map(|_| ())
    };
    let device = |device: String, action| async move {
        let req = SshDeviceRequest { device, action };
        client
            .post::<_, Value>("/ssh/devices", Some(&req))
            .await
            .map(|_| ())
    };
    match cmd.unwrap_or(AccessCmd::List) {
        AccessCmd::On { account } => {
            set(SshAccess {
                on: Some(true),
                account: account.or_else(sudo_user),
                ..Default::default()
            })
            .await?
        }
        AccessCmd::Off => {
            set(SshAccess {
                on: Some(false),
                ..Default::default()
            })
            .await?
        }
        AccessCmd::Always { on } => {
            set(SshAccess {
                always_own: Some(on),
                ..Default::default()
            })
            .await?
        }
        AccessCmd::Allow {
            device: d,
            always: true,
        } => device(d, SshAction::Allow).await?,
        AccessCmd::Allow { device: d, .. } => {
            let st: StatusResponse = client.get("/status").await?;
            let r = asking(&st.ssh.context("not in a network")?, &d)?;
            let answer = SshAnswer {
                allow: true,
                always: false,
                node_key: r.node_key,
            };
            let path = format!("/ssh/requests/{}", r.id);
            client.post::<_, Value>(&path, Some(&answer)).await?;
        }
        AccessCmd::Block { device: d } => device(d, SshAction::Block).await?,
        AccessCmd::Forget { device: d } => device(d, SshAction::Forget).await?,
        AccessCmd::List => {}
    }
    let st: StatusResponse = client.get("/status").await?;
    let ssh = st.ssh.context("not in a network")?;
    print!("{}", describe(&ssh));
    Ok(())
}

/// The request of the device called `device`, or with that key
fn asking(s: &SshStatus, device: &str) -> Result<SshRequest> {
    let meant =
        |r: &&SshRequest| r.name.eq_ignore_ascii_case(device) || r.node_key.to_base64() == device;
    let all: Vec<_> = s.requests.iter().filter(meant).collect();
    match all[..] {
        [one] => Ok(one.clone()),
        [] => bail!(
            "{device} does not ask for a terminal now; `retail ssh-access allow {device} --always` lets it in whenever it does"
        ),
        _ => bail!("several devices ask under the name {device}; choose in the settings of retail"),
    }
}

/// The user who runs this with `sudo`
fn sudo_user() -> Option<String> {
    #[cfg(unix)]
    // SAFETY: geteuid has no preconditions
    if unsafe { libc::geteuid() } == 0 {
        return std::env::var("SUDO_USER").ok();
    }
    None
}

fn describe(s: &SshStatus) -> String {
    let mut out = match (&s.unavailable, s.on, &s.account) {
        (Some(why), ..) => format!(
            "This device cannot receive terminals: {}\n",
            match why {
                SshUnavailable::System => "not on this kind of device",
                SshUnavailable::NoSshd => "install the package openssh-server first",
                SshUnavailable::NoSystemd => "it needs systemd",
            }
        ),
        (None, true, Some(account)) => {
            format!("Receiving terminals: on, in the account {account}\n")
        }
        _ => "Receiving terminals: off (`retail ssh-access on`)\n".into(),
    };
    if s.on && s.always_own {
        out += "Devices in 'My devices' are let in without asking";
        out += match retail_client::words::blocks(s) {
            true => ", except new ones while a device is blocked\n",
            false => "\n",
        };
    }
    for r in &s.requests {
        let new = if r.renamed {
            " (not the device you allowed or blocked under this name before)"
        } else {
            ""
        };
        let guest = if r.guest {
            ", not one of your own devices"
        } else {
            ""
        };
        out += &format!(
            "Asking now: {0}{new}{guest}: `retail ssh-access allow {0}` (this time), `allow {0} --always` or `block {0}`\n",
            r.name
        );
    }
    for d in &s.devices {
        let how = match d.state {
            SshKnown::Blocked => "blocked",
            SshKnown::Allowed => "allowed",
            SshKnown::Own => "let in as one of 'My devices'",
            SshKnown::Ask => "asked about the next time",
        };
        out += &format!("  {:<24} {how}\n", d.name);
    }
    for t in &s.sessions {
        out += &format!("Open now: {}, for {} min\n", t.name, t.secs / 60);
    }
    out
}

/// What `ssh` itself exits with when the connection is the problem, so that a
/// script can tell it from a command that failed
pub const NO_CONNECTION: i32 = 255;

/// Opens a terminal, and returns how it ended
pub async fn run(
    client: &Client,
    api: &str,
    req: SshOpen,
    tty: bool,
    window: bool,
    command: Vec<String>,
) -> Result<i32> {
    let ready = open(client, req).await?;
    if window {
        // Its name in the network, which is unique; the one that was clicked
        // on is what the device calls itself
        eprintln!("{} · {}", ready.name, ready.account);
    }
    let dir = Folder::new()?;
    write_private(&dir.0.join("key"), &ready.key)?;
    write_private(
        &dir.0.join("known"),
        &format!("retail {}\n", ready.host_key),
    )?;
    let me = std::env::current_exe().context("finding this program")?;
    let me = me.to_str().context("this program's path")?;
    let mut ssh = tokio::process::Command::new(program());
    ssh.current_dir(&dir.0)
        .env(TICKET, &ready.ticket)
        .env("RETAIL_API", api)
        .args(options(&ready, me));
    if std::env::vars_os().all(|(k, _)| k != "LANG" && !k.to_string_lossy().starts_with("LC_")) {
        // Windows has none, and without one a shell mangles all but English
        ssh.env("LANG", "C.UTF-8");
    }
    // Runs the ProxyCommand; the user's own may not be able to
    #[cfg(unix)]
    ssh.env("SHELL", "/bin/sh");
    let mut stopped = std::pin::pin!(stopped()?);
    if tty {
        ssh.arg("-t");
    }
    let mut ssh = ssh
        .args(["--", host(&ready.name)])
        .args(command)
        .spawn()
        .context("starting ssh; is OpenSSH's client installed?")?;
    // Logged in or given up by then. The files are good for nothing else.
    let files = tokio::time::sleep(Duration::from_secs(35));
    let mut files = std::pin::pin!(files);
    let mut files_left = true;
    loop {
        tokio::select! {
            s = ssh.wait() => return Ok(s?.code().unwrap_or(NO_CONNECTION)),
            _ = &mut files, if files_left => {
                files_left = false;
                dir.empty();
            }
            signal = &mut stopped => {
                end(&mut ssh).await;
                return Ok(128 + signal);
            }
        }
    }
}

/// When this program is told to stop. It would leave `ssh` and the files
/// behind if it just did.
#[cfg(unix)]
fn stopped() -> Result<impl Future<Output = i32>> {
    use tokio::signal::unix::{Signal, SignalKind, signal};
    // One that was to be ignored still is: `nohup`, or a script's background
    let listen = |kind: SignalKind| -> Result<Option<Signal>> {
        // SAFETY: only reads how the signal is handled, into a zeroed struct
        // of the kernel's own type
        let ignored = unsafe {
            let mut now: libc::sigaction = std::mem::zeroed();
            libc::sigaction(kind.as_raw_value(), std::ptr::null(), &mut now) == 0
                && now.sa_sigaction == libc::SIG_IGN
        };
        Ok(if ignored { None } else { Some(signal(kind)?) })
    };
    async fn heard(signal: Option<Signal>) {
        match signal {
            Some(mut s) => drop(s.recv().await),
            None => std::future::pending().await,
        }
    }
    let kinds = [
        SignalKind::hangup(),
        SignalKind::interrupt(),
        SignalKind::terminate(),
    ];
    let [hup, int, term] = kinds.map(listen);
    let (hup, int, term) = (hup?, int?, term?);
    Ok(async move {
        tokio::select! {
            _ = heard(hup) => kinds[0].as_raw_value(),
            _ = heard(int) => kinds[1].as_raw_value(),
            _ = heard(term) => kinds[2].as_raw_value(),
        }
    })
}

/// Windows ends the programs of a window together
#[cfg(not(unix))]
fn stopped() -> Result<impl Future<Output = i32>> {
    Ok(std::future::pending())
}

/// Ends `ssh` so that it can put the terminal back in order
async fn end(ssh: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = ssh.id() {
        // SAFETY: a child not waited for yet, so the number is still its own
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        if tokio::time::timeout(Duration::from_secs(2), ssh.wait())
            .await
            .is_ok()
        {
            return;
        }
    }
    let _ = ssh.kill().await;
}

async fn open(client: &Client, mut req: SshOpen) -> Result<SshReady> {
    loop {
        match ask(client, &req).await? {
            SshOpening::Ready(r) => return Ok(r),
            SshOpening::Refused { name, why } => {
                let text = refusal(&name, why);
                if why != SshRefusal::OtherDevice {
                    bail!("{text}");
                }
                if !std::io::stdin().is_terminal() {
                    bail!("{text} Add --new-device to go on.");
                }
                eprintln!("{text}");
                // What was typed before this could be read is no answer to it
                forget_typed();
                if !yes(tr("Open the terminal anyway? (y/n)"))? {
                    std::process::exit(NO_CONNECTION);
                }
                req.new_device = true;
            }
            SshOpening::Failed { error } => bail!("{error}"),
            SshOpening::Waiting { .. } => bail!("retaild stopped answering"),
        }
    }
}

fn yes(question: &str) -> Result<bool> {
    eprint!("{question} ");
    let mut said = String::new();
    std::io::stdin().read_line(&mut said)?;
    // The same key on a Korean and on a Japanese keyboard
    Ok(["y", "yes", "ㅛ", "ｙ"].contains(&said.trim().to_lowercase().as_str()))
}

fn refusal(name: &str, why: SshRefusal) -> String {
    let text = match why {
        SshRefusal::Groups => {
            "This network's groups or access rules do not let this device open terminals on {name}."
        }
        SshRefusal::OtherDevice => {
            "{name} is not the same device as last time. That is expected if you set it up anew. If you did not, another device may be posing as it."
        }
        SshRefusal::Off => {
            "{name} does not receive terminals. Turn on SSH in the settings of retail there."
        }
        SshRefusal::NoAnswer => {
            "{name} does not answer. Check that it is on, with SSH turned on in the settings of retail there."
        }
        SshRefusal::NotAllowed => "{name} did not allow it.",
        SshRefusal::Busy => "{name} has too many terminals or requests open.",
        SshRefusal::Broken => {
            "{name} could not start its SSH server. The log of retail there says why."
        }
    };
    trf(text, &[("name", &name)])
}

/// Says what went wrong and waits for the user, whose window closes with
/// this program. Returns the exit code.
pub fn read_first(ended: Result<i32>) -> i32 {
    let code = match ended {
        // `ssh` has said what happened to the connection
        Ok(NO_CONNECTION) => NO_CONNECTION,
        Ok(code) => return code,
        Err(e) => {
            eprintln!("{e:#}");
            NO_CONNECTION
        }
    };
    // The rest of a command that was being typed is not the answer
    std::thread::sleep(Duration::from_secs(1));
    stop_as_usual();
    forget_typed();
    eprint!("\n{} ", tr("Press Enter to close this window."));
    let _ = std::io::stdin().read_line(&mut String::new());
    code
}

/// Ctrl+C and a closed window end this program again. While `ssh` ran, they
/// ended that first.
fn stop_as_usual() {
    #[cfg(unix)]
    for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
        // SAFETY: plain system calls. One that was ignored stays so.
        unsafe {
            if libc::signal(signal, libc::SIG_DFL) == libc::SIG_IGN {
                libc::signal(signal, libc::SIG_IGN);
            }
        }
    }
}

/// Drops what was typed and not read yet
fn forget_typed() {
    #[cfg(unix)]
    // SAFETY: fails without effect if it is not a terminal
    unsafe {
        libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH);
    }
    #[cfg(windows)]
    // SAFETY: fails without effect if it is not a console
    unsafe {
        use windows_sys::Win32::System::Console as con;
        con::FlushConsoleInputBuffer(con::GetStdHandle(con::STD_INPUT_HANDLE));
    }
}

/// Asks the device, up to its last answer
async fn ask(client: &Client, req: &SshOpen) -> Result<SshOpening> {
    let mut answer = client.send("/ssh/open", Some(req)).await?;
    let mut text = Vec::new();
    while let Some(part) = answer.chunk().await? {
        text.extend(part);
        while let Some(end) = text.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = text.drain(..=end).collect();
            match serde_json::from_slice(&line)? {
                SshOpening::Waiting { name } => {
                    let text = "Waiting for someone to allow this on {name} (Ctrl+C to stop)…";
                    eprintln!("{}", trf(text, &[("name", &name)]));
                }
                last => return Ok(last),
            }
        }
    }
    bail!("retaild stopped answering")
}

/// The system's own `ssh`, whatever else goes by that name
fn program() -> PathBuf {
    #[cfg(windows)]
    let system = {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        PathBuf::from(root).join("System32\\OpenSSH\\ssh.exe")
    };
    #[cfg(not(windows))]
    let system = PathBuf::from("/usr/bin/ssh");
    if system.is_file() {
        system
    } else {
        "ssh".into()
    }
}

/// None of the user's own `ssh` settings, keys or known hosts: this
/// connection has one key and one server, both made for it.
fn options(ready: &SshReady, me: &str) -> Vec<String> {
    let mut args: Vec<String> = ["-F", "none", "-i", "key", "-l", &ready.account]
        .map(String::from)
        .into();
    let proxy = format!("ProxyCommand={}", proxy_command(me));
    args.extend(
        [
            &proxy,
            "IdentitiesOnly=yes",
            "IdentityAgent=none",
            "PreferredAuthentications=publickey",
            "StrictHostKeyChecking=yes",
            "UserKnownHostsFile=known",
            "GlobalKnownHostsFile=none",
            "UpdateHostKeys=no",
            "HostKeyAlias=retail",
            "HostKeyAlgorithms=ssh-ed25519",
            "ClearAllForwardings=yes",
            "ForwardAgent=no",
            "ForwardX11=no",
            "ServerAliveInterval=15",
            // Up to the login, where the one above does not count yet
            "ConnectTimeout=30",
            "SendEnv=LANG LC_*",
        ]
        .map(|o| format!("-o{o}")),
    );
    args
}

/// This program as a word for the shell `ssh` runs it with, which first puts
/// other things in place of `%`
fn proxy_command(me: &str) -> String {
    let me = me.replace('%', "%%");
    if cfg!(windows) {
        format!("\"{me}\" ssh-proxy")
    } else {
        format!("'{}' ssh-proxy", me.replace('\'', "'\\''"))
    }
}

/// What `ssh` calls the device in its messages. Where it is comes from the
/// connection.
fn host(name: &str) -> &str {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '-';
    if name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.chars().all(plain) {
        name
    } else {
        "device"
    }
}

/// `retail ssh-proxy`, run by `ssh`: its connection is one the daemon has
pub async fn proxy(client: &Client) -> Result<()> {
    let ticket = std::env::var(TICKET).context("`retail ssh` runs this")?;
    let remote = client.upgrade(&format!("/ssh/stream/{ticket}")).await?;
    let (mut from, mut to) = tokio::io::split(remote);
    let (mut stdin, mut stdout) = (tokio::io::stdin(), tokio::io::stdout());
    // `ssh` hears of the end only when this program is gone
    tokio::select! {
        _ = tokio::io::copy(&mut from, &mut stdout) => {}
        _ = tokio::io::copy(&mut stdin, &mut to) => {}
    }
    // A read of stdin that is still waiting would hold it up
    std::process::exit(0)
}

fn write_private(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .with_context(|| format!("writing {}", path.display()))
}

/// A folder only this user can enter, gone at the end
struct Folder(PathBuf);

impl Folder {
    fn new() -> Result<Self> {
        Self::sweep(&Self::base());
        let id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = Self::base().join(format!("retail-ssh-{}-{id:x}", std::process::id()));
        #[allow(unused_mut)]
        let mut b = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        // Fails if it is there already: someone else's
        b.create(&path)
            .with_context(|| format!("creating {}", path.display()))?;
        Ok(Folder(path))
    }

    /// Removes what is left of others that could not: killed, say, or on
    /// Windows closed with their window. A minute later `ssh` has read them.
    fn sweep(base: &Path) {
        for e in std::fs::read_dir(base).into_iter().flatten().flatten() {
            let Ok(meta) = e.metadata() else { continue };
            let old =
                |t: std::time::SystemTime| t.elapsed().is_ok_and(|t| t > Duration::from_secs(60));
            // Others write to the folder for temporary files, too
            #[cfg(unix)]
            // SAFETY: geteuid has no preconditions
            let mine = std::os::unix::fs::MetadataExt::uid(&meta) == unsafe { libc::geteuid() };
            #[cfg(not(unix))]
            let mine = true;
            if mine
                && meta.is_dir()
                && e.file_name().to_string_lossy().starts_with("retail-ssh-")
                && meta.modified().is_ok_and(old)
            {
                drop(Folder(e.path()));
            }
        }
    }

    /// `ssh` takes no key from where other accounts can write. On Windows the
    /// folder for temporary files may be moved to such a place.
    fn base() -> PathBuf {
        #[cfg(windows)]
        if let Some(own) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
            && own.is_dir()
        {
            return own;
        }
        std::env::temp_dir()
    }

    fn empty(&self) {
        for name in ["key", "known"] {
            let _ = std::fs::remove_file(self.0.join(name));
        }
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        self.empty();
        let _ = std::fs::remove_dir(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn ready() -> SshReady {
        SshReady {
            name: "mini".into(),
            account: "me".into(),
            host_key: "ssh-ed25519 AAAA".into(),
            key: String::new(),
            ticket: "t".into(),
        }
    }

    #[test]
    fn a_name_is_never_an_option() {
        assert_eq!(host("mini-2"), "mini-2");
        for bad in ["-oProxyCommand=x", "", "a b", "맥", "a;b"] {
            assert_eq!(host(bad), "device");
        }
    }

    /// `ssh -G` prints what it made of the options
    #[cfg(unix)]
    #[test]
    fn ssh_takes_the_options() {
        let me = "/tmp/it's 100% me/retail";
        let out = std::process::Command::new(program())
            .args(options(&ready(), me))
            .args(["-G", "--", "mini"])
            .stdin(std::process::Stdio::null())
            .output();
        let Ok(out) = out else {
            return; // Not installed here
        };
        let text = String::from_utf8_lossy(&out.stdout).to_lowercase();
        assert!(out.status.success(), "{out:?}");
        for line in [
            "user me",
            "identityagent none",
            "stricthostkeychecking true",
            "userknownhostsfile known",
            "clearallforwardings yes",
            "hostkeyalias retail",
            "sendenv lang",
            "sendenv lc_*",
        ] {
            assert!(text.lines().any(|l| l == line), "{line}: {text}");
        }
        assert!(
            text.contains("it'\\''s 100%% me/retail' ssh-proxy"),
            "{text}"
        );
    }

    #[test]
    fn what_others_left_is_swept_up() {
        let base = std::env::temp_dir().join(format!("retail-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        for name in ["retail-ssh-1-old", "retail-ssh-2-new", "other"] {
            let dir = base.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("key"), "k").unwrap();
            // Windows opens no folder as a file
            #[cfg(unix)]
            if !name.ends_with("new") {
                let then = std::time::SystemTime::now() - Duration::from_secs(90);
                let dir = std::fs::File::open(&dir).unwrap();
                dir.set_modified(then).unwrap();
            }
        }
        Folder::sweep(&base);
        let left = |name: &str| base.join(name).join("key").exists();
        assert!(left("retail-ssh-2-new") && left("other"));
        assert_eq!(base.join("retail-ssh-1-old").exists(), cfg!(windows));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn the_list_says_who_waits() {
        let s = SshStatus {
            on: true,
            account: Some("me".into()),
            requests: vec![retail_proto::api::SshRequest {
                id: 1,
                node_key: retail_proto::Key([1; 32]),
                name: "laptop".into(),
                renamed: false,
                guest: false,
            }],
            ..Default::default()
        };
        let mut guest = s.clone();
        guest.requests[0].guest = true;
        assert!(describe(&guest).contains("laptop, not one of your own devices: "));
        assert!(!describe(&s).contains("own devices"));
        let mut always = SshStatus {
            always_own: true,
            ..s.clone()
        };
        assert!(!describe(&always).contains("except"));
        always.devices.push(retail_proto::api::SshDevice {
            node_key: retail_proto::Key([2; 32]),
            name: "lost".into(),
            state: SshKnown::Blocked,
            last_used: None,
        });
        assert!(describe(&always).contains("except new ones"));
        let text = describe(&s);
        assert!(text.contains("in the account me"), "{text}");
        assert!(text.contains("retail ssh-access allow laptop"), "{text}");
        assert!(describe(&SshStatus::default()).contains("off"));
        assert_eq!(asking(&s, "Laptop").unwrap().id, 1);
        let none = asking(&s, "phone").unwrap_err().to_string();
        assert!(none.contains("allow phone --always"), "{none}");
        let mut two = s.clone();
        two.requests.push(s.requests[0].clone());
        assert!(asking(&two, "laptop").is_err());
    }
}
