//! What the network's server may change without asking.
//!
//! The server hands out names, addresses and keys, so whoever took it over
//! could put a device of their own in another's place, lead part of the
//! traffic through it, or have this one open ports. This device therefore
//! remembers the key each device had. A new one is connected without asking,
//! as an invite is enough to join; one under the name or address of a device
//! that was here before waits for the user (`held` in engine.rs), and so do
//! new routes and the role of helper node.
//!
//! What the server says when this device first hears from it is taken as it
//! is: there is nothing yet to compare it with.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use retail_proto::Key;
use retail_proto::api::{NetMap, Node, TrustAction, TrustAsk, TrustRequest, TrustStatus};
use retail_proto::route::Ipv4Net;
use serde::{Deserialize, Serialize};

use crate::engine::network_name;

#[cfg(all(test, target_os = "macos"))]
mod tests;

/// Several times what a network has: a server that names ever more devices is
/// not to fill the disk. Those beyond wait for the user.
const MAX_DEVICES: usize = 4096;
const MAX_BEFORE: usize = 16;

/// What the server may say about a device
#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    /// Not connected
    pub held: bool,
    /// Networks reached through it, or whatever the server says
    pub routes: Option<Vec<Ipv4Net>>,
}

impl Default for Verdict {
    fn default() -> Self {
        Verdict {
            held: true,
            routes: Some(Vec::new()),
        }
    }
}

impl Verdict {
    /// As the server has it
    pub fn free() -> Self {
        Verdict {
            held: false,
            routes: None,
        }
    }
}

pub struct Judged {
    pub devices: HashMap<Key, Verdict>,
    /// This device may be the network's helper node
    pub helper: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Device {
    key: Key,
    name: String,
    ip: Ipv4Addr,
    /// Names and addresses it had before. They stay its own: else the server
    /// could first rename this one, then give its name to another.
    #[serde(default)]
    before: Vec<String>,
    #[serde(default)]
    blocked: bool,
    /// Its files may be saved without asking, if the server calls it one of
    /// the user's own
    #[serde(default)]
    files: bool,
    /// Networks reached through it
    #[serde(default)]
    routes: BTreeSet<String>,
    #[serde(default)]
    refused: BTreeSet<String>,
}

impl Device {
    fn new(d: &Seen) -> Self {
        Device {
            key: d.key,
            name: d.name.clone(),
            ip: d.ip,
            before: Vec::new(),
            blocked: false,
            files: false,
            routes: BTreeSet::new(),
            refused: BTreeSet::new(),
        }
    }

    /// Whether its name or address is or was this one's
    fn was(&self, d: &Seen) -> bool {
        let ip = d.ip.to_string();
        self.name == d.name
            || self.ip == d.ip
            || self.before.iter().any(|b| *b == d.name || *b == ip)
    }

    /// Gives up what is another's from now on
    fn leave(&mut self, d: &Seen) {
        let ip = d.ip.to_string();
        self.before.retain(|b| *b != d.name && *b != ip);
    }

    fn update(&mut self, d: &Seen) {
        for (was, now) in [
            (self.name.clone(), d.name.clone()),
            (self.ip.to_string(), d.ip.to_string()),
        ] {
            // The first ones are kept: those after may be made up
            if was != now && !self.before.contains(&was) && self.before.len() < MAX_BEFORE {
                self.before.push(was);
            }
        }
        (self.name, self.ip) = (d.name.clone(), d.ip);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Net {
    /// The server is believed whatever it says
    #[serde(default)]
    open: bool,
    /// What was there is taken as it was
    #[serde(default)]
    begun: bool,
    #[serde(default)]
    devices: Vec<Device>,
    /// Whether the user lets this device be the network's helper node
    #[serde(default)]
    helper: Option<bool>,
}

/// A device as the server tells of it
#[derive(Debug, Clone, PartialEq)]
struct Seen {
    key: Key,
    name: String,
    ip: Ipv4Addr,
    own: bool,
    routes: Vec<Ipv4Net>,
    /// Those of `routes` that this device would use
    used: Vec<Ipv4Net>,
}

impl Net {
    fn known(&self, key: &Key) -> Option<&Device> {
        self.devices.iter().find(|d| d.key == *key)
    }

    fn known_mut(&mut self, key: &Key) -> Option<&mut Device> {
        self.devices.iter_mut().find(|d| d.key == *key)
    }

    /// Whether another device had its name or address
    fn anothers(&self, d: &Seen) -> bool {
        let mut others = self.devices.iter().filter(|k| k.key != d.key);
        others.any(|k| !k.blocked && k.was(d))
    }

    fn lets_in(&self, d: &Seen) -> bool {
        match self.known(&d.key) {
            Some(k) => !k.blocked && (self.open || !self.anothers(d)),
            None => self.open,
        }
    }

    fn begin(&mut self, seen: &[Seen], helper: bool) {
        self.devices.retain(|k| k.blocked);
        for d in seen {
            if self.known(&d.key).is_none() {
                self.devices.push(Device {
                    files: d.own,
                    routes: d.routes.iter().map(Ipv4Net::to_string).collect(),
                    ..Device::new(d)
                });
            }
        }
        self.helper = helper.then_some(true);
        self.begun = true;
    }

    /// Remembers who is there, but nobody in another's place
    fn learn(&mut self, seen: &[Seen]) {
        // First those known, whose names are not for the new ones to take
        let (known, new): (Vec<_>, Vec<_>) =
            (seen.iter()).partition(|d| self.known(&d.key).is_some());
        for d in known.into_iter().chain(new) {
            if self.anothers(d) {
                continue;
            }
            if let Some(k) = self.known_mut(&d.key) {
                k.update(d);
            } else if self.devices.len() < MAX_DEVICES {
                self.devices.push(Device::new(d));
            }
        }
    }

    /// The user says that this device now has the name and address
    fn allow(&mut self, d: &Seen, seen: &[Seen]) {
        let there = |key: &Key| seen.iter().any(|s| s.key == *key);
        // One that is gone was replaced
        (self.devices).retain(|k| k.key == d.key || k.blocked || !k.was(d) || there(&k.key));
        for k in self.devices.iter_mut().filter(|k| k.key != d.key) {
            if let Some(now) = seen.iter().find(|s| s.key == k.key)
                && !k.blocked
                && k.was(d)
            {
                (k.name, k.ip) = (now.name.clone(), now.ip);
            }
            k.leave(d);
        }
        match self.known_mut(&d.key) {
            Some(k) => {
                k.blocked = false;
                k.update(d);
            }
            None => self.devices.push(Device::new(d)),
        }
    }

    fn judged(&self, seen: &[Seen]) -> Judged {
        let of = |d: &Seen| match self.known(&d.key) {
            _ if !self.lets_in(d) => Verdict::default(),
            Some(k) if !self.open => {
                let routes = d.routes.iter().copied();
                Verdict {
                    held: false,
                    routes: Some(
                        routes
                            .filter(|r| k.routes.contains(&r.to_string()))
                            .collect(),
                    ),
                }
            }
            _ => Verdict::free(),
        };
        Judged {
            devices: seen.iter().map(|d| (d.key, of(d))).collect(),
            helper: self.open || self.helper == Some(true),
        }
    }
}

struct Inner {
    path: PathBuf,
    /// By this device's own key in each
    nets: BTreeMap<String, Net>,
    /// There was a file, and it could not be read
    lost: bool,
    /// The network this device is in now
    me: Option<Key>,
    seen: Vec<Seen>,
    /// The server wants this device to be the helper node
    helper: bool,
}

pub struct Trust {
    inner: Mutex<Inner>,
    saving: Mutex<()>,
}

fn seen(n: &Node, local: &[Ipv4Net]) -> Seen {
    let name = match n.dns_name.is_empty() {
        true => &n.hostname,
        false => &n.dns_name,
    };
    let used = |r: &&Ipv4Net| !local.iter().any(|l| l.overlaps(r));
    Seen {
        key: n.node_key,
        name: network_name(name).to_lowercase(),
        ip: n.ip,
        own: n.own,
        used: n.routes.iter().filter(used).copied().collect(),
        routes: n.routes.clone(),
    }
}

fn load(path: &Path) -> Result<BTreeMap<String, Net>> {
    match std::fs::read(path) {
        Ok(b) => Ok(serde_json::from_slice(&b)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e.into()),
    }
}

fn save(path: &Path, nets: &BTreeMap<String, Net>) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("json.tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let write = || -> std::io::Result<()> {
        let mut f = opts.open(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(nets)?)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    };
    write().with_context(|| format!("writing {}", path.display()))
}

impl Inner {
    fn net(&self, me: &Key) -> Net {
        self.nets.get(&me.to_base64()).cloned().unwrap_or_default()
    }
}

impl Trust {
    pub fn new(state_dir: &Path) -> Self {
        let path = state_dir.join("trust.json");
        let (nets, lost) = match load(&path) {
            Ok(nets) => (nets, false),
            Err(e) => {
                tracing::error!(
                    "reading {}: {e:#}; which devices were here is not known",
                    path.display()
                );
                (BTreeMap::new(), true)
            }
        };
        Trust {
            inner: Mutex::new(Inner {
                path,
                nets,
                lost,
                me: None,
                seen: Vec::new(),
                helper: false,
            }),
            saving: Mutex::default(),
        }
    }

    /// Writes down what holds now
    fn save(&self) -> Result<()> {
        crate::waiting(|| {
            let _one = self.saving.lock().unwrap();
            let (path, nets) = {
                let s = self.inner.lock().unwrap();
                (s.path.clone(), s.nets.clone())
            };
            save(&path, &nets)
        })
    }

    fn save_or_say(&self) {
        if let Err(e) = self.save() {
            tracing::error!("saving which devices are here: {e:#}");
        }
    }

    /// Only these registrations are left
    pub fn keep(&self, mine: &[Key]) {
        let mine: Vec<String> = mine.iter().map(Key::to_base64).collect();
        let changed = {
            let mut s = self.inner.lock().unwrap();
            let before = s.nets.len();
            s.nets.retain(|k, _| mine.contains(k));
            s.nets.len() != before
        };
        if changed {
            self.save_or_say();
        }
    }

    /// What the server may say about the devices in `nm`. `me`: this device.
    pub fn judge(&self, me: &Key, nm: &NetMap, peers: Vec<&Node>) -> Judged {
        let local = crate::host::local_networks();
        let there: Vec<Seen> = peers.into_iter().map(|n| seen(n, &local)).collect();
        let (judged, changed) = {
            let mut s = self.inner.lock().unwrap();
            let before = s.net(me);
            let mut net = before.clone();
            // With the file lost, routes and the rest are asked about again
            net.begun |= s.lost;
            // Without its key valid the server may name nobody
            if !net.begun && !nm.expired {
                net.begin(&there, nm.helper);
            }
            if net.begun && !net.open {
                net.learn(&there);
            }
            let judged = net.judged(&there);
            let changed = net != before;
            s.nets.insert(me.to_base64(), net);
            (s.me, s.helper, s.seen) = (Some(*me), nm.helper, there);
            (judged, changed)
        };
        if changed {
            self.save_or_say();
        }
        judged
    }

    pub fn status(&self, me: &Key) -> TrustStatus {
        let s = self.inner.lock().unwrap();
        let net = s.net(me);
        let say = |key: &Key, name: &str, ask| TrustRequest {
            node_key: *key,
            name: name.to_string(),
            ask,
        };
        let mut t = TrustStatus {
            open: net.open,
            ..Default::default()
        };
        for k in &net.devices {
            if k.blocked {
                t.refused.push(say(&k.key, &k.name, TrustAsk::Device));
            }
            let nets = k.refused.iter().filter_map(|r| r.parse().ok());
            (t.refused).extend(nets.map(|r| say(&k.key, &k.name, TrustAsk::Route(r))));
        }
        if net.helper == Some(false) {
            t.refused.push(say(me, "", TrustAsk::Helper));
        }
        if s.me != Some(*me) || net.open || !net.begun {
            return t;
        }
        for d in &s.seen {
            match net.known(&d.key) {
                Some(k) if k.blocked => {}
                Some(k) if net.lets_in(d) => {
                    let new = |r: &&Ipv4Net| {
                        let r = r.to_string();
                        !k.routes.contains(&r) && !k.refused.contains(&r)
                    };
                    let new = d.used.iter().filter(new);
                    (t.requests).extend(new.map(|r| say(&d.key, &d.name, TrustAsk::Route(*r))));
                }
                _ => t.requests.push(say(&d.key, &d.name, TrustAsk::Device)),
            }
        }
        if s.helper && net.helper.is_none() {
            t.requests.push(say(me, "", TrustAsk::Helper));
        }
        t
    }

    /// The user decided
    pub fn act(&self, me: &Key, action: TrustAction) -> Result<()> {
        let (before, gives) = {
            let mut s = self.inner.lock().unwrap();
            let before = s.net(me);
            let mut net = before.clone();
            let gives = match action {
                TrustAction::Answer { device, ask, on } => {
                    let d = s.seen.iter().find(|d| d.key == device);
                    match ask {
                        TrustAsk::Helper => net.helper = Some(on),
                        TrustAsk::Route(r) => {
                            let k = net.known_mut(&device).context("no such device")?;
                            let (yes, no) = match on {
                                true => (&mut k.routes, &mut k.refused),
                                false => (&mut k.refused, &mut k.routes),
                            };
                            no.remove(&r.to_string());
                            yes.insert(r.to_string());
                        }
                        TrustAsk::Device => match (d, on) {
                            (Some(d), true) => net.allow(d, &s.seen),
                            // It is asked about if it comes back
                            (None, true) => net.devices.retain(|k| k.key != device),
                            (d, false) => {
                                if net.known(&device).is_none() {
                                    net.devices.push(Device::new(d.context("no such device")?));
                                }
                                if let Some(k) = net.known_mut(&device) {
                                    k.blocked = true;
                                }
                            }
                        },
                    }
                    on
                }
                TrustAction::Open { on } => {
                    if net.open && !on {
                        net.begin(&s.seen, s.helper);
                    }
                    net.open = on;
                    on
                }
            };
            s.nets.insert(me.to_base64(), net);
            (before, gives)
        };
        let saved = self.save();
        // What takes something away holds, saved or not
        if saved.is_err() && gives {
            let mut s = self.inner.lock().unwrap();
            s.nets.insert(me.to_base64(), before);
        }
        saved
    }

    /// Whether files from the device at `ip` may be saved without asking, if
    /// the user wants that for their own
    pub fn takes_files(&self, ip: Ipv4Addr) -> bool {
        let s = self.inner.lock().unwrap();
        let Some(net) = s.me.map(|me| s.net(&me)) else {
            return false;
        };
        let k = net.devices.iter().find(|k| k.ip == ip && !k.blocked);
        net.open || k.is_some_and(|k| k.files)
    }

    /// The user took a file from the device at `ip`
    pub fn took_file(&self, ip: Ipv4Addr) {
        let changed = {
            let mut s = self.inner.lock().unwrap();
            let Some(me) = s.me else {
                return;
            };
            let own = (s.seen.iter().find(|d| d.ip == ip && d.own)).map(|d| d.key);
            let net = s.nets.get_mut(&me.to_base64());
            let k = net.zip(own).and_then(|(net, key)| net.known_mut(&key));
            k.is_some_and(|k| !std::mem::replace(&mut k.files, true))
        };
        if changed {
            self.save_or_say();
        }
    }
}
