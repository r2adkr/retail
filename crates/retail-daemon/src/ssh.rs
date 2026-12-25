//! Terminals (SSH) between devices, with nothing to set up but a switch on
//! the receiving one.
//!
//! One TCP connection through the tunnel is one terminal. The asking daemon
//! proves which device it is and sends a key made for this connection; the
//! receiving one checks its groups, its switch and who was allowed before,
//! asks its user if need be, and hands the connection to the system's SSH
//! server (`login.rs`), which lets in that key and nothing else. The server's
//! own key is new each time too, and comes with the answer. So there is no
//! password, no key worth stealing and no question about fingerprints.
//!
//! Everything that opens a terminal is decided here, on the receiving device.
//! The network's server only says which devices may ask.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use rand::RngCore;
use retail_proto::api::{
    SshAccess, SshAction, SshAnswer, SshDevice, SshOpen, SshOpening, SshReady, SshRefusal,
    SshRequest, SshSession, SshStatus, SshUnavailable,
};
use retail_proto::{Key, SSH_PORT};
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use crate::engine::{Engine, SshPeer};
use crate::files::Callers;
use store::Verdict;
use store::{Net, Store};
use wire::{Ask, Reply, Seal};

#[cfg(any(windows, test))]
pub mod host;
#[cfg(unix)]
pub mod login;
#[cfg(windows)]
#[path = "ssh/windows.rs"]
pub mod login;
mod store;
#[cfg(all(test, target_os = "macos"))]
mod tests;
pub mod wire;

/// How long the receiving user has to answer
const ASK_FOR: Duration = Duration::from_secs(120);
/// After a "no", the same device does not get to ask again at once
const QUIET: Duration = Duration::from_secs(60);
const MAX_REQUESTS: usize = 8;
/// How many codes are made in a minute. One in a thousand million fits another, so
/// nobody may try many while the user looks at the right one.
const CODES: usize = 10;
const MAX_SESSIONS: usize = 32;
const MAX_PER_DEVICE: usize = 8;
/// How long a connection waits here for the `ssh` it was opened for, and how
/// long that has to log in
const LOGIN_WITHIN: Duration = Duration::from_secs(30);

/// How long a terminal's other direction may take once one has ended
const LINGER: Duration = Duration::from_secs(2);
/// How long an ended terminal is still told of. The tray app looks every five
/// seconds, and a command may take less.
const TOLD_FOR: Duration = Duration::from_secs(30);

const LATE: &str = "something was turned off or blocked in the meantime; try again";

pub struct Ssh {
    state: Mutex<State>,
    /// Held while the settings change and are written: not `state`, which
    /// everything that asks how things are would wait for with a slow disk
    changing: Mutex<()>,
    /// Something was allowed, blocked, answered or ended
    changed: watch::Sender<u64>,
    /// Folders for `login`
    dir: PathBuf,
    /// Connections opened from here, waiting for their `ssh`
    tickets: Mutex<HashMap<String, Ticket>>,
    /// Terminals open from here on other devices
    out: AtomicUsize,
    /// Where the other device listens, in place of its mesh address
    #[cfg(test)]
    near: Mutex<Option<SocketAddr>>,
}

struct State {
    store: Store,
    /// The network whose devices are let in now, by this device's key there
    serving: Option<Key>,
    requests: Vec<Request>,
    sessions: Vec<Session>,
    /// Those that ended, and when
    recent: VecDeque<(Session, Instant)>,
    quiet: HashMap<Key, Instant>,
    /// When the last codes to compare were made
    codes: VecDeque<Instant>,
    /// Counts what the user turned off, blocked or took back, so that nothing
    /// begun before that gives it again
    taken: u64,
    /// What holds is not what the file says: saving it failed
    unsaved: bool,
}

impl State {
    /// Takes the sessions `which` holds for out of the list, which ends them
    fn end(&mut self, which: impl Fn(&Session) -> bool) {
        let (over, open) = self.sessions.drain(..).partition(which);
        self.sessions = open;
        let over: Vec<Session> = over;
        self.recent
            .extend((over.into_iter().filter(|t| t.started)).map(|t| (t, Instant::now())));
        while self.recent.len() > MAX_SESSIONS {
            self.recent.pop_front();
        }
    }
}

struct Request {
    id: u64,
    peer: SshPeer,
    /// What the other device shows, too, if it was never let in before
    code: Option<String>,
    /// The user has let it in, this one time
    once: bool,
}

struct Session {
    id: u64,
    peer: SshPeer,
    since: Instant,
    /// The user let in this terminal, not the device from now on
    once: bool,
    /// The system's server runs
    started: bool,
}

impl Session {
    fn shown(&self) -> SshSession {
        SshSession {
            id: self.id,
            node_key: self.peer.key,
            name: self.peer.name.clone(),
            secs: self.since.elapsed().as_secs(),
        }
    }
}

struct Ticket {
    conn: TcpStream,
    until: Instant,
}

/// Who calls the local API, as the kernel says
#[cfg(unix)]
pub type Caller = Option<u32>;
#[cfg(windows)]
pub type Caller = Option<login::Who>;

/// Why a device opens no terminal, worded where the user reads it
#[derive(Debug)]
struct Refused {
    name: String,
    why: SshRefusal,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {:?}", self.name, self.why)
    }
}

impl std::error::Error for Refused {}

fn refused(peer: &SshPeer, why: SshRefusal) -> anyhow::Error {
    let name = peer.name.clone();
    Refused { name, why }.into()
}

/// The last step of an `open` that failed
pub fn failed(e: anyhow::Error) -> SshOpening {
    match e.downcast::<Refused>() {
        Ok(Refused { name, why }) => SshOpening::Refused { name, why },
        Err(e) => SshOpening::Failed {
            error: format!("{e:#}"),
        },
    }
}

fn new_id() -> u64 {
    // Within what every JSON reader takes for a whole number
    rand::rngs::OsRng.next_u64() >> 11
}

impl Ssh {
    pub fn new(state_dir: &Path) -> Self {
        let dir = login::dir(state_dir);
        Ssh {
            state: Mutex::new(State {
                store: Store::load(state_dir.join("ssh.json")),
                serving: None,
                requests: Vec::new(),
                sessions: Vec::new(),
                recent: VecDeque::new(),
                quiet: HashMap::new(),
                codes: VecDeque::new(),
                taken: 0,
                unsaved: false,
            }),
            changing: Mutex::default(),
            changed: watch::Sender::new(0),
            dir,
            tickets: Mutex::default(),
            out: AtomicUsize::new(0),
            #[cfg(test)]
            near: Mutex::default(),
        }
    }

    fn changed(&self) {
        self.changed.send_modify(|n| *n += 1);
    }

    /// Whether a terminal is open, from here or on this device
    pub fn in_use(&self) -> bool {
        self.out.load(Ordering::Relaxed) > 0 || !self.state.lock().unwrap().sessions.is_empty()
    }

    /// Only these registrations are left
    pub fn keep(&self, mine: &[Key]) {
        crate::waiting(|| {
            let _one = self.changing.lock().unwrap();
            let left = self.state.lock().unwrap().store.keep(mine);
            if let Some(Err(e)) = left.map(|s| s.save()) {
                tracing::warn!("{e:#}");
            }
        })
    }

    pub fn unavailable() -> Option<SshUnavailable> {
        login::unavailable()
    }

    /// `me`: this device's key in the current network
    pub fn status(&self, me: &Key) -> SshStatus {
        let s = self.state.lock().unwrap();
        let net = s.store.net(me);
        SshStatus {
            unavailable: Self::unavailable(),
            on: net.on,
            account: net.account.as_ref().map(|a| a.name.clone()),
            account_id: (net.account.as_ref())
                .filter(|a| a.sid.is_none())
                .map(|a| a.uid),
            account_sid: net.account.as_ref().and_then(|a| a.sid.clone()),
            always_own: net.always_own,
            devices: (net.devices.iter())
                .map(|d| SshDevice {
                    node_key: d.key,
                    name: d.name.clone(),
                    state: d.state,
                    confirmed: d.confirmed,
                    last_used: d.last_used,
                })
                .collect(),
            // In the network served now, which may not be the one shown yet
            requests: (s.requests.iter())
                .filter(|r| s.serving == Some(*me) && !r.once)
                .map(|r| SshRequest {
                    id: r.id,
                    node_key: r.peer.key,
                    name: r.peer.name.clone(),
                    renamed: net.renamed(&r.peer),
                    guest: r.peer.guest,
                    path: None,
                    code: r.code.clone(),
                    outdated: r.code.is_none() && !net.confirmed(&r.peer.key),
                })
                .collect(),
            sessions: s.sessions.iter().map(Session::shown).collect(),
            recent: (s.recent.iter())
                .filter(|(_, at)| at.elapsed() < TOLD_FOR)
                .map(|(t, _)| t.shown())
                .collect(),
        }
    }

    // --- What the user of this device decides ---

    /// Begins a change: the count of what was taken away, with this one if it
    /// `takes`
    fn begin(&self, takes: bool) -> u64 {
        let mut s = self.state.lock().unwrap();
        if takes {
            s.taken += 1;
            // Let in, but not in yet: it is asked about again if it still may
            s.requests.iter_mut().for_each(|r| r.once = false);
        }
        s.taken
    }

    /// Changes this network's settings. What lets someone in holds once it is
    /// saved, so an error means that nothing has changed. What takes something
    /// away holds at once, whatever else is being saved, and if it cannot be
    /// saved nobody is let in after a restart. `since`: from `begin`.
    fn change(&self, me: &Key, since: u64, change: impl Fn(&mut Net)) -> Result<()> {
        let changed = |s: &State| {
            let before = s.store.net(me);
            let mut after = before.clone();
            change(&mut after);
            (before, after)
        };
        let (gives, takes) = {
            let mut s = self.state.lock().unwrap();
            let (before, after) = changed(&s);
            // Tried again because it could not be saved, it has to be saved now
            if after == before && !s.unsaved {
                return Ok(());
            }
            let gives = after.gives_more_than(&before);
            let takes = before.gives_more_than(&after);
            if !gives {
                s.store.set(me, after);
            }
            (gives, takes)
        };
        if gives {
            return crate::waiting(|| self.give(me, since, changed));
        }
        self.changed();
        crate::waiting(|| self.save(takes))
    }

    /// Writes down what holds now. `takes`: without that, someone would be let
    /// in again after a restart.
    fn save(&self, takes: bool) -> Result<()> {
        let _one = self.changing.lock().unwrap();
        let now = self.state.lock().unwrap().store.clone();
        let saved = now.save();
        let takes = {
            let mut s = self.state.lock().unwrap();
            s.unsaved = saved.is_err() && (takes || s.unsaved);
            s.unsaved
        };
        let Err(e) = saved else { return Ok(()) };
        if !takes {
            return Err(e);
        }
        match now.remove_file() {
            Ok(()) => {
                bail!("done, but it could not be saved, so SSH is off after a restart: {e:#}")
            }
            Err(_) => {
                bail!("done, but it could not be saved, so it is undone after a restart: {e:#}")
            }
        }
    }

    /// Something only to remember. Nothing waits until it is written down: a
    /// terminal, say, could not be cut off so long.
    fn note(self: &Arc<Self>, me: &Key, change: impl FnOnce(&mut Net)) {
        let mut s = self.state.lock().unwrap();
        let mut net = s.store.net(me);
        change(&mut net);
        s.store.set(me, net);
        drop(s);
        self.changed();
        let ssh = self.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(e) = ssh.save(false) {
                tracing::warn!("noting who had a terminal: {e:#}");
            }
        });
    }

    fn give(&self, me: &Key, since: u64, changed: impl Fn(&State) -> (Net, Net)) -> Result<()> {
        let _one = self.changing.lock().unwrap();
        let copy = {
            let s = self.state.lock().unwrap();
            ensure!(s.taken == since, LATE);
            s.store.copy(me, changed(&s).1)
        };
        copy.save()?;
        let mut s = self.state.lock().unwrap();
        if s.taken != since {
            // The file has it already
            let now = s.store.clone();
            drop(s);
            let saved = now.save();
            self.state.lock().unwrap().unsaved = saved.is_err();
            if saved.is_err() {
                let _ = now.remove_file();
            }
            bail!(LATE);
        }
        s.unsaved = false;
        let after = changed(&s).1;
        s.store.set(me, after);
        drop(s);
        self.changed();
        Ok(())
    }

    /// Only the account that terminals open in may let anyone in, and root
    fn may_allow(&self, me: &Key, caller: &Caller) -> Result<()> {
        let net = self.state.lock().unwrap().store.net(me);
        ensure!(net.on, "receiving terminals is off");
        Self::is_account(&net, caller)
    }

    fn is_account(net: &Net, caller: &Caller) -> Result<()> {
        let account = net.account.as_ref();
        let account = account.context("receiving terminals is off")?;
        let caller = login::account(caller, None).or_else(|_| {
            // Root, who has to name one
            login::account(caller, Some(&account.name))
        });
        ensure!(
            caller.is_ok_and(|c| (c.uid, &c.sid) == (account.uid, &account.sid)),
            "terminals open in the account {}, so only that account can allow this",
            account.name
        );
        Ok(())
    }

    /// What lets someone in without asking needs more than a click on
    /// Windows, where any program can click: Windows itself has asked, on
    /// this computer's own screen, whether an administrator agrees
    fn confirmed(caller: &Caller) -> Result<()> {
        #[cfg(windows)]
        ensure!(
            caller.as_ref().is_some_and(|c| c.admin),
            "this needs to be confirmed as administrator, on this computer"
        );
        let _ = caller;
        Ok(())
    }

    pub async fn set_access(&self, me: &Key, caller: Caller, req: SshAccess) -> Result<()> {
        let since = self.begin(req.on == Some(false) || req.always_own == Some(false));
        if req.on == Some(false) {
            return self.change(me, since, |n| n.on = false);
        }
        if req.on == Some(true) {
            self.turn_on(me, &caller, since, req.account).await?;
        }
        match req.always_own {
            Some(true) => {
                self.may_allow(me, &caller)?;
                Self::confirmed(&caller)?;
                self.change(me, since, |n| n.always_own(true))
            }
            Some(false) => self.change(me, since, |n| n.always_own(false)),
            None => Ok(()),
        }
    }

    async fn turn_on(
        &self,
        me: &Key,
        caller: &Caller,
        since: u64,
        named: Option<String>,
    ) -> Result<()> {
        match Self::unavailable() {
            Some(SshUnavailable::NoSshd) => {
                bail!("no SSH server is installed; install the package openssh-server")
            }
            Some(SshUnavailable::NoSystemd) => bail!("receiving terminals needs systemd"),
            Some(SshUnavailable::System) => {
                bail!("this kind of device cannot receive terminals")
            }
            None => {}
        }
        let account = login::account(caller, named.as_deref())?;
        Self::confirmed(caller)?;
        let now = self.state.lock().unwrap().store.net(me);
        if let Some(other) = now.account.filter(|a| now.on && *a != account) {
            bail!(
                "terminals open in the account {} now; turn that off first",
                other.name
            );
        }
        let (dir, a) = (self.dir.clone(), account.clone());
        tokio::task::spawn_blocking(move || login::Login::check(&dir, &a)).await??;
        self.change(me, since, |n| n.turn_on(account.clone()))?;
        tracing::info!(account = %account.name, "receiving terminals is on");
        Ok(())
    }

    /// `device`: its name, address or key. A name can mean several: the one
    /// remembered, the one that asks or has a terminal, and the one the server
    /// gives it to now.
    pub fn set_device(
        &self,
        me: &Key,
        caller: Caller,
        device: &str,
        engine: Option<&Engine>,
        action: SshAction,
    ) -> Result<()> {
        let since = self.begin(action != SshAction::Allow);
        let meant =
            |key: &Key, name: &str| key.to_base64() == device || name.eq_ignore_ascii_case(device);
        let of = |p: &SshPeer| meant(&p.key, &p.name).then(|| (p.key, p.name.clone()));
        let (net, asking, open) = {
            let s = self.state.lock().unwrap();
            let asking: Vec<_> = s.requests.iter().filter_map(|r| of(&r.peer)).collect();
            let open: Vec<_> = s.sessions.iter().filter_map(|t| of(&t.peer)).collect();
            (s.store.net(me), asking, open)
        };
        let named = |d: &&store::Known| (d.key, d.name.clone());
        let (known, once) = (net
            .devices
            .iter()
            .filter(|d| meant(&d.key, &d.name) || d.was_called(device)))
        .partition::<Vec<_>, _>(|d| meant(&d.key, &d.name));
        let known: Vec<_> = known.iter().map(named).collect();
        let once: Vec<_> = once.iter().map(named).collect();
        let here = || match engine {
            Some(e) => e.find_ssh_peer(device).map(|p| (p.key, p.name)),
            None => bail!("not connected, and no device {device} is remembered"),
        };
        let which = match action {
            // The one that asks, whoever the server gives the name to by now
            SshAction::Allow => match (&asking[..], &known[..]) {
                ([one], _) => vec![one.clone()],
                ([], known) => match (here(), known) {
                    // One remembered under the name may be another than the
                    // one the server gives it to
                    (Ok((key, name)), _)
                        if key.to_base64() != device && net.another(&key, &name) =>
                    {
                        bail!(
                            "another device was named {name} before; let the one that has the name now ask, and allow it then, or allow it by its key: {}",
                            key.to_base64()
                        )
                    }
                    (Ok(p), _) => vec![p],
                    (Err(_), [one]) => vec![one.clone()],
                    (Err(e), _) => return Err(e),
                },
                _ => bail!(
                    "several devices ask under the name {device}; choose in the settings of retail"
                ),
            },
            SshAction::Block => {
                let mut all = [known, once, asking, open].concat();
                match here() {
                    Ok(p) => all.push(p),
                    Err(e) if all.is_empty() => return Err(e),
                    Err(_) => {}
                }
                all
            }
            SshAction::Forget if known.is_empty() && !once.is_empty() => once,
            // An address or a full name, say
            SshAction::Forget if known.is_empty() => {
                let p = here().ok().filter(|(k, _)| net.known(k).is_some());
                vec![p.with_context(|| format!("no device {device} is remembered"))?]
            }
            SshAction::Forget => known,
        };
        match action {
            SshAction::Allow => {
                self.may_allow(me, &caller)?;
                Self::confirmed(&caller)?;
                let s = self.state.lock().unwrap();
                for (key, name) in &which {
                    let shown = |r: &Request| r.peer.key == *key && r.code.is_some();
                    ensure!(
                        net.confirmed(key) || s.requests.iter().any(shown),
                        "{name} was never let in here, so its code has to be compared first: open a terminal from it, and allow it while it waits (if it is blocked, forget it before)"
                    );
                }
            }
            // Without its block it may ask again. Nobody's account is at stake
            // if none was chosen yet.
            SshAction::Forget
                if net.account.is_some() && which.iter().any(|(k, _)| net.blocks(k)) =>
            {
                Self::is_account(&net, &caller)?;
            }
            _ => {}
        }
        self.change(me, since, |n| {
            for (key, name) in &which {
                match action {
                    SshAction::Allow => n.allow(*key, name),
                    SshAction::Block => n.block(*key, name),
                    SshAction::Forget => n.forget(key),
                }
            }
        })
    }

    pub fn answer(&self, me: &Key, caller: Caller, id: u64, answer: SshAnswer) -> Result<()> {
        if !answer.allow {
            // Also when the device has asked anew since
            let mut s = self.state.lock().unwrap();
            s.requests.retain(|r| r.peer.key != answer.node_key);
            s.quiet.insert(answer.node_key, Instant::now());
            drop(s);
            self.changed();
            return Ok(());
        }
        let since = self.begin(false);
        let found = {
            let s = self.state.lock().unwrap();
            let confirmed = s.store.net(me).confirmed(&answer.node_key);
            (s.requests.iter().filter(|_| s.serving == Some(*me)))
                .find(|r| r.id == id && r.peer.key == answer.node_key)
                .map(|r| (r.peer.clone(), confirmed || r.code.is_some()))
        };
        let (peer, known) = found.context("the request is no longer there")?;
        self.may_allow(me, &caller)?;
        ensure!(
            known,
            "{} shows no code to compare; update retail there first",
            peer.name
        );
        if answer.always {
            Self::confirmed(&caller)?;
            return self.change(me, since, |n| n.allow(peer.key, &peer.name));
        }
        if self.state.lock().unwrap().store.net(me).once_for_all(&peer) {
            return self.change(me, since, |n| {
                // Turned off meanwhile, it would be remembered for later
                if n.once_for_all(&peer) {
                    n.allow_own(peer.key, &peer.name);
                }
            });
        }
        let mut s = self.state.lock().unwrap();
        ensure!(s.taken == since, LATE);
        let request = s.requests.iter_mut().find(|r| r.id == id);
        request.context("the request is no longer there")?.once = true;
        drop(s);
        self.changed();
        Ok(())
    }

    pub fn end_session(&self, id: u64) {
        self.state.lock().unwrap().end(|t| t.id == id);
        self.changed();
    }

    // --- Receiving ---

    /// Until `stop` turns true (the session ends)
    pub async fn serve(
        self: Arc<Self>,
        engine: Arc<Engine>,
        me: Key,
        mut stop: watch::Receiver<bool>,
    ) -> Result<()> {
        let mut changed = self.changed.subscribe();
        let on = || self.state.lock().unwrap().store.net(&me).on;
        // Also when it is off by now
        login::clean_up(&self.dir).await;
        self.state.lock().unwrap().serving = Some(me);
        let mut open = JoinSet::new();
        while !*stop.borrow() {
            // Nothing listens while it is off
            if !on() {
                tokio::select! {
                    _ = changed.changed() => {}
                    _ = stop.changed() => {}
                }
                continue;
            }
            let listener = match TcpListener::bind((engine.self_ip(), SSH_PORT)).await {
                Ok(l) => l,
                Err(e) => {
                    tracing::warn!("cannot receive terminals: {e}");
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(10)) => {}
                        _ = stop.changed() => {}
                    }
                    continue;
                }
            };
            // Windows lets no one in otherwise
            let _inbound = crate::firewall::Inbound::take();
            let callers = Arc::new(Callers::default());
            while on() && !*stop.borrow() {
                let accepted = tokio::select! {
                    a = listener.accept() => Some(a),
                    _ = changed.changed() => None,
                    _ = stop.changed() => None,
                };
                while open.try_join_next().is_some() {}
                match accepted {
                    Some(Ok((conn, SocketAddr::V4(from)))) => {
                        let Some(caller) = callers.enter(IpAddr::V4(*from.ip())) else {
                            continue;
                        };
                        let (ssh, engine) = (self.clone(), engine.clone());
                        let stop = stop.clone();
                        open.spawn(async move {
                            let from = *from.ip();
                            let done = ssh.receive(&engine, me, (conn, from), caller, stop);
                            if let Err(e) = done.await {
                                tracing::debug!(%from, "a request for a terminal: {e:#}");
                            }
                        });
                    }
                    // Out of files, say: at once again would be a busy loop
                    Some(Err(_)) => tokio::time::sleep(Duration::from_millis(100)).await,
                    _ => {}
                }
            }
        }
        // Terminals end with the tunnel, which the user could not cut off any more
        self.state.lock().unwrap().serving = None;
        self.changed();
        while open.join_next().await.is_some() {}
        Ok(())
    }

    /// One connection, from its first line to the end of its terminal
    async fn receive(
        self: &Arc<Self>,
        engine: &Engine,
        me: Key,
        (mut conn, from): (TcpStream, Ipv4Addr),
        caller: crate::files::Caller,
        mut stop: watch::Receiver<bool>,
    ) -> Result<()> {
        let line = tokio::select! {
            l = wire::read_line(&mut conn) => l?,
            _ = tokio::time::sleep(Duration::from_secs(10)) => bail!("said nothing"),
            _ = stop.wait_for(|s| *s) => return Ok(()),
        };
        let key = wire::sender(&line)?;
        let peer = engine.ssh_peer(&key, from);
        let peer = peer.context("the address is not that of the device it says")?;
        let secret = engine.secret_with(&key, wire::LABEL).context("bad key")?;
        let ask: Ask = Seal {
            secret: &secret,
            from: key,
            to: me,
            nonce: None,
        }
        .open(&line)?;
        // Known now, and limited in other ways from here on
        drop(caller);
        let reply = Seal {
            secret: &secret,
            from: me,
            to: key,
            nonce: Some(ask.nonce),
        };

        let code = match self.compare(me, &peer, &ask, &mut conn, &reply).await? {
            Ok(n) => n,
            Err(no) => return wire::say(&mut conn, &reply, &no).await,
        };
        let admitted = self.admit(engine, me, &peer, code, &mut conn, &reply);
        let id = match admitted.await? {
            Ok(id) => id,
            Err(no) => return wire::say(&mut conn, &reply, &no).await,
        };
        // Listed from before the server starts, so a block in between ends it
        let _listed = Listed { ssh: self, id };
        let account = self.state.lock().unwrap().store.net(&me).account;
        let account = account.context("no account")?;
        let prepared = login::Login::new(&self.dir, &format!("{id:x}"), &account, &ask.key);
        let login = match prepared {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!("cannot open a terminal: {e:#}");
                return wire::say(&mut conn, &reply, &Reply::Broken).await;
            }
        };
        let open = Reply::Open {
            account: account.login().to_string(),
            host_key: login.host,
        };
        wire::say(&mut conn, &reply, &open).await?;
        // A copy stays here, to cut it off with
        let conn = conn.into_std()?;
        let mut running = login.start(&conn)?;
        tracing::info!(from = %peer.name, account = %account.name, "a terminal is open");
        let mut once = false;
        (self.state.lock().unwrap().sessions.iter_mut())
            .filter(|t| t.id == id)
            .for_each(|t| {
                t.started = true;
                once = t.once;
            });
        self.note(&me, |n| {
            if once && n.account.as_ref() == Some(&account) {
                n.confirm(peer.key, &peer.name);
            }
            n.used(&peer, now());
        });

        let (mut changed, mut table) = (self.changed.subscribe(), engine.table_changed.subscribe());
        let files = tokio::time::sleep(LOGIN_WITHIN);
        tokio::pin!(files);
        let mut files_left = true;
        while self.holds(engine, me, &account, id) {
            tokio::select! {
                _ = running.ended() => {
                    tracing::info!(from = %peer.name, "a terminal was closed");
                    running.hang_up();
                    return Ok(());
                }
                _ = changed.changed() => {}
                _ = table.changed() => {}
                _ = &mut files, if files_left => {
                    files_left = false;
                    running.forget_files();
                }
            }
        }
        tracing::info!(from = %peer.name, "a terminal is cut off");
        running.end(&conn).await;
        Ok(())
    }

    /// The code that both devices show, if the user is going to be asked
    /// about one that was never let in: `None` if not, or if it is too old to
    /// show one. Or what to answer instead.
    async fn compare(
        &self,
        me: Key,
        peer: &SshPeer,
        ask: &Ask,
        conn: &mut TcpStream,
        reply: &Seal<'_>,
    ) -> Result<std::result::Result<Option<String>, Reply>> {
        let Some(commit) = ask.commit else {
            return Ok(Ok(None));
        };
        {
            let mut s = self.state.lock().unwrap();
            let net = s.store.net(&me);
            if net.verdict(peer) != Verdict::Ask || net.confirmed(&peer.key) {
                return Ok(Ok(None));
            }
            let quiet = s.quiet.get(&peer.key);
            if quiet.is_some_and(|at| at.elapsed() < QUIET) {
                return Ok(Err(Reply::No));
            }
            // Counted before it can know its code, whether it goes on or not
            s.codes.retain(|at| at.elapsed() < Duration::from_secs(60));
            if s.codes.len() >= CODES {
                return Ok(Err(Reply::Busy));
            }
            s.codes.push_back(Instant::now());
        }
        let part = wire::random();
        wire::say(conn, reply, &Reply::Compare { part }).await?;
        let line = tokio::time::timeout(Duration::from_secs(10), wire::read_line(conn));
        let from = Seal {
            from: peer.key,
            to: me,
            ..*reply
        };
        let theirs: wire::Reveal = from.open(&line.await.context("shows no code")??)?;
        ensure!(
            wire::commit(&peer.key, &me, &theirs.part) == commit,
            "its code is not the one it was bound to"
        );
        let both = wire::Both {
            from: peer.key,
            to: me,
            ask,
        };
        Ok(Ok(Some(both.code(&theirs.part, &part))))
    }

    /// Lets the device in, asking the user if need be: the session's number,
    /// or what to answer instead
    async fn admit(
        &self,
        engine: &Engine,
        me: Key,
        peer: &SshPeer,
        code: Option<String>,
        conn: &mut TcpStream,
        reply: &Seal<'_>,
    ) -> Result<std::result::Result<u64, Reply>> {
        let (mut changed, mut table) = (self.changed.subscribe(), engine.table_changed.subscribe());
        let mut asked: Option<Asked<'_>> = None;
        let until = tokio::time::sleep(ASK_FOR);
        tokio::pin!(until);
        loop {
            if let Some(answer) = self.look(engine, me, peer, &code, &mut asked) {
                return Ok(answer);
            }
            if let Some(a) = asked.as_mut().filter(|a| !a.told) {
                a.told = true;
                wire::say(conn, reply, &Reply::Wait).await?;
            }
            let mut b = [0u8; 1];
            tokio::select! {
                _ = changed.changed() => {}
                _ = table.changed() => {}
                _ = &mut until => return Ok(Err(Reply::No)),
                // It has nothing to say while it waits, so this is its end
                _ = conn.peek(&mut b) => bail!("gave up waiting"),
            }
        }
    }

    /// How the device stands now: `None` while the user has not answered
    fn look<'a>(
        &'a self,
        engine: &Engine,
        me: Key,
        peer: &SshPeer,
        code: &Option<String>,
        asked: &mut Option<Asked<'a>>,
    ) -> Option<std::result::Result<u64, Reply>> {
        // As the network has it now, not as it was when it asked
        let peer = engine.ssh_peer(&peer.key, peer.ip);
        let mut s = self.state.lock().unwrap();
        let Some(peer) = peer.filter(|_| s.serving == Some(me)) else {
            return Some(Err(Reply::No));
        };
        let verdict = s.store.net(&me).verdict(&peer);
        let mine = |r: &&Request| asked.as_ref().is_some_and(|a| a.id == r.id);
        let once = verdict == Verdict::Ask && s.requests.iter().find(mine).is_some_and(|r| r.once);
        match verdict {
            Verdict::Refuse => Some(Err(Reply::No)),
            _ if once || verdict == Verdict::Open => {
                let mine = s.sessions.iter().filter(|t| t.peer.key == peer.key);
                if mine.count() >= MAX_PER_DEVICE || s.sessions.len() >= MAX_SESSIONS {
                    return Some(Err(Reply::Busy));
                }
                let id = new_id();
                s.sessions.push(Session {
                    id,
                    peer,
                    since: Instant::now(),
                    once,
                    started: false,
                });
                Some(Ok(id))
            }
            _ => {
                if let Some(a) = asked {
                    // Gone: answered no, or the device asked anew
                    let waits = s.requests.iter().any(|r| r.id == a.id);
                    return (!waits).then_some(Err(Reply::No));
                }
                s.quiet.retain(|_, at| at.elapsed() < QUIET);
                if s.quiet.contains_key(&peer.key) {
                    return Some(Err(Reply::No));
                }
                s.requests.retain(|r| r.peer.key != peer.key);
                // No two that wait show the same: one could be taken for the
                // other. The device asks anew, which makes another code.
                let same = |r: &Request| code.is_some() && r.code == *code;
                if s.requests.len() >= MAX_REQUESTS || s.requests.iter().any(same) {
                    return Some(Err(Reply::Busy));
                }
                let id = new_id();
                tracing::info!(from = %peer.name, "a device asks for a terminal");
                s.requests.push(Request {
                    id,
                    peer,
                    code: code.clone(),
                    once: false,
                });
                *asked = Some(Asked {
                    ssh: self,
                    id,
                    told: false,
                });
                drop(s);
                // An older request of the same device is over
                self.changed();
                None
            }
        }
    }

    /// Whether a terminal may stay open
    fn holds(&self, engine: &Engine, me: Key, account: &store::Account, id: u64) -> bool {
        let s = self.state.lock().unwrap();
        let Some(t) = s.sessions.iter().find(|t| t.id == id) else {
            return false;
        };
        let net = s.store.net(&me);
        s.serving == Some(me)
            && net.account.as_ref() == Some(account)
            && engine
                .ssh_peer(&t.peer.key, t.peer.ip)
                .is_some_and(|p| match net.verdict(&p) {
                    Verdict::Open => true,
                    // Not if it was opened as an own device's, which it no
                    // longer is
                    Verdict::Ask => t.once || p.own || !t.peer.own,
                    Verdict::Refuse => false,
                })
    }

    // --- Asking ---

    /// Asks a device for a terminal, saying how it goes
    pub async fn open(
        self: &Arc<Self>,
        engine: &Engine,
        me: &Key,
        req: SshOpen,
        tell: &mpsc::Sender<SshOpening>,
    ) -> Result<SshReady> {
        let peer = engine.find_ssh_peer(&req.device)?;
        ensure!(peer.takes, refused(&peer, SshRefusal::Groups));
        // What was typed counts too: it can also be a host name or an address
        let mut names = vec![peer.name.clone()];
        // The apps give the key of the one chosen, and show what it calls itself
        let by_key = req.device == peer.key.to_base64();
        if !by_key {
            names.push(req.device.to_lowercase());
        }
        let before = self.state.lock().unwrap().store.net(me);
        let shown = by_key.then_some(&*peer.hostname);
        let other = before.other_before(&peer.key, &names, shown);
        if let Some(name) = other.filter(|_| !req.new_device) {
            let why = SshRefusal::OtherDevice;
            bail!(Refused { name, why });
        }
        let to = SocketAddr::from((peer.ip, SSH_PORT));
        #[cfg(test)]
        let to = self.near.lock().unwrap().unwrap_or(to);
        let conn = tokio::time::timeout(Duration::from_secs(15), TcpStream::connect(to)).await;
        let conn = match conn {
            Ok(Ok(c)) => c,
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                bail!(refused(&peer, SshRefusal::Off))
            }
            Ok(Err(e)) => return Err(e).with_context(|| format!("reaching {}", peer.name)),
            Err(_) => bail!(refused(&peer, SshRefusal::NoAnswer)),
        };
        let _ = conn.set_nodelay(true);
        let ready = self.ask(engine, me, &peer, conn, tell).await?;
        self.note(me, |n| n.note_opened(peer.key, &names, &peer.hostname));
        Ok(ready)
    }

    async fn ask(
        self: &Arc<Self>,
        engine: &Engine,
        me: &Key,
        peer: &SshPeer,
        mut conn: TcpStream,
        tell: &mpsc::Sender<SshOpening>,
    ) -> Result<SshReady> {
        let secret = engine.secret_with(&peer.key, wire::LABEL);
        let secret = secret.context("bad key")?;
        let key = wire::OneKey::new()?;
        let part = wire::random();
        let ask = Ask {
            nonce: wire::random(),
            key: key.public,
            commit: Some(wire::commit(me, &peer.key, &part)),
        };
        let seal = Seal {
            secret: &secret,
            from: *me,
            to: peer.key,
            nonce: None,
        };
        wire::say(&mut conn, &seal, &ask).await?;
        let theirs = Seal {
            secret: &secret,
            from: peer.key,
            to: *me,
            nonce: Some(ask.nonce),
        };
        let no = |why| Err(refused(peer, why));
        let mut until = Instant::now() + Duration::from_secs(20);
        let (mut code, mut waits) = (None, false);
        let (account, host_key) = loop {
            let line = tokio::select! {
                l = wire::read_line(&mut conn) => l,
                _ = tokio::time::sleep_until(until.into()) => return no(SshRefusal::NoAnswer),
                _ = tell.closed() => bail!("given up"),
            };
            let Ok(line) = line else {
                return no(SshRefusal::NoAnswer);
            };
            match theirs.open::<Reply>(&line)? {
                // Only once: the longer the code is shown, the more often one
                // in between could try for the same
                Reply::Wait if !waits => {
                    waits = true;
                    until = Instant::now() + ASK_FOR + Duration::from_secs(10);
                    let name = peer.name.clone();
                    let code = code.clone();
                    let _ = tell.send(SshOpening::Waiting { name, code }).await;
                }
                Reply::Wait => {}
                // Only once: another part would give another code
                Reply::Compare { part: their } if code.is_none() => {
                    let mine = Seal {
                        nonce: Some(ask.nonce),
                        ..seal
                    };
                    wire::say(&mut conn, &mine, &wire::Reveal { part }).await?;
                    let both = wire::Both {
                        from: *me,
                        to: peer.key,
                        ask: &ask,
                    };
                    code = Some(both.code(&part, &their));
                }
                Reply::Compare { .. } => bail!("{} asked for two codes", peer.name),
                Reply::Open { account, host_key } => break (account, host_key),
                Reply::No => return no(SshRefusal::NotAllowed),
                Reply::Busy => return no(SshRefusal::Busy),
                Reply::Broken => return no(SshRefusal::Broken),
            }
        };
        ensure!(
            wire::plain_account(&account),
            "{} answered with an account name that cannot be used",
            peer.name
        );
        let ticket: String = wire::random()
            .0
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let until = Instant::now() + LOGIN_WITHIN;
        let mut waiting = self.tickets.lock().unwrap();
        waiting.insert(ticket.clone(), Ticket { conn, until });
        drop(waiting);
        // Unused, it ends by itself
        let ssh = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(LOGIN_WITHIN).await;
            let now = Instant::now();
            (ssh.tickets.lock().unwrap()).retain(|_, t| t.until > now);
        });
        Ok(SshReady {
            name: peer.name.clone(),
            account,
            host_key: wire::public_line(&host_key),
            key: key.private(),
            ticket,
        })
    }

    /// The connection a ticket is for, once
    pub fn take(&self, ticket: &str) -> Option<TcpStream> {
        let t = self.tickets.lock().unwrap().remove(ticket)?;
        (t.until > Instant::now()).then_some(t.conn)
    }

    /// Carries a terminal between the `ssh` here and the other device, until
    /// either ends or the tunnel does
    pub async fn carry(
        &self,
        local: impl tokio::io::AsyncRead + tokio::io::AsyncWrite,
        mut conn: TcpStream,
        mut stop: watch::Receiver<bool>,
    ) {
        use tokio::io::{AsyncWriteExt, copy, split};
        self.out.fetch_add(1, Ordering::Relaxed);
        let ((mut from, mut to), (mut theirs, mut ours)) = (split(local), conn.split());
        let up = async {
            let _ = copy(&mut from, &mut ours).await;
            let _ = ours.shutdown().await;
        };
        let down = async {
            let _ = copy(&mut theirs, &mut to).await;
            let _ = to.shutdown().await;
        };
        tokio::pin!(up, down);
        // `ssh` never closes just one way, so either end is the end
        let both = async {
            tokio::select! {
                _ = &mut up => { let _ = tokio::time::timeout(LINGER, down).await; }
                _ = &mut down => { let _ = tokio::time::timeout(LINGER, up).await; }
            }
        };
        tokio::select! {
            _ = both => {}
            _ = stop.wait_for(|s| *s) => {}
        }
        self.out.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A request in the list, for as long as the device waits
struct Asked<'a> {
    ssh: &'a Ssh,
    id: u64,
    told: bool,
}

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        let mut s = self.ssh.state.lock().unwrap();
        s.requests.retain(|r| r.id != self.id);
    }
}

/// A terminal in the list, until it has ended
struct Listed<'a> {
    ssh: &'a Ssh,
    id: u64,
}

impl Drop for Listed<'_> {
    fn drop(&mut self) {
        self.ssh.end_session(self.id);
    }
}

fn now() -> i64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.map_or(0, |d| d.as_secs() as i64)
}
