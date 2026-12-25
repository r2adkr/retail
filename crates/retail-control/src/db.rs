//! Nodes and auth keys in one JSON file, rewritten atomically on every change
//! that matters across restarts.
//!
//! The data is small and the hosting daemon is its only writer, so a database
//! engine would only add code and memory. Endpoints and last-seen times change
//! often and stay in memory. Nodes report endpoints again whenever they connect.

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use retail_proto::Key;
use retail_proto::api::{RegisterRequest, RegisterResponse};
use retail_proto::group::{self, Group};
use retail_proto::mesh::{self, DEFAULT_CIDR};
use retail_proto::route::Ipv4Net;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::audit::{self, AuditLog};

const AUTH_KEY_PREFIX: &str = "rtl-auth-";

#[derive(Clone)]
pub struct Db {
    inner: Arc<Mutex<Store>>,
}

struct Store {
    path: PathBuf,
    data: Data,
    /// When this server started: devices count as seen then at the latest,
    /// so downtime or an old backup never makes them all look inactive
    started_at: i64,
    audit: AuditLog,
    /// Today's lines in it of what anyone can bring about again and again:
    /// refusals (`None`), and each device joining again
    repeats: std::collections::HashMap<Option<i64>, u32>,
    repeats_day: i64,
    /// For devices whose token this server does not know (`proof.rs`)
    challenge: crate::proof::Challenge,
}

/// More of the same are not written down that day, or they would push the
/// rest out of the audit log
const REPEATS_A_DAY: u32 = 20;

#[derive(Clone, Default, Serialize, Deserialize)]
struct Data {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mesh_cidr: Option<Ipv4Net>,
    #[serde(default)]
    next_id: i64,
    /// The address given out last
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_ip: Option<Ipv4Addr>,
    #[serde(default)]
    nodes: Vec<NodeRec>,
    #[serde(default)]
    keys: Vec<KeyRec>,
    /// Never empty once read: a file without them is from before groups
    #[serde(default)]
    groups: Vec<Group>,
    /// Narrows what groups allow, `None` for not at all
    #[serde(default, skip_serializing_if = "Option::is_none")]
    acl: Option<retail_proto::acl::AclPolicy>,
    /// The member device that is this server's helper node
    #[serde(default, skip_serializing_if = "Option::is_none")]
    helper_device: Option<i64>,
    /// Device keys expire this many days after joining or renewal
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key_expiry_days: Option<u32>,
    /// Devices not seen for this many days are removed
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remove_inactive_days: Option<u32>,
}

impl Data {
    fn mesh_cidr(&self) -> Ipv4Net {
        self.mesh_cidr.unwrap_or(DEFAULT_CIDR)
    }

    /// Data from before groups: every device reached every other, and so did
    /// whoever joined with an invite. That stays as it was.
    fn add_groups(&mut self) {
        if !self.groups.is_empty() {
            // The administrator's own devices may do everything, also what
            // this was saved without: a permission for terminals came later
            for g in self.groups.iter_mut().filter(|g| g.id == group::MINE) {
                g.ssh = true;
            }
            return;
        }
        self.groups = Group::defaults();
        for n in &mut self.nodes {
            n.groups = vec![group::MINE];
        }
        for k in &mut self.keys {
            k.groups = vec![group::MINE];
        }
    }

    /// `groups` in order and without repeats, if all of them exist
    fn check_groups(&self, groups: &[i64]) -> Result<Vec<i64>> {
        let mut out = groups.to_vec();
        out.sort_unstable();
        out.dedup();
        if let Some(id) = out
            .iter()
            .find(|id| !self.groups.iter().any(|g| g.id == **id))
        {
            anyhow::bail!("there is no group {id}");
        }
        Ok(out)
    }

    /// The same for whatever lets devices in: it says which groups they go in
    fn check_entry(&self, groups: &[i64]) -> Result<Vec<i64>> {
        if groups.is_empty() {
            anyhow::bail!("choose the groups for whoever joins first");
        }
        self.check_groups(groups)
    }

    /// For the audit log
    fn group_names(&self, groups: &[i64]) -> String {
        let names: Vec<_> = groups
            .iter()
            .map(|id| match *id {
                group::MINE => "my devices".to_string(),
                group::GUESTS => "guests".to_string(),
                id => self
                    .groups
                    .iter()
                    .find(|g| g.id == id)
                    .map_or_else(|| format!("#{id}"), |g| g.name.clone()),
            })
            .collect();
        if names.is_empty() {
            "none".into()
        } else {
            names.join(", ")
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct NodeRec {
    id: i64,
    node_key: Key,
    token_hash: String,
    hostname: String,
    os: String,
    ip: Ipv4Addr,
    created_at: i64,
    #[serde(skip)]
    endpoints: Vec<SocketAddr>,
    #[serde(default)]
    last_seen: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    #[serde(default)]
    groups: Vec<i64>,
    /// MagicDNS label, unique, kept once given so a later rename cannot take
    /// another device's name
    #[serde(default)]
    label: String,
    /// When the key expires, `None` for never
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<i64>,
    /// Exempt from key expiry (the hosting device, or by the administrator)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    no_expiry: bool,
    /// Exempt while it is the helper device; ends with that role
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    helper_exempt: bool,
    /// The invite it joined with
    #[serde(default, skip_serializing_if = "Option::is_none")]
    invite_id: Option<i64>,
    /// Networks the administrator lets it route
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    routes: Vec<Ipv4Net>,
    /// Its local networks as last reported, for waking it
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    lan: Vec<retail_proto::api::LanPort>,
    /// A plain WireGuard app: key of the hosting device it connects to
    #[serde(default, skip_serializing_if = "Option::is_none")]
    via: Option<Key>,
    /// The last removal of a device this one has not confirmed hearing of.
    /// Until then it may still talk to the removed device directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    untold: Option<i64>,
}

impl NodeRec {
    /// Exempt from key expiry and inactivity removal
    fn exempt(&self) -> bool {
        self.no_expiry || self.helper_exempt
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct KeyRec {
    id: i64,
    key_hash: String,
    reusable: bool,
    used: bool,
    expires_at: i64,
    created_at: i64,
    /// Named invites are reusable, at most one live code per name
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    /// Kept in the clear for named invites only, so client downloads can
    /// embed the code later. The data directory is admin-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    secret: Option<String>,
    #[serde(default)]
    uses: u64,
    /// The hosting device's own invite: who joins with it never expires
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    host: bool,
    /// Devices that join with it go in these groups
    #[serde(default)]
    groups: Vec<i64>,
}

#[derive(Debug, Clone)]
pub struct NodeRow {
    pub id: i64,
    pub node_key: Key,
    pub hostname: String,
    pub os: String,
    pub ip: Ipv4Addr,
    pub endpoints: Vec<SocketAddr>,
    pub last_seen: Option<i64>,
    pub tags: Vec<String>,
    pub groups: Vec<i64>,
    /// `<label>.retail.internal`
    pub dns_name: String,
    pub expires_at: Option<i64>,
    /// The invite it joined with, while that invite exists
    pub invite_id: Option<i64>,
    pub approved_routes: Vec<Ipv4Net>,
    pub lan: Vec<retail_proto::api::LanPort>,
    /// See [`retail_proto::api::Node::via`]
    pub via: Option<Key>,
    /// Has not confirmed hearing of the last removal of a device
    pub untold: bool,
}

impl NodeRow {
    pub fn expired(&self, now: i64) -> bool {
        self.expires_at.is_some_and(|t| t <= now)
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PreauthRow {
    pub id: i64,
    pub reusable: bool,
    pub used: bool,
    pub expires_at: i64,
    pub created_at: i64,
    pub name: Option<String>,
    pub uses: u64,
    pub groups: Vec<i64>,
}

/// Expiry of invites that never expire
pub const NEVER: i64 = i64::MAX;

/// Every device gets a list of the others, which has to stay below what one
/// takes in a message (`MAX_NETMAP` in server.rs)
pub const MAX_NODES: usize = 1000;

/// So many devices of a network join with one invite, so that whoever has it
/// cannot fill the network, or the lines of those in it with longer lists
pub const MAX_PER_INVITE: usize = 100;

/// Plain WireGuard devices. For each, the hosting device's list says what it
/// takes from every other device.
pub const MAX_WIREGUARD: usize = 100;

#[derive(Debug)]
pub enum RegisterError {
    InvalidAuthKey,
    /// The key belongs to a node, and the request has neither its token nor a
    /// proof of its private key
    KeyInUse,
    AddressSpaceExhausted,
    /// `MAX_NODES`
    NetworkFull,
    /// `MAX_PER_INVITE`
    InviteFull,
    ClientUpgradeRequired,
    Internal(anyhow::Error),
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// Tokens and auth keys are 256-bit random values, so a fast unsalted hash is sufficient
/// Seconds in a "day" of the expiry settings. `RETAIL_DAY_SECONDS` shortens
/// it for tests.
pub fn day_secs() -> i64 {
    static DAY: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *DAY.get_or_init(|| {
        std::env::var("RETAIL_DAY_SECONDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|v| *v > 0)
            .unwrap_or(86_400)
    })
}

fn expiry(days: Option<u32>, exempt: bool, now: i64) -> Option<i64> {
    days.filter(|_| !exempt)
        .map(|d| now.saturating_add(i64::from(d) * day_secs()))
}

/// Checks a database file, for restoring a backup
pub fn check(bytes: &[u8]) -> Result<()> {
    let data: Data =
        serde_json::from_slice(bytes).context("the server data in the backup is damaged")?;
    let cidr = data.mesh_cidr();
    mesh::validate(cidr).map_err(anyhow::Error::msg)?;
    if data.nodes.iter().any(|n| !mesh::is_device_ip(cidr, n.ip)) {
        anyhow::bail!("the backup contains a device address outside its usable VPN address range");
    }
    Ok(())
}

fn hash_secret(secret: &str) -> String {
    Sha256::digest(secret.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn random_secret() -> String {
    let mut b = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut b);
    URL_SAFE_NO_PAD.encode(b)
}

impl Store {
    fn audit(&self, e: retail_proto::api::AuditEntry) {
        self.audit.record(&e);
    }

    fn audit_repeat(&mut self, of: Option<i64>, mut e: retail_proto::api::AuditEntry) {
        let day = e.t / 86_400;
        if std::mem::replace(&mut self.repeats_day, day) != day {
            self.repeats.clear();
        }
        let n = self.repeats.entry(of).or_default();
        *n = n.saturating_add(1);
        if *n > REPEATS_A_DAY {
            return;
        }
        if *n == REPEATS_A_DAY {
            let more = "more of these today are not listed";
            e.detail = Some(e.detail.map_or(more.into(), |d| format!("{d}; {more}")));
        }
        self.audit(e);
    }

    fn node_name(&self, id: i64) -> Option<String> {
        self.data
            .nodes
            .iter()
            .find(|n| n.id == id)
            .map(|n| n.hostname.clone())
    }

    fn next_id(&mut self) -> i64 {
        self.data.next_id += 1;
        self.data.next_id
    }

    /// Takes devices out. Every other one is to confirm that it heard, but for
    /// those that know of none: plain WireGuard apps, which reach only the
    /// hosting device, and devices that never connected.
    fn remove_nodes(&mut self, gone: &[i64]) {
        self.data.nodes.retain(|n| !gone.contains(&n.id));
        for g in &mut self.data.groups {
            g.reach.nodes.retain(|n| !gone.contains(n));
        }
        if self.data.helper_device.is_some_and(|h| gone.contains(&h)) {
            self.data.helper_device = None;
        }
        let removal = self.next_id();
        for n in &mut self.data.nodes {
            if n.via.is_none() && n.last_seen.is_some() {
                n.untold = Some(removal);
            }
        }
    }

    /// Owner-only on Unix. On Windows the daemon restricts the directory instead.
    fn save(&self) -> Result<()> {
        self.save_data(&self.data)
    }

    /// Without holding up what else runs on this thread, which on a hosting
    /// device may be the tunnel, while the disk takes its time
    fn save_data(&self, data: &Data) -> Result<()> {
        use tokio::runtime::{Handle, RuntimeFlavor};
        match Handle::try_current().map(|h| h.runtime_flavor()) {
            Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(|| self.write(data)),
            _ => self.write(data),
        }
    }

    fn write(&self, data: &Data) -> Result<()> {
        use std::io::Write;
        let tmp = self.path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(data)?;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&tmp)
            .with_context(|| format!("writing {}", tmp.display()))?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, &self.path)
            .with_context(|| format!("replacing {}", self.path.display()))?;
        Ok(())
    }
}

impl Db {
    pub async fn open(path: &Path) -> Result<Self> {
        let data = match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Data::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let mut data: Data = data;
        data.add_groups();
        mesh::validate(data.mesh_cidr()).map_err(anyhow::Error::msg)?;
        // Labels for nodes from before they were stored, oldest first
        data.nodes.sort_by_key(|n| n.id);
        for i in 0..data.nodes.len() {
            if data.nodes[i].label.is_empty() {
                let base = data.nodes[i].hostname.clone();
                data.nodes[i].label = unique_label(&data.nodes, &base, data.nodes[i].id);
            }
        }
        data.next_id = data.next_id.max(
            data.nodes
                .iter()
                .map(|n| n.id)
                .chain(data.keys.iter().map(|k| k.id))
                .max()
                .unwrap_or(0),
        );
        Ok(Db {
            inner: Arc::new(Mutex::new(Store {
                path: path.to_path_buf(),
                data,
                started_at: now_unix(),
                // retail.json -> retail.audit.log (AUDIT_FILE)
                audit: AuditLog::new(path.with_extension("audit.log")),
                repeats: Default::default(),
                repeats_day: 0,
                challenge: crate::proof::Challenge::new(),
            })),
        })
    }

    /// Adds a line to the audit log
    pub fn record(&self, e: retail_proto::api::AuditEntry) {
        self.inner.lock().unwrap().audit(e);
    }

    pub fn mesh_cidr(&self) -> Ipv4Net {
        self.inner.lock().unwrap().data.mesh_cidr()
    }

    /// Atomically replace the pool and every assigned address. Membership,
    /// device keys, DNS labels and invites survive the change.
    pub fn set_mesh_cidr(&self, cidr: Ipv4Net) -> Result<bool> {
        mesh::validate(cidr).map_err(anyhow::Error::msg)?;
        let mut s = self.inner.lock().unwrap();
        if s.data.mesh_cidr() == cidr {
            return Ok(false);
        }
        if let Some(route) = s
            .data
            .nodes
            .iter()
            .flat_map(|n| &n.routes)
            .find(|r| r.overlaps(&cidr))
        {
            anyhow::bail!("{cidr} overlaps the approved route {route}");
        }
        let (first, last) = mesh::host_range(cidr);
        let dns = u32::from(mesh::dns_ip(cidr));
        let mut next = s.data.clone();
        next.mesh_cidr = (cidr != DEFAULT_CIDR).then_some(cidr);
        next.last_ip = (next.last_ip).filter(|ip| mesh::is_device_ip(cidr, *ip));
        next.nodes.sort_by_key(|n| n.id);
        let kept: HashSet<_> = next
            .nodes
            .iter()
            .filter(|n| mesh::is_device_ip(cidr, n.ip))
            .map(|n| u32::from(n.ip))
            .collect();
        let mut ips = (first..=last).filter(|ip| *ip != dns && !kept.contains(ip));
        for n in &mut next.nodes {
            if !kept.contains(&u32::from(n.ip)) {
                n.ip = Ipv4Addr::from(
                    ips.next()
                        .context("the VPN address range is too small for the existing devices")?,
                );
            }
        }
        let old = s.data.mesh_cidr();
        s.save_data(&next)?;
        s.data = next;
        s.audit(retail_proto::api::AuditEntry {
            detail: Some(format!("{old} -> {cidr}")),
            ..audit::entry("mesh_range_changed")
        });
        Ok(true)
    }

    /// Only the hash of the returned key is stored
    /// `groups`: what whoever joins with it goes in, at least one
    pub async fn create_preauth(
        &self,
        reusable: bool,
        ttl: Duration,
        groups: &[i64],
    ) -> Result<String> {
        self.create_key(reusable, ttl, false, groups)
    }

    /// For the hosting device itself, which never expires
    pub async fn create_host_key(&self, ttl: Duration) -> Result<String> {
        self.create_key(false, ttl, true, &[group::MINE])
    }

    fn create_key(
        &self,
        reusable: bool,
        ttl: Duration,
        host: bool,
        groups: &[i64],
    ) -> Result<String> {
        let key = format!("{AUTH_KEY_PREFIX}{}", random_secret());
        let now = now_unix();
        let mut s = self.inner.lock().unwrap();
        let groups = s.data.check_entry(groups)?;
        let into = s.data.group_names(&groups);
        // Prune expired keys, except used single-use ones within a week of expiry
        s.data.keys.retain(|k| {
            k.expires_at > now || (k.used && !k.reusable && k.expires_at > now - 7 * 86400)
        });
        let id = s.next_id();
        s.data.keys.push(KeyRec {
            id,
            key_hash: hash_secret(&key),
            reusable,
            used: false,
            expires_at: now + ttl.as_secs() as i64,
            created_at: now,
            name: None,
            secret: None,
            uses: 0,
            host,
            groups,
        });
        s.save()?;
        let kind = match (host, reusable) {
            (true, _) => "for this device",
            (false, true) => "multi-device",
            (false, false) => "one-time",
        };
        s.audit(retail_proto::api::AuditEntry {
            invite: Some(id),
            detail: Some(format!(
                "{kind}, valid {} h, for {into}",
                ttl.as_secs() / 3600
            )),
            ..audit::entry("invite_created")
        });
        Ok(key)
    }

    /// Creates the named invite, or gives it a new code, which voids the old
    /// one in the same write. Devices that already joined are unaffected.
    /// Without `groups` it keeps those it has.
    pub async fn set_named(
        &self,
        name: &str,
        ttl: Option<Duration>,
        groups: &[i64],
    ) -> Result<(i64, String)> {
        let key = format!("{AUTH_KEY_PREFIX}{}", random_secret());
        let now = now_unix();
        let mut s = self.inner.lock().unwrap();
        let (mut old, mut uses, mut had) = (Vec::new(), 0, Vec::new());
        for k in &s.data.keys {
            if k.name.as_deref() == Some(name) {
                old.push(k.id);
                uses += k.uses;
                had.clone_from(&k.groups);
            }
        }
        let groups = s
            .data
            .check_entry(if groups.is_empty() { &had } else { groups })?;
        let into = s.data.group_names(&groups);
        s.data.keys.retain(|k| !old.contains(&k.id));
        let id = s.next_id();
        // Who joined with an old code still belongs to the invite
        for n in &mut s.data.nodes {
            if n.invite_id.is_some_and(|i| old.contains(&i)) {
                n.invite_id = Some(id);
            }
        }
        s.data.keys.push(KeyRec {
            id,
            key_hash: hash_secret(&key),
            reusable: true,
            used: false,
            expires_at: ttl.map_or(NEVER, |t| now.saturating_add(t.as_secs() as i64)),
            created_at: now,
            name: Some(name.to_string()),
            secret: Some(key.clone()),
            uses,
            host: false,
            groups,
        });
        s.save()?;
        s.audit(retail_proto::api::AuditEntry {
            invite: Some(id),
            detail: Some(format!(
                "named {name:?}, for {into}, a new code voids the old one"
            )),
            ..audit::entry("invite_created")
        });
        Ok((id, key))
    }

    /// The live code of a named invite
    pub async fn named_secret(&self, id: i64) -> Result<Option<String>> {
        let now = now_unix();
        let s = self.inner.lock().unwrap();
        Ok(s.data
            .keys
            .iter()
            .find(|k| k.id == id && k.expires_at > now)
            .and_then(|k| k.secret.clone()))
    }

    /// What a device proves its key against
    pub fn challenge(&self) -> Key {
        self.inner.lock().unwrap().challenge.public()
    }

    pub async fn register(&self, req: &RegisterRequest) -> Result<RegisterResponse, RegisterError> {
        let now = now_unix();
        let mut s = self.inner.lock().unwrap();
        let cidr = s.data.mesh_cidr();
        if cidr != DEFAULT_CIDR && !req.configurable_mesh {
            return Err(RegisterError::ClientUpgradeRequired);
        }
        let key_hash = hash_secret(req.auth_key.trim());
        let invite = (s.data.keys.iter())
            .find(|k| k.key_hash == key_hash && k.expires_at > now && (k.reusable || !k.used))
            .map(|k| (k.id, k.host));
        let Some((invite, by_host)) = invite else {
            let e = retail_proto::api::AuditEntry {
                name: Some(sanitize_hostname(&req.hostname)),
                detail: Some("unknown, expired or used invite".into()),
                ..audit::entry("join_refused")
            };
            s.audit_repeat(None, e);
            return Err(RegisterError::InvalidAuthKey);
        };
        // A key everyone can read in their netmap is no proof: re-registering
        // a node needs its current token too, checked before the invite counts.
        // The private key will do as well: the token here may be older than
        // the device's, from a backup. Never for a plain WireGuard device,
        // which has no business here.
        let proven = |n: &NodeRec| {
            let has = |p: &str| s.challenge.verify(&n.node_key, &req.auth_key, p);
            n.via.is_none() && req.key_proof.as_deref().is_some_and(has)
        };
        if let Some(n) = s.data.nodes.iter().find(|n| n.node_key == req.node_key)
            && req.token.as_deref().map(hash_secret).as_deref() != Some(n.token_hash.as_str())
            && !proven(n)
        {
            let e = retail_proto::api::AuditEntry {
                node: Some(n.id),
                name: Some(n.hostname.clone()),
                detail: Some("its key came without its token".into()),
                ..audit::entry("join_refused")
            };
            s.audit_repeat(None, e);
            return Err(RegisterError::KeyInUse);
        }
        let existing = s.data.nodes.iter().position(|n| n.node_key == req.node_key);
        let joined = |n: &&NodeRec| n.invite_id == Some(invite);
        let invite_full = s.data.nodes.iter().filter(joined).count() >= MAX_PER_INVITE;
        let ip = match existing {
            Some(i) => s.data.nodes[i].ip,
            None => {
                // The hosting device's own invite always works: it could not
                // manage its network from outside it
                let full = if by_host {
                    None
                } else if s.data.nodes.len() >= MAX_NODES {
                    Some((RegisterError::NetworkFull, "the network is full"))
                } else if invite_full {
                    Some((
                        RegisterError::InviteFull,
                        "too many devices with this invite",
                    ))
                } else {
                    None
                };
                if let Some((error, why)) = full {
                    let e = retail_proto::api::AuditEntry {
                        name: Some(sanitize_hostname(&req.hostname)),
                        invite: Some(invite),
                        detail: Some(why.into()),
                        ..audit::entry("join_refused")
                    };
                    s.audit_repeat(None, e);
                    return Err(error);
                }
                allocate_ip(&mut s.data)?
            }
        };
        let key = s
            .data
            .keys
            .iter_mut()
            .find(|k| k.key_hash == key_hash)
            .ok_or(RegisterError::InvalidAuthKey)?;
        key.used = true;
        key.uses += 1;
        let (key_id, host_key) = (key.id, key.host);
        let groups = key.groups.clone();
        let policy = s.data.key_expiry_days;

        let token = random_secret();
        let token_hash = hash_secret(&token);
        let hostname = sanitize_hostname(&req.hostname);
        let os = sanitize_os(&req.os);
        let node_id = match existing {
            Some(i) => {
                let id = s.data.nodes[i].id;
                // A new name gets a free label; it never takes one in use
                let label = if s.data.nodes[i].hostname == hostname {
                    s.data.nodes[i].label.clone()
                } else {
                    unique_label(&s.data.nodes, &hostname, id)
                };
                let n = &mut s.data.nodes[i];
                n.token_hash = token_hash;
                n.hostname = hostname;
                n.os = os;
                n.label = label;
                n.no_expiry |= host_key;
                // Joining again with an invite renews the key
                n.expires_at = expiry(policy, n.exempt(), now);
                // It may come back with any invite, but not make room in its
                // own for one more device by that
                if by_host || !invite_full {
                    n.invite_id = Some(key_id);
                }
                // Its groups stay: the administrator decides about a device
                // that is here already, not whichever invite it still has
                n.id
            }
            None => {
                let id = s.next_id();
                let label = unique_label(&s.data.nodes, &hostname, id);
                s.data.nodes.push(NodeRec {
                    id,
                    node_key: req.node_key,
                    token_hash,
                    hostname,
                    label,
                    os,
                    ip,
                    created_at: now,
                    endpoints: Vec::new(),
                    last_seen: None,
                    tags: Vec::new(),
                    groups,
                    expires_at: expiry(policy, host_key, now),
                    no_expiry: host_key,
                    helper_exempt: false,
                    invite_id: Some(key_id),
                    routes: Vec::new(),
                    lan: Vec::new(),
                    via: None,
                    untold: None,
                });
                id
            }
        };
        s.save().map_err(RegisterError::Internal)?;
        let e = retail_proto::api::AuditEntry {
            node: Some(node_id),
            name: s.node_name(node_id),
            invite: Some(key_id),
            detail: Some(sanitize_os(&req.os)).filter(|o| !o.is_empty()),
            ..audit::entry(if existing.is_some() {
                "device_rejoined"
            } else {
                "device_joined"
            })
        };
        match existing {
            Some(_) => s.audit_repeat(Some(node_id), e),
            None => s.audit(e),
        }
        Ok(RegisterResponse {
            node_id,
            ip,
            prefix_len: cidr.prefix_len(),
            token,
        })
    }

    /// Adds a device that runs a plain WireGuard app with this key, or with
    /// `id` gives that one the new key. It never talks to this server: `via`,
    /// the hosting device, passes its traffic on. A new one goes in `groups`.
    pub fn set_wireguard(
        &self,
        id: Option<i64>,
        name: &str,
        node_key: Key,
        via: Key,
        groups: &[i64],
    ) -> Result<NodeRow> {
        let now = now_unix();
        let mut s = self.inner.lock().unwrap();
        if !s
            .data
            .nodes
            .iter()
            .any(|n| n.node_key == via && n.via.is_none())
        {
            anyhow::bail!("this device must be connected to its own network first");
        }
        let policy = s.data.key_expiry_days;
        let (id, event) = match id {
            Some(id) => {
                let n = s
                    .data
                    .nodes
                    .iter_mut()
                    .find(|n| n.id == id && n.via.is_some())
                    .context("no such WireGuard device")?;
                n.node_key = node_key;
                n.via = Some(via);
                n.expires_at = expiry(policy, n.exempt(), now);
                (id, "device_rejoined")
            }
            None => {
                let groups = s.data.check_entry(groups)?;
                if !name.contains(|c: char| c.is_ascii_alphanumeric()) {
                    anyhow::bail!("the name needs English letters or digits, such as my-iphone");
                }
                if s.data.nodes.len() >= MAX_NODES {
                    anyhow::bail!("a network has at most {MAX_NODES} devices; remove one first");
                }
                if s.data.nodes.iter().filter(|n| n.via.is_some()).count() >= MAX_WIREGUARD {
                    anyhow::bail!("a network has at most {MAX_WIREGUARD} WireGuard devices");
                }
                let ip = allocate_ip(&mut s.data).map_err(|e| match e {
                    RegisterError::Internal(e) => e,
                    _ => anyhow::anyhow!("no free address is left in the network"),
                })?;
                let id = s.next_id();
                let hostname = sanitize_hostname(name);
                let label = unique_label(&s.data.nodes, &hostname, id);
                s.data.nodes.push(NodeRec {
                    id,
                    node_key,
                    // Of a secret nobody has, so it cannot sign in here
                    token_hash: hash_secret(&random_secret()),
                    hostname,
                    label,
                    os: "wireguard".into(),
                    ip,
                    created_at: now,
                    endpoints: Vec::new(),
                    last_seen: None,
                    tags: Vec::new(),
                    groups,
                    expires_at: expiry(policy, false, now),
                    no_expiry: false,
                    helper_exempt: false,
                    invite_id: None,
                    routes: Vec::new(),
                    lan: Vec::new(),
                    via: Some(via),
                    untold: None,
                });
                (id, "device_joined")
            }
        };
        s.save()?;
        s.audit(retail_proto::api::AuditEntry {
            node: Some(id),
            name: s.node_name(id),
            detail: Some("wireguard".into()),
            ..audit::entry(event)
        });
        drop(s);
        self.all_nodes_with_mesh()
            .1
            .into_iter()
            .find(|n| n.id == id)
            .context("the device was removed meanwhile")
    }

    pub async fn list_preauth(&self) -> Result<Vec<PreauthRow>> {
        let s = self.inner.lock().unwrap();
        let mut rows: Vec<PreauthRow> = s
            .data
            .keys
            .iter()
            .map(|k| PreauthRow {
                id: k.id,
                reusable: k.reusable,
                used: k.used,
                expires_at: k.expires_at,
                created_at: k.created_at,
                name: k.name.clone(),
                uses: k.uses,
                groups: k.groups.clone(),
            })
            .collect();
        rows.sort_by_key(|r| std::cmp::Reverse(r.id));
        Ok(rows)
    }

    pub async fn delete_preauth(&self, id: i64) -> Result<bool> {
        let mut s = self.inner.lock().unwrap();
        let before = s.data.keys.len();
        s.data.keys.retain(|k| k.id != id);
        let deleted = s.data.keys.len() != before;
        if deleted {
            s.save()?;
            s.audit(retail_proto::api::AuditEntry {
                invite: Some(id),
                ..audit::entry("invite_revoked")
            });
        }
        Ok(deleted)
    }

    pub async fn node_id_by_token(&self, token: &str) -> Result<Option<i64>> {
        Ok(self.node_of(token))
    }

    /// The device a token belongs to
    pub fn node_of(&self, token: &str) -> Option<i64> {
        let hash = hash_secret(token);
        let s = self.inner.lock().unwrap();
        let mut nodes = s.data.nodes.iter();
        nodes.find(|n| n.token_hash == hash).map(|n| n.id)
    }

    pub async fn all_nodes(&self) -> Result<Vec<NodeRow>> {
        Ok(self.all_nodes_with_mesh().1)
    }

    /// The network's range, and each device's number and address
    pub fn addresses(&self) -> (Ipv4Net, Vec<(i64, Ipv4Addr)>) {
        let data = &self.inner.lock().unwrap().data;
        let of = data.nodes.iter().map(|n| (n.id, n.ip));
        (data.mesh_cidr(), of.collect())
    }

    pub fn all_nodes_with_mesh(&self) -> (Ipv4Net, Vec<NodeRow>) {
        let s = self.inner.lock().unwrap();
        let mut rows: Vec<NodeRow> = s
            .data
            .nodes
            .iter()
            .map(|n| NodeRow {
                id: n.id,
                node_key: n.node_key,
                hostname: n.hostname.clone(),
                os: n.os.clone(),
                ip: n.ip,
                endpoints: n.endpoints.clone(),
                last_seen: n.last_seen,
                tags: n.tags.clone(),
                groups: n.groups.clone(),
                dns_name: format!("{}.{}", n.label, retail_proto::MAGIC_DNS_DOMAIN),
                expires_at: n.expires_at,
                invite_id: n
                    .invite_id
                    .filter(|id| s.data.keys.iter().any(|k| k.id == *id)),
                approved_routes: n.routes.clone(),
                lan: n.lan.clone(),
                via: n.via,
                untold: n.untold.is_some(),
            })
            .collect();
        rows.sort_by_key(|r| r.id);
        (s.data.mesh_cidr(), rows)
    }

    /// Returns whether the stored endpoints changed
    pub async fn set_endpoints(&self, id: i64, endpoints: &[SocketAddr]) -> Result<bool> {
        let mut s = self.inner.lock().unwrap();
        let Some(n) = s.data.nodes.iter_mut().find(|n| n.id == id) else {
            return Ok(false);
        };
        n.last_seen = Some(now_unix());
        if n.endpoints == endpoints {
            return Ok(false);
        }
        n.endpoints = endpoints.to_vec();
        Ok(true)
    }

    pub async fn touch(&self, id: i64) -> Result<()> {
        let mut s = self.inner.lock().unwrap();
        if let Some(n) = s.data.nodes.iter_mut().find(|n| n.id == id) {
            n.last_seen = Some(now_unix());
        }
        Ok(())
    }

    /// The whole database as saved, last-seen times included
    pub fn snapshot(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec_pretty(&self.inner.lock().unwrap().data)?)
    }

    /// Saves last-seen times now and then, so a crash loses little
    pub fn save(&self) -> Result<()> {
        self.inner.lock().unwrap().save()
    }

    pub fn expiry_settings(&self) -> (Option<u32>, Option<u32>) {
        let s = self.inner.lock().unwrap();
        (s.data.key_expiry_days, s.data.remove_inactive_days)
    }

    /// A new key lifetime starts now for every device it applies to, so
    /// turning it on never cuts off devices that joined long ago
    pub fn set_expiry_settings(
        &self,
        key_days: Option<u32>,
        inactive_days: Option<u32>,
    ) -> Result<()> {
        let check = |d: Option<u32>| d.is_none_or(|d| (1..=3650).contains(&d));
        if !check(key_days) || !check(inactive_days) {
            anyhow::bail!("days are 1 to 3650");
        }
        let now = now_unix();
        let mut s = self.inner.lock().unwrap();
        if s.data.key_expiry_days != key_days {
            s.data.key_expiry_days = key_days;
            // Keys that expired stay expired until renewed: a new setting
            // must not bring back a device that was cut off
            for n in s
                .data
                .nodes
                .iter_mut()
                .filter(|n| n.expires_at.is_none_or(|t| t > now))
            {
                n.expires_at = expiry(key_days, n.exempt(), now);
            }
        }
        s.data.remove_inactive_days = inactive_days;
        s.save()?;
        let days = |d: Option<u32>| d.map_or("never".to_string(), |d| format!("{d} days"));
        s.audit(retail_proto::api::AuditEntry {
            detail: Some(format!(
                "keys expire: {}, inactive devices removed: {}",
                days(key_days),
                days(inactive_days)
            )),
            ..audit::entry("expiry_changed")
        });
        Ok(())
    }

    /// A new key lifetime from now, or none at all with `never`. `false` if
    /// there is no such device.
    pub fn renew(&self, id: i64, never: bool) -> Result<bool> {
        let now = now_unix();
        let mut s = self.inner.lock().unwrap();
        let policy = s.data.key_expiry_days;
        let Some(n) = s.data.nodes.iter_mut().find(|n| n.id == id) else {
            return Ok(false);
        };
        n.no_expiry = never;
        n.expires_at = expiry(policy, n.exempt(), now);
        s.save()?;
        s.audit(retail_proto::api::AuditEntry {
            node: Some(id),
            name: s.node_name(id),
            detail: never.then(|| "never expires".to_string()),
            ..audit::entry("key_renewed")
        });
        Ok(true)
    }

    /// Exempts a device from key expiry, changing nothing else
    /// Only while id still names the device with key: an id kept from an
    /// earlier database may belong to someone else now
    pub fn is_node(&self, id: i64, key: &Key) -> bool {
        let s = self.inner.lock().unwrap();
        (s.data.nodes.iter()).any(|n| n.id == id && n.node_key == *key)
    }

    pub fn keep_forever(&self, id: i64, key: &Key) -> Result<()> {
        let mut s = self.inner.lock().unwrap();
        if let Some(n) = s
            .data
            .nodes
            .iter_mut()
            .find(|n| n.id == id && n.node_key == *key)
            && !n.no_expiry
        {
            n.no_expiry = true;
            n.expires_at = None;
            s.save()?;
        }
        Ok(())
    }

    /// The networks a device may route. `false` if there is no such device.
    /// Returns whether it changed
    pub fn set_lan(&self, id: i64, lan: &[retail_proto::api::LanPort]) -> Result<bool> {
        let mut lan: Vec<_> = lan
            .iter()
            .copied()
            .filter(retail_proto::api::LanPort::valid)
            .take(retail_proto::api::LanPort::MAX)
            .collect();
        lan.sort_by_key(|p| (p.addr, p.mac));
        let mut s = self.inner.lock().unwrap();
        let Some(n) = s.data.nodes.iter_mut().find(|n| n.id == id) else {
            return Ok(false);
        };
        if n.lan == lan {
            return Ok(false);
        }
        n.lan = lan;
        s.save()?;
        Ok(true)
    }

    pub fn set_routes(&self, id: i64, routes: &[Ipv4Net]) -> Result<bool> {
        let mut s = self.inner.lock().unwrap();
        for r in routes {
            r.check_route_for(s.data.mesh_cidr())
                .map_err(anyhow::Error::msg)?;
        }
        if routes.len() > retail_proto::route::MAX_ROUTES {
            anyhow::bail!("at most {} networks", retail_proto::route::MAX_ROUTES);
        }
        let mut routes = routes.to_vec();
        routes.sort();
        routes.dedup();
        let Some(n) = s.data.nodes.iter_mut().find(|n| n.id == id) else {
            return Ok(false);
        };
        let detail = if routes.is_empty() {
            "none".to_string()
        } else {
            routes
                .iter()
                .map(|r| r.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        n.routes = routes;
        s.save()?;
        s.audit(retail_proto::api::AuditEntry {
            node: Some(id),
            name: s.node_name(id),
            detail: Some(detail),
            ..audit::entry("routes_approved")
        });
        Ok(true)
    }

    /// Removes devices not seen within the configured time, except those
    /// online now, never seen and exempt from expiry (the hosting device).
    /// Returns the ids removed.
    pub fn remove_inactive(&self, online: &dyn Fn(i64) -> bool) -> Result<Vec<i64>> {
        let now = now_unix();
        let mut s = self.inner.lock().unwrap();
        let Some(days) = s.data.remove_inactive_days else {
            return Ok(Vec::new());
        };
        let cutoff = now - i64::from(days) * day_secs();
        let started = s.started_at;
        let stale: Vec<i64> = s
            .data
            .nodes
            .iter()
            .filter(|n| {
                !n.exempt() && !online(n.id) && n.last_seen.is_some_and(|t| t.max(started) < cutoff)
            })
            .map(|n| n.id)
            .collect();
        if !stale.is_empty() {
            let names: Vec<_> = stale.iter().map(|id| (*id, s.node_name(*id))).collect();
            s.remove_nodes(&stale);
            s.save()?;
            for (id, name) in names {
                s.audit(retail_proto::api::AuditEntry {
                    node: Some(id),
                    name,
                    detail: Some(format!("not seen for {days} days")),
                    ..audit::entry("device_removed")
                });
            }
        }
        Ok(stale)
    }

    /// Persists last-seen times, which are not saved as they change
    pub async fn close(&self) {
        let s = self.inner.lock().unwrap();
        if let Err(e) = s.save() {
            tracing::warn!("saving the server state: {e:#}");
        }
    }

    pub fn acl(&self) -> Option<retail_proto::acl::AclPolicy> {
        self.inner.lock().unwrap().data.acl.clone()
    }

    /// What decides who reaches whom: groups, and the rules that narrow them
    pub fn access(&self) -> (Vec<Group>, Option<retail_proto::acl::AclPolicy>) {
        let s = self.inner.lock().unwrap();
        (s.data.groups.clone(), s.data.acl.clone())
    }

    /// Changes a group, or makes one when its id is 0. Returns its id. The
    /// administrator's own devices always reach everything.
    pub fn set_group(&self, mut g: Group) -> Result<i64> {
        let mut s = self.inner.lock().unwrap();
        if g.id == group::MINE {
            anyhow::bail!("your own devices can always do everything");
        }
        g.name = g.name.trim().to_string();
        if g.id == group::GUESTS {
            g.name.clear();
        } else {
            group::check_name(&g.name).map_err(anyhow::Error::msg)?;
            let taken = |o: &Group| o.id != g.id && o.name.to_lowercase() == g.name.to_lowercase();
            if s.data.groups.iter().any(taken) {
                anyhow::bail!("there is a group named {:?} already", g.name);
            }
        }
        let new = g.id == 0;
        if new && s.data.groups.len() >= group::MAX_GROUPS {
            anyhow::bail!("a network has at most {} groups", group::MAX_GROUPS);
        }
        if !new && !s.data.groups.iter().any(|o| o.id == g.id) {
            anyhow::bail!("there is no group {}", g.id);
        }
        // Of its own members too, which a new one can only say once it exists
        g.reach.groups = s.data.check_groups(&g.reach.groups)?;
        g.reach.nodes.sort_unstable();
        g.reach.nodes.dedup();
        if let Some(id) = (g.reach.nodes.iter()).find(|id| s.node_name(**id).is_none()) {
            anyhow::bail!("there is no device {id}");
        }
        if g.reach.all {
            g.reach.groups.clear();
            g.reach.nodes.clear();
        }
        while new && Group::defaults().iter().any(|d| d.id >= g.id) {
            g.id = s.next_id();
        }
        let id = g.id;
        // A program that does not know a permission turns it off, so what
        // changed is kept in the log
        let old = s.data.groups.iter().find(|o| o.id == id).cloned();
        let old = old.unwrap_or_default();
        let turned: Vec<_> = [
            ("files", old.files, g.files),
            ("ssh", old.ssh, g.ssh),
            ("exit node", old.exit_node, g.exit_node),
        ]
        .into_iter()
        .filter(|(_, was, is)| was != is)
        .map(|(what, _, is)| format!("{what} {}", if is { "on" } else { "off" }))
        .collect();
        match s.data.groups.iter_mut().find(|o| o.id == id) {
            Some(old) => *old = g,
            None => s.data.groups.push(g),
        }
        s.save()?;
        let mut detail = s.data.group_names(&[id]);
        if !turned.is_empty() {
            detail = format!("{detail}: {}", turned.join(", "));
        }
        s.audit(retail_proto::api::AuditEntry {
            detail: Some(detail),
            ..audit::entry(if new {
                "group_created"
            } else {
                "group_changed"
            })
        });
        Ok(id)
    }

    /// Devices in it lose what it allowed. `false` if there is no such group.
    pub fn delete_group(&self, id: i64) -> Result<bool> {
        let mut s = self.inner.lock().unwrap();
        let Some(g) = s.data.groups.iter().find(|g| g.id == id) else {
            return Ok(false);
        };
        if g.built_in() {
            anyhow::bail!("this group always exists");
        }
        let now = now_unix();
        let left_without =
            |k: &KeyRec| k.groups == [id] && k.expires_at > now && (k.reusable || !k.used);
        if s.data.keys.iter().any(left_without) {
            anyhow::bail!("an invite adds devices to this group only: expire or change it first");
        }
        let name = s.data.group_names(&[id]);
        s.data.groups.retain(|g| g.id != id);
        for g in &mut s.data.groups {
            g.reach.groups.retain(|x| *x != id);
        }
        for n in &mut s.data.nodes {
            n.groups.retain(|x| *x != id);
        }
        for k in &mut s.data.keys {
            k.groups.retain(|x| *x != id);
        }
        s.save()?;
        s.audit(retail_proto::api::AuditEntry {
            detail: Some(name),
            ..audit::entry("group_removed")
        });
        Ok(true)
    }

    /// The groups a device is in, none to let it do nothing but answer.
    /// `false` if there is no such device.
    pub fn set_node_groups(&self, id: i64, groups: &[i64]) -> Result<bool> {
        let mut s = self.inner.lock().unwrap();
        let groups = s.data.check_groups(groups)?;
        let detail = s.data.group_names(&groups);
        let Some(n) = s.data.nodes.iter_mut().find(|n| n.id == id) else {
            return Ok(false);
        };
        n.groups = groups;
        s.save()?;
        s.audit(retail_proto::api::AuditEntry {
            node: Some(id),
            name: s.node_name(id),
            detail: Some(detail),
            ..audit::entry("groups_changed")
        });
        Ok(true)
    }

    /// The groups an invite adds devices to from now on. `false` if there is
    /// no such invite.
    pub fn set_invite_groups(&self, id: i64, groups: &[i64]) -> Result<bool> {
        let mut s = self.inner.lock().unwrap();
        let groups = s.data.check_entry(groups)?;
        let detail = s.data.group_names(&groups);
        let Some(k) = s.data.keys.iter_mut().find(|k| k.id == id) else {
            return Ok(false);
        };
        k.groups = groups;
        s.save()?;
        s.audit(retail_proto::api::AuditEntry {
            invite: Some(id),
            detail: Some(detail),
            ..audit::entry("groups_changed")
        });
        Ok(true)
    }

    pub fn set_acl(&self, acl: Option<retail_proto::acl::AclPolicy>) -> Result<()> {
        if let Some(a) = &acl {
            a.check().map_err(anyhow::Error::msg)?;
        }
        let mut s = self.inner.lock().unwrap();
        let detail = match &acl {
            None => "none: groups alone decide".to_string(),
            Some(a) => format!("{} rules", a.rules.len()),
        };
        s.data.acl = acl;
        s.save()?;
        s.audit(retail_proto::api::AuditEntry {
            detail: Some(detail),
            ..audit::entry("acl_changed")
        });
        Ok(())
    }

    /// `false` if there is no such device
    pub fn set_tags(&self, id: i64, tags: &[String]) -> Result<bool> {
        let mut tags: Vec<String> = tags
            .iter()
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        for t in &tags {
            retail_proto::acl::check_tag(t).map_err(anyhow::Error::msg)?;
        }
        tags.sort();
        tags.dedup();
        let mut s = self.inner.lock().unwrap();
        let Some(n) = s.data.nodes.iter_mut().find(|n| n.id == id) else {
            return Ok(false);
        };
        let detail = tags.join(", ");
        n.tags = tags;
        s.save()?;
        s.audit(retail_proto::api::AuditEntry {
            node: Some(id),
            name: s.node_name(id),
            detail: Some(if detail.is_empty() {
                "none".into()
            } else {
                detail
            }),
            ..audit::entry("tags_changed")
        });
        Ok(true)
    }

    pub fn helper_device(&self) -> Option<i64> {
        self.inner.lock().unwrap().data.helper_device
    }

    /// The helper device never expires: losing it would cut off the server.
    /// The exemption ends with the role, when the previous helper gets a new
    /// key lifetime from now (unless it is exempt for another reason).
    pub fn set_helper_device(&self, id: Option<i64>) -> Result<()> {
        let now = now_unix();
        let mut s = self.inner.lock().unwrap();
        if let Some(id) = id
            && !s.data.nodes.iter().any(|n| n.id == id && n.via.is_none())
        {
            anyhow::bail!("there is no device {id} that can be the helper");
        }
        let policy = s.data.key_expiry_days;
        for n in s.data.nodes.iter_mut() {
            let helper = Some(n.id) == id;
            if n.helper_exempt && !helper {
                n.helper_exempt = false;
                n.expires_at = expiry(policy, n.exempt(), now);
            } else if helper {
                n.helper_exempt = true;
                n.expires_at = None;
            }
        }
        s.data.helper_device = id;
        s.save()?;
        s.audit(retail_proto::api::AuditEntry {
            node: id,
            name: id.and_then(|id| s.node_name(id)),
            detail: id.is_none().then(|| "none".to_string()),
            ..audit::entry("helper_device_changed")
        });
        Ok(())
    }

    /// With `revoke_invite`, the invite it joined with goes too
    pub async fn delete_node(&self, id: i64, revoke_invite: bool) -> Result<bool> {
        let mut s = self.inner.lock().unwrap();
        let invite = s
            .data
            .nodes
            .iter()
            .find(|n| n.id == id)
            .and_then(|n| n.invite_id);
        if revoke_invite && let Some(k) = invite {
            s.data.keys.retain(|x| x.id != k);
        }
        let name = s.node_name(id);
        let deleted = s.data.nodes.iter().any(|n| n.id == id);
        if deleted {
            s.remove_nodes(&[id]);
            s.save()?;
            s.audit(retail_proto::api::AuditEntry {
                node: Some(id),
                name,
                invite: invite.filter(|_| revoke_invite),
                detail: (revoke_invite && invite.is_some())
                    .then(|| "its invite revoked too".to_string()),
                ..audit::entry("device_removed")
            });
        }
        Ok(deleted)
    }

    /// Revokes an invite and removes the devices that joined with it, but for
    /// those in `keep`, in one write. Returns the ids removed, `None` if there
    /// is no such invite.
    pub fn remove_invited(&self, invite: i64, keep: &[i64]) -> Result<Option<Vec<i64>>> {
        let mut s = self.inner.lock().unwrap();
        if !s.data.keys.iter().any(|k| k.id == invite) {
            return Ok(None);
        }
        let gone: Vec<i64> = s
            .data
            .nodes
            .iter()
            .filter(|n| n.invite_id == Some(invite) && !keep.contains(&n.id))
            .map(|n| n.id)
            .collect();
        let names: Vec<_> = gone.iter().map(|id| (*id, s.node_name(*id))).collect();
        s.data.keys.retain(|k| k.id != invite);
        if !gone.is_empty() {
            s.remove_nodes(&gone);
        }
        s.save()?;
        s.audit(retail_proto::api::AuditEntry {
            invite: Some(invite),
            detail: Some(format!("with the devices that joined ({})", gone.len())),
            ..audit::entry("invite_revoked")
        });
        for (id, name) in names {
            s.audit(retail_proto::api::AuditEntry {
                node: Some(id),
                name,
                invite: Some(invite),
                ..audit::entry("device_removed")
            });
        }
        Ok(Some(gone))
    }

    /// The removal a device has yet to confirm, if any
    pub fn untold(&self, id: i64) -> Option<i64> {
        let s = self.inner.lock().unwrap();
        s.data.nodes.iter().find(|n| n.id == id)?.untold
    }

    /// A device confirmed the netmap sent after `removal`. Saved with the
    /// next change: all devices answer at once, and one whose answer is lost
    /// in a crash is asked again when it is back.
    pub fn told(&self, id: i64, removal: i64) {
        let mut s = self.inner.lock().unwrap();
        if let Some(n) = s.data.nodes.iter_mut().find(|n| n.id == id)
            // A later removal needs its own answer
            && n.untold.is_some_and(|r| r <= removal)
        {
            n.untold = None;
        }
    }
}

/// The next free address. One that was a removed device's is not given to the
/// next that joins: the others would take it for somebody in its place (see
/// `retaild` trust.rs), and who has it noted would reach the wrong one.
fn allocate_ip(data: &mut Data) -> Result<Ipv4Addr, RegisterError> {
    let cidr = data.mesh_cidr();
    let (first, last) = mesh::host_range(cidr);
    let mut used: HashSet<u32> = data.nodes.iter().map(|n| u32::from(n.ip)).collect();
    let highest = used.iter().max().copied();
    // The MagicDNS address is never a device's
    used.insert(u32::from(mesh::dns_ip(cidr)));
    let given = data.last_ip.map(u32::from).or(highest);
    let next = given.map_or(first, |ip| ip.saturating_add(1));
    let next = if (first..=last).contains(&next) {
        next
    } else {
        first
    };
    let free = (next..=last)
        .chain(first..next)
        .find(|ip| !used.contains(ip));
    let ip = Ipv4Addr::from(free.ok_or(RegisterError::AddressSpaceExhausted)?);
    data.last_ip = Some(ip);
    Ok(ip)
}

/// `base`, or `base-2`, `base-3`, … if another node has it
fn unique_label(nodes: &[NodeRec], base: &str, id: i64) -> String {
    let base = if base.is_empty() { "node" } else { base };
    let taken = |l: &str| nodes.iter().any(|n| n.id != id && n.label == l);
    let mut label = base.to_string();
    let mut i = 2;
    while taken(&label) {
        label = format!("{base}-{i}");
        i += 1;
    }
    label
}

/// Shown to every member, so short and plain
fn sanitize_os(os: &str) -> String {
    let s: String = os
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(16)
        .collect();
    if s.is_empty() { "unknown".into() } else { s }
}

fn sanitize_hostname(name: &str) -> String {
    let s: String = name
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .take(63)
        .collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() { "node".into() } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn changes_are_audited() {
        let (db, path) = temp_db().await;
        let log = path.with_extension("audit.log");
        let key = db
            .create_preauth(false, Duration::from_secs(3600), &[group::MINE])
            .await
            .unwrap();
        let joined = db.register(&req(&key, 1)).await.unwrap();
        // a used one-time invite is refused, and that is recorded too
        assert!(db.register(&req(&key, 2)).await.is_err());
        db.set_tags(joined.node_id, &["Dev".into()]).unwrap();
        db.delete_node(joined.node_id, true).await.unwrap();
        let events: Vec<_> = crate::audit::read(&log, 100)
            .unwrap()
            .into_iter()
            .map(|e| (e.event, e.node, e.name, e.detail))
            .collect();
        let id = Some(joined.node_id);
        let name = Some("my-laptop".to_string());
        assert_eq!(events[0].0, "invite_created");
        assert_eq!(
            events[1],
            (
                "device_joined".into(),
                id,
                name.clone(),
                Some("linux".into())
            )
        );
        assert_eq!(events[2].0, "join_refused");
        assert_eq!(
            events[3],
            ("tags_changed".into(), id, name.clone(), Some("dev".into()))
        );
        assert_eq!(
            events[4],
            (
                "device_removed".into(),
                id,
                name,
                Some("its invite revoked too".into())
            )
        );
        assert_eq!(events.len(), 5);
        // no secret ever reaches the log
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(!text.contains(&key) && !text.contains(&joined.token));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&log);
    }

    /// Neither strangers nor a guest's device can fill the log
    #[tokio::test]
    async fn repeats_leave_room_in_the_audit_log() {
        let (db, path) = temp_db().await;
        let log = path.with_extension("audit.log");
        let (_, code) = (db.set_named("friends", None, &[group::GUESTS]).await).unwrap();
        let mut token = db.register(&req(&code, 1)).await.unwrap().token;
        for _ in 0..100 {
            assert!(db.register(&req("no", 2)).await.is_err());
            let mut again = req(&code, 1);
            again.token = Some(token);
            token = db.register(&again).await.unwrap().token;
        }
        let all = crate::audit::read(&log, usize::MAX).unwrap();
        let of = |event: &str| all.iter().filter(|e| e.event == event).count();
        assert_eq!((of("invite_created"), of("device_joined")), (1, 1));
        let most = REPEATS_A_DAY as usize;
        assert_eq!((of("join_refused"), of("device_rejoined")), (most, most));
        let last = all.last().unwrap().detail.as_deref().unwrap();
        assert!(last.ends_with("; more of these today are not listed"));
        // Another device's own are listed still
        let other = db.register(&req(&code, 3)).await.unwrap();
        let mut again = req(&code, 3);
        again.token = Some(other.token);
        db.register(&again).await.unwrap();
        let all = crate::audit::read(&log, usize::MAX).unwrap();
        assert_eq!(all.last().unwrap().node, Some(other.node_id));
        let _ = (std::fs::remove_file(&path), std::fs::remove_file(&log));
    }

    async fn temp_db() -> (Db, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("retail-test-{}.json", random_secret()));
        (Db::open(&path).await.unwrap(), path)
    }

    fn req(auth_key: &str, key_byte: u8) -> RegisterRequest {
        RegisterRequest {
            auth_key: auth_key.into(),
            node_key: Key([key_byte; 32]),
            hostname: "My Laptop".into(),
            os: "linux".into(),
            token: None,
            key_proof: None,
            configurable_mesh: true,
        }
    }

    #[tokio::test]
    async fn mesh_change_preserves_members_and_is_atomic() {
        let (db, path) = temp_db().await;
        let key = db
            .create_preauth(true, Duration::from_secs(60), &[group::MINE])
            .await
            .unwrap();
        let a = db.register(&req(&key, 1)).await.unwrap();
        let b = db.register(&req(&key, 2)).await.unwrap();
        let cidr = "10.87.0.0/29".parse().unwrap();
        let route = "10.87.0.0/24".parse().unwrap();
        db.set_routes(a.node_id, &[route]).unwrap();
        assert!(db.set_mesh_cidr(cidr).is_err());
        assert_eq!(db.mesh_cidr(), retail_proto::mesh::DEFAULT_CIDR);
        db.set_routes(a.node_id, &[]).unwrap();
        assert!(db.set_mesh_cidr(cidr).unwrap());
        assert!(!db.set_mesh_cidr(cidr).unwrap());

        let db = Db::open(&path).await.unwrap();
        assert_eq!(db.mesh_cidr(), cidr);
        assert_eq!(
            db.node_id_by_token(&a.token).await.unwrap(),
            Some(a.node_id)
        );
        assert_eq!(
            db.node_id_by_token(&b.token).await.unwrap(),
            Some(b.node_id)
        );
        let nodes = db.all_nodes().await.unwrap();
        assert_eq!(nodes[0].ip, Ipv4Addr::new(10, 87, 0, 1));
        assert_eq!(nodes[1].ip, Ipv4Addr::new(10, 87, 0, 2));
        assert!(db.set_routes(a.node_id, &[route]).is_err());
        assert!(matches!(
            db.register(&RegisterRequest {
                key_proof: None,
                configurable_mesh: false,
                ..req(&key, 3)
            })
            .await,
            Err(RegisterError::ClientUpgradeRequired)
        ));
        let next = db.register(&req(&key, 3)).await.unwrap();
        assert_eq!(next.ip, Ipv4Addr::new(10, 87, 0, 3));
        assert_eq!(next.prefix_len, 29);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn mesh_change_keeps_usable_old_addresses() {
        let (db, path) = temp_db().await;
        let key = db
            .create_preauth(true, Duration::from_secs(60), &[group::MINE])
            .await
            .unwrap();
        db.set_mesh_cidr("10.87.0.0/24".parse().unwrap()).unwrap();
        for i in 1..=7 {
            db.register(&req(&key, i)).await.unwrap();
        }
        let smaller = "10.87.0.0/29".parse().unwrap();
        assert!(db.set_mesh_cidr(smaller).is_err());
        assert_eq!(db.mesh_cidr(), "10.87.0.0/24".parse().unwrap());
        let nodes = db.all_nodes().await.unwrap();
        db.delete_node(nodes[0].id, false).await.unwrap();
        db.delete_node(nodes[1].id, false).await.unwrap();
        db.set_mesh_cidr(smaller).unwrap();
        let ips: Vec<_> = db
            .all_nodes()
            .await
            .unwrap()
            .into_iter()
            .map(|n| n.ip.octets()[3])
            .collect();
        assert_eq!(ips, [3, 4, 5, 1, 2]);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn names_are_unique_and_kept() {
        let (db, path) = temp_db().await;
        let key = db
            .create_preauth(true, Duration::from_secs(60), &[group::MINE])
            .await
            .unwrap();
        let host = |name: &str, byte: u8| RegisterRequest {
            hostname: name.into(),
            ..req(&key, byte)
        };
        let a = db.register(&host("nas", 1)).await.unwrap();
        db.register(&host("nas", 2)).await.unwrap();
        let c = db.register(&host("laptop", 3)).await.unwrap();
        let names = |db: &Db| {
            let db = db.clone();
            async move {
                db.all_nodes()
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|n| n.dns_name)
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(
            names(&db).await,
            [
                "nas.retail.internal",
                "nas-2.retail.internal",
                "laptop.retail.internal"
            ]
        );
        // Renaming to a name in use gets a free one instead of taking it
        db.register(&RegisterRequest {
            token: Some(c.token.clone()),
            ..host("nas", 3)
        })
        .await
        .unwrap();
        assert_eq!(names(&db).await[2], "nas-3.retail.internal");
        // a keeps its name when it registers again with the same hostname
        db.register(&RegisterRequest {
            token: Some(a.token.clone()),
            ..host("nas", 1)
        })
        .await
        .unwrap();
        assert_eq!(
            names(&Db::open(&path).await.unwrap()).await[0],
            "nas.retail.internal"
        );
        let _ = std::fs::remove_file(path);
    }

    /// A full network takes no new device, but those in it can join again
    #[tokio::test]
    async fn a_network_can_be_full() {
        let (db, path) = temp_db().await;
        let long = Duration::from_secs(60);
        let key = db.create_preauth(true, long, &[group::MINE]).await.unwrap();
        let a = db.register(&req(&key, 1)).await.unwrap();
        {
            let mut s = db.inner.lock().unwrap();
            let first = s.data.nodes[0].clone();
            for i in 1..MAX_NODES as u32 {
                let mut n = first.clone();
                n.id = s.next_id();
                n.ip = Ipv4Addr::from(u32::from(first.ip) + i);
                n.node_key.0[..4].copy_from_slice(&i.to_be_bytes());
                n.label = format!("n{i}");
                n.invite_id = None;
                s.data.nodes.push(n);
            }
        }
        let refused = db.register(&req(&key, 2)).await;
        assert!(matches!(refused, Err(RegisterError::NetworkFull)));
        let phone = db.set_wireguard(None, "phone", Key([7; 32]), req(&key, 1).node_key, &[1]);
        assert!(phone.unwrap_err().to_string().contains("at most"));
        // The hosting device, new after its backup was restored elsewhere
        let own = db.create_host_key(long).await.unwrap();
        let host = db.register(&req(&own, 3)).await.unwrap();
        assert!(db.delete_node(host.node_id, false).await.unwrap());
        let again = RegisterRequest {
            token: Some(a.token.clone()),
            ..req(&key, 1)
        };
        assert_eq!(db.register(&again).await.unwrap().ip, a.ip);
        assert!(db.delete_node(a.node_id, false).await.unwrap());
        assert_ne!(db.register(&req(&key, 2)).await.unwrap().ip, a.ip);
        let _ = std::fs::remove_file(path);
    }

    /// The other devices would take a new one at that address for somebody in
    /// the removed one's place
    #[test]
    fn a_removed_devices_address_rests_until_the_range_is_used_up() {
        let mut data = Data {
            mesh_cidr: Some("10.99.0.0/29".parse().unwrap()),
            ..Default::default()
        };
        // .1 to .6, of which one is MagicDNS's
        let ips: Vec<_> = (0..5).map(|_| allocate_ip(&mut data).unwrap()).collect();
        let mut each = ips.clone();
        each.dedup();
        assert_eq!(each.len(), 5);
        assert_eq!(
            allocate_ip(&mut data).unwrap(),
            ips[0],
            "from the start again"
        );
    }

    /// One invite is for so many devices, however long it is valid. Those that
    /// joined can join again, and one that is removed makes room.
    #[tokio::test]
    async fn an_invite_can_be_full() {
        let (db, path) = temp_db().await;
        let long = Duration::from_secs(60);
        let key = db.create_preauth(true, long, &[group::MINE]).await.unwrap();
        let mut last = None;
        for i in 0..MAX_PER_INVITE as u8 {
            last = Some(db.register(&req(&key, i)).await.unwrap());
        }
        let last = last.unwrap();
        let refused = db.register(&req(&key, 200)).await;
        assert!(matches!(refused, Err(RegisterError::InviteFull)));
        let again = RegisterRequest {
            token: Some(last.token.clone()),
            ..req(&key, MAX_PER_INVITE as u8 - 1)
        };
        assert_eq!(db.register(&again).await.unwrap().ip, last.ip);
        let other = db.create_preauth(true, long, &[group::MINE]).await.unwrap();
        db.register(&req(&other, 200)).await.unwrap();
        // One that comes back with an invite that is full can, but makes no
        // room in its own by that
        let token = db.register(&req(&other, 201)).await.unwrap().token;
        let back = RegisterRequest {
            token: Some(token),
            ..req(&key, 201)
        };
        let back = db.register(&back).await.unwrap().node_id;
        {
            let s = db.inner.lock().unwrap();
            let invite = |id| s.data.nodes.iter().find(|n| n.id == id).unwrap().invite_id;
            assert_ne!(invite(back), invite(last.node_id));
        }
        assert!(db.delete_node(last.node_id, false).await.unwrap());
        db.register(&req(&key, 202)).await.unwrap();
        let _ = std::fs::remove_file(path);
    }

    fn public(private: u8) -> Key {
        let secret = x25519_dalek::StaticSecret::from([private; 32]);
        Key(x25519_dalek::PublicKey::from(&secret).to_bytes())
    }

    /// The private key stands in for a token this server does not know. It
    /// takes no invite's place, and no other device's.
    #[tokio::test]
    async fn a_private_key_proves_a_device_whose_token_is_unknown() {
        let (db, path) = temp_db().await;
        let hour = Duration::from_secs(3600);
        let key = db.create_preauth(true, hour, &[group::MINE]).await.unwrap();
        let with = |code: &str, node: u8, prover: u8| RegisterRequest {
            node_key: public(node),
            token: Some("from after the backup".into()),
            key_proof: crate::proof::prove([prover; 32], &db.challenge(), code),
            ..req(code, 0)
        };
        let a = db.register(&with(&key, 1, 1)).await.unwrap();
        let again = db.register(&with(&key, 1, 1)).await.unwrap();
        assert_eq!((again.node_id, again.ip), (a.node_id, a.ip));
        assert_eq!(db.node_of(&a.token), None, "the old token is void");
        assert_eq!(db.node_of(&again.token), Some(a.node_id));

        // Another member, who knows the public key
        let refused = db.register(&with(&key, 1, 2)).await;
        assert!(matches!(refused, Err(RegisterError::KeyInUse)));
        // An invite is needed all the same
        let refused = db.register(&with("rtl-auth-void", 1, 1)).await;
        assert!(matches!(refused, Err(RegisterError::InvalidAuthKey)));
        // A proof made for one invite is of no use with another
        let other = db.create_preauth(true, hour, &[group::MINE]).await.unwrap();
        let mut moved = with(&key, 1, 1);
        moved.auth_key = other;
        let refused = db.register(&moved).await;
        assert!(matches!(refused, Err(RegisterError::KeyInUse)));

        // A phone's key is no way in for the phone's configuration
        let groups = [group::MINE];
        db.set_wireguard(None, "phone", public(3), public(1), &groups)
            .unwrap();
        let refused = db.register(&with(&key, 3, 3)).await;
        assert!(matches!(refused, Err(RegisterError::KeyInUse)));

        // Once removed, a device is a stranger: nothing of it comes back
        assert!(db.delete_node(a.node_id, true).await.unwrap());
        let refused = db.register(&with(&key, 1, 1)).await;
        assert!(matches!(refused, Err(RegisterError::InvalidAuthKey)));
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn register_allocates_and_reuses_ips() {
        let (db, path) = temp_db().await;
        let key = db
            .create_preauth(true, Duration::from_secs(60), &[group::MINE])
            .await
            .unwrap();

        let a = db.register(&req(&key, 1)).await.unwrap();
        let b = db.register(&req(&key, 2)).await.unwrap();
        assert_eq!(a.ip, Ipv4Addr::new(100, 64, 0, 1));
        assert_eq!(b.ip, Ipv4Addr::new(100, 64, 0, 2));

        // Someone else with an invite and a's public key cannot take a over
        assert!(matches!(
            db.register(&req(&key, 1)).await,
            Err(RegisterError::KeyInUse)
        ));
        let wrong = RegisterRequest {
            token: Some("rtl-guess".into()),
            ..req(&key, 1)
        };
        assert!(matches!(
            db.register(&wrong).await,
            Err(RegisterError::KeyInUse)
        ));
        assert_eq!(
            db.node_id_by_token(&a.token).await.unwrap(),
            Some(a.node_id)
        );
        // a itself can, with its token
        let a2 = db
            .register(&RegisterRequest {
                token: Some(a.token.clone()),
                ..req(&key, 1)
            })
            .await
            .unwrap();
        assert_eq!((a2.node_id, a2.ip), (a.node_id, a.ip));
        assert_ne!(a2.token, a.token);
        assert_eq!(db.node_id_by_token(&a.token).await.unwrap(), None);
        assert_eq!(
            db.node_id_by_token(&a2.token).await.unwrap(),
            Some(a.node_id)
        );

        assert!(db.delete_node(a.node_id, false).await.unwrap());
        let c = db.register(&req(&key, 3)).await.unwrap();
        assert_eq!(c.ip, Ipv4Addr::new(100, 64, 0, 3), "not that of a");

        let nodes = db.all_nodes().await.unwrap();
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].hostname, "my-laptop");

        // Everything but endpoints survives a restart
        let reopened = Db::open(&path).await.unwrap();
        assert_eq!(reopened.all_nodes().await.unwrap().len(), 2);
        assert_eq!(
            reopened.node_id_by_token(&a2.token).await.unwrap(),
            None,
            "a was deleted"
        );
        let d = reopened.register(&req(&key, 4)).await.unwrap();
        assert!(d.node_id > c.node_id, "ids are never reused");
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn single_use_and_expired_keys() {
        let (db, path) = temp_db().await;
        let once = db
            .create_preauth(false, Duration::from_secs(60), &[group::MINE])
            .await
            .unwrap();
        assert!(db.register(&req(&once, 1)).await.is_ok());
        assert!(matches!(
            db.register(&req(&once, 2)).await,
            Err(RegisterError::InvalidAuthKey)
        ));

        let expired = db
            .create_preauth(true, Duration::from_secs(0), &[group::MINE])
            .await
            .unwrap();
        assert!(matches!(
            db.register(&req(&expired, 3)).await,
            Err(RegisterError::InvalidAuthKey)
        ));
        assert!(matches!(
            db.register(&req("rtl-auth-bogus", 4)).await,
            Err(RegisterError::InvalidAuthKey)
        ));
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_registrations_and_writes() {
        let (db, path) = temp_db().await;
        let key = db
            .create_preauth(true, Duration::from_secs(60), &[group::MINE])
            .await
            .unwrap();
        let first = db.register(&req(&key, 200)).await.unwrap();

        let writer = {
            let db = db.clone();
            tokio::spawn(async move {
                let ep: SocketAddr = "1.2.3.4:5".parse().unwrap();
                for _ in 0..200 {
                    db.set_endpoints(first.node_id, &[ep]).await.unwrap();
                }
            })
        };
        let mut regs = Vec::new();
        for i in 0..32u8 {
            let db = db.clone();
            let key = key.clone();
            regs.push(tokio::spawn(
                async move { db.register(&req(&key, i)).await },
            ));
        }
        let mut ips = std::collections::HashSet::new();
        for r in regs {
            let resp = r
                .await
                .unwrap()
                .expect("registration must not fail under contention");
            assert!(ips.insert(resp.ip), "duplicate IP {}", resp.ip);
        }
        writer.await.unwrap();
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn named_invites_regenerate_and_keep_devices() {
        let (db, _dir) = temp_db().await;
        let (id1, old) = db.set_named("family", None, &[group::MINE]).await.unwrap();
        assert!(db.register(&req(&old, 1)).await.is_ok());
        assert!(db.register(&req(&old, 2)).await.is_ok(), "reusable");
        let (id2, new) = db
            .set_named("family", Some(Duration::from_secs(3600)), &[group::MINE])
            .await
            .unwrap();
        assert!(
            matches!(
                db.register(&req(&old, 3)).await,
                Err(RegisterError::InvalidAuthKey)
            ),
            "old code void"
        );
        assert!(db.register(&req(&new, 3)).await.is_ok());
        assert_eq!(
            db.all_nodes().await.unwrap().len(),
            3,
            "joined devices stay"
        );
        assert_eq!(db.named_secret(id1).await.unwrap(), None);
        assert_eq!(db.named_secret(id2).await.unwrap(), Some(new.clone()));
        let (_, work) = db.set_named("work", None, &[group::MINE]).await.unwrap();
        assert!(
            db.register(&req(&work, 4)).await.is_ok(),
            "several names coexist"
        );
        assert!(db.register(&req(&new, 5)).await.is_ok());
        assert!(db.delete_preauth(id2).await.unwrap());
        assert!(
            matches!(
                db.register(&req(&new, 6)).await,
                Err(RegisterError::InvalidAuthKey)
            ),
            "revoked"
        );
        let rows = db.list_preauth().await.unwrap();
        assert!(
            rows.iter()
                .any(|r| r.name.as_deref() == Some("work") && r.uses == 1 && r.expires_at == NEVER)
        );
    }

    #[tokio::test]
    async fn an_invite_goes_with_the_devices_that_joined() {
        let (db, path) = temp_db().await;
        let (_, old) = db.set_named("family", None, &[group::MINE]).await.unwrap();
        let a = db.register(&req(&old, 1)).await.unwrap().node_id;
        // A new code: the device of the old one still belongs to the invite
        let (family, new) = db.set_named("family", None, &[group::MINE]).await.unwrap();
        let b = db.register(&req(&new, 2)).await.unwrap().node_id;
        let kept = db.register(&req(&new, 3)).await.unwrap().node_id;
        let (_, work) = db.set_named("work", None, &[group::MINE]).await.unwrap();
        let other = db.register(&req(&work, 4)).await.unwrap().node_id;
        db.set_helper_device(Some(b)).unwrap();
        let rows = db.list_preauth().await.unwrap();
        assert_eq!(rows.iter().find(|r| r.id == family).unwrap().uses, 3);
        for id in [a, kept, other] {
            db.touch(id).await.unwrap();
        }
        let never = db.register(&req(&work, 7)).await.unwrap().node_id;

        assert_eq!(db.remove_invited(999, &[]).unwrap(), None);
        assert_eq!(db.all_nodes().await.unwrap().len(), 5);
        assert_eq!(
            db.remove_invited(family, &[kept]).unwrap(),
            Some(vec![a, b])
        );
        assert_eq!(db.helper_device(), None);
        assert!(matches!(
            db.register(&req(&new, 5)).await,
            Err(RegisterError::InvalidAuthKey)
        ));

        // Who is left has yet to confirm, also after a restart
        let db = Db::open(&path).await.unwrap();
        let nodes = db.all_nodes().await.unwrap();
        assert_eq!(
            nodes.iter().map(|n| (n.id, n.untold)).collect::<Vec<_>>(),
            [(kept, true), (other, true), (never, false)]
        );
        let first = db.untold(kept).unwrap();
        db.told(other, first);
        assert_eq!(db.untold(other), None);
        // An answer to an earlier removal does not count for a later one
        assert!(db.delete_node(other, false).await.unwrap());
        let second = db.untold(kept).unwrap();
        db.told(kept, first);
        assert_eq!(db.untold(kept), Some(second));
        db.told(kept, second);
        assert_eq!(db.untold(kept), None);
        // Who joins later has nothing to hear of
        let late = db.register(&req(&work, 6)).await.unwrap().node_id;
        assert_eq!(db.untold(late), None);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn keeping_forever_needs_the_same_device() {
        let (db, _path) = temp_db().await;
        let key = db
            .create_preauth(true, Duration::from_secs(60), &[group::MINE])
            .await
            .unwrap();
        db.set_expiry_settings(Some(30), None).unwrap();
        let a = db.register(&req(&key, 2)).await.unwrap();
        let exp = |id| {
            db.inner
                .lock()
                .unwrap()
                .data
                .nodes
                .iter()
                .find(|n| n.id == id)
                .unwrap()
                .expires_at
        };
        let theirs = db.inner.lock().unwrap().data.nodes[0].node_key;
        db.keep_forever(a.node_id, &Key([0xee; 32])).unwrap();
        assert!(
            exp(a.node_id).is_some(),
            "an id from another database names someone else"
        );
        db.keep_forever(a.node_id, &theirs).unwrap();
        assert_eq!(exp(a.node_id), None);
    }

    #[tokio::test]
    async fn helper_exemption_ends_with_the_role() {
        let (db, path) = temp_db().await;
        let key = db
            .create_preauth(true, Duration::from_secs(60), &[group::MINE])
            .await
            .unwrap();
        let a = db.register(&req(&key, 2)).await.unwrap();
        let b = db.register(&req(&key, 3)).await.unwrap();
        db.set_expiry_settings(Some(30), Some(1)).unwrap();
        let exp = |id| {
            db.inner
                .lock()
                .unwrap()
                .data
                .nodes
                .iter()
                .find(|n| n.id == id)
                .unwrap()
                .expires_at
        };
        db.set_helper_device(Some(a.node_id)).unwrap();
        assert_eq!(exp(a.node_id), None, "the helper never expires");
        db.renew(a.node_id, false).unwrap();
        assert_eq!(
            exp(a.node_id),
            None,
            "not even when renewed with the network's time"
        );
        // Moving the role, then ending it, gives each former helper a lifetime again
        db.set_helper_device(Some(b.node_id)).unwrap();
        assert!(exp(a.node_id).is_some(), "a kept the helper's exemption");
        assert_eq!(exp(b.node_id), None);
        db.set_helper_device(None).unwrap();
        assert!(exp(b.node_id).is_some(), "b kept the helper's exemption");
        // An administrator's 'never' survives the role ending
        db.renew(a.node_id, true).unwrap();
        db.set_helper_device(Some(a.node_id)).unwrap();
        db.set_helper_device(None).unwrap();
        assert_eq!(exp(a.node_id), None);
        // And former helpers are removed for inactivity like anyone else
        {
            let mut s = db.inner.lock().unwrap();
            let now = now_unix();
            for n in &mut s.data.nodes {
                n.last_seen = Some(now - 2 * day_secs());
            }
            s.started_at = now - 3 * day_secs();
        }
        assert_eq!(db.remove_inactive(&|_| false).unwrap(), vec![b.node_id]);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn key_expiry_and_inactive_devices() {
        let (db, path) = temp_db().await;
        let key = db
            .create_preauth(true, Duration::from_secs(60), &[group::MINE])
            .await
            .unwrap();
        let host = db.create_host_key(Duration::from_secs(60)).await.unwrap();
        let h = db.register(&req(&host, 1)).await.unwrap();
        let a = db.register(&req(&key, 2)).await.unwrap();
        let row = |db: &Db, id| {
            let db = db.clone();
            async move {
                db.all_nodes()
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|n| n.id == id)
                    .unwrap()
            }
        };
        assert_eq!(
            row(&db, a.node_id).await.expires_at,
            None,
            "no expiry by default"
        );
        assert!(row(&db, a.node_id).await.invite_id.is_some());
        // Turning it on starts the clock now for everyone but the host
        db.set_expiry_settings(Some(30), None).unwrap();
        let now = now_unix();
        let exp = row(&db, a.node_id).await.expires_at.unwrap();
        assert!((exp - now - 30 * day_secs()).abs() < 5);
        assert_eq!(row(&db, h.node_id).await.expires_at, None);
        assert!(!row(&db, a.node_id).await.expired(now));
        assert!(row(&db, a.node_id).await.expired(exp));
        // Renewal: never, then back to the network's time
        db.renew(a.node_id, true).unwrap();
        assert_eq!(row(&db, a.node_id).await.expires_at, None);
        db.renew(a.node_id, false).unwrap();
        assert!(row(&db, a.node_id).await.expires_at.is_some());
        assert!(db.set_expiry_settings(Some(0), None).is_err());
        // An expired key stays expired when the setting changes
        db.inner
            .lock()
            .unwrap()
            .data
            .nodes
            .iter_mut()
            .find(|n| n.id == a.node_id)
            .unwrap()
            .expires_at = Some(now - 10);
        db.set_expiry_settings(Some(60), None).unwrap();
        assert!(
            row(&db, a.node_id).await.expired(now_unix()),
            "a new setting revived an expired key"
        );
        db.set_expiry_settings(None, None).unwrap();
        assert!(
            row(&db, a.node_id).await.expired(now_unix()),
            "turning expiry off revived an expired key"
        );
        db.renew(a.node_id, false).unwrap();
        assert_eq!(
            row(&db, a.node_id).await.expires_at,
            None,
            "renewed with expiry off: never"
        );
        db.set_expiry_settings(Some(30), None).unwrap();
        // Inactive devices go, unless online, exempt or never seen
        let b = db.register(&req(&key, 3)).await.unwrap();
        db.set_expiry_settings(Some(30), Some(1)).unwrap();
        {
            let mut s = db.inner.lock().unwrap();
            for n in &mut s.data.nodes {
                n.last_seen = Some(now - 2 * day_secs());
            }
        }
        // Not right after the server started, whatever the last-seen times say
        assert!(
            db.remove_inactive(&|_| false).unwrap().is_empty(),
            "nothing goes at start"
        );
        db.inner.lock().unwrap().started_at = now - 3 * day_secs();
        assert_eq!(
            db.remove_inactive(&|id| id == b.node_id).unwrap(),
            vec![a.node_id]
        );
        assert_eq!(
            db.all_nodes().await.unwrap().len(),
            2,
            "host and online b stay"
        );
        // Routes are checked
        assert!(
            db.set_routes(b.node_id, &["0.0.0.0/0".parse().unwrap()])
                .is_err()
        );
        assert!(
            db.set_routes(b.node_id, &["192.168.1.0/24".parse().unwrap()])
                .unwrap()
        );
        assert_eq!(row(&db, b.node_id).await.approved_routes.len(), 1);
        // Removing a device can revoke the invite it used
        assert!(db.delete_node(b.node_id, true).await.unwrap());
        assert!(matches!(
            db.register(&req(&key, 4)).await,
            Err(RegisterError::InvalidAuthKey)
        ));
        check(&db.snapshot().unwrap()).unwrap();
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn hostnames() {
        assert_eq!(sanitize_hostname("DESKTOP_ABC.local"), "desktop-abc-local");
        assert_eq!(sanitize_hostname("--"), "node");
    }
    #[tokio::test]
    async fn data_from_before_groups_keeps_working_as_it_did() {
        let dir = std::env::temp_dir().join(format!("retail-groups-old-{}", random_secret()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("retail.json");
        let db = Db::open(&path).await.unwrap();
        let mine = [group::MINE];
        let (_, code) = db.set_named("family", None, &mine).await.unwrap();
        db.register(&req(&code, 1)).await.unwrap();
        drop(db);
        // As an older version wrote it
        let mut v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        v.as_object_mut().unwrap().remove("groups");
        for list in ["nodes", "keys"] {
            for x in v[list].as_array_mut().unwrap() {
                assert!(x.as_object_mut().unwrap().remove("groups").is_some());
            }
        }
        std::fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
        let db = Db::open(&path).await.unwrap();
        assert_eq!(db.access().0, Group::defaults());
        db.register(&req(&code, 2)).await.unwrap();
        let nodes = db.all_nodes().await.unwrap();
        assert!(nodes.len() == 2 && nodes.iter().all(|n| n.groups == mine));

        // Only once: a device taken out of every group stays out
        assert!(db.set_node_groups(nodes[0].id, &[]).unwrap());
        drop(db);
        let db = Db::open(&path).await.unwrap();
        assert!(db.all_nodes().await.unwrap()[0].groups.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn groups_from_before_terminals_are_kept() {
        let dir = std::env::temp_dir().join(format!("retail-groups-ssh-{}", random_secret()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("retail.json");
        let db = Db::open(&path).await.unwrap();
        let games = Group {
            name: "Games".into(),
            files: true,
            ssh: true,
            ..Default::default()
        };
        let games = db.set_group(games).unwrap();
        let ssh = |db: &Db| -> Vec<_> { db.access().0.iter().map(|g| (g.id, g.ssh)).collect() };
        let on = [(group::MINE, true), (group::GUESTS, false), (games, true)];
        assert_eq!(ssh(&db), on);
        // A backup is what is saved, and so is what it is restored to
        let backup = db.snapshot().unwrap();
        check(&backup).unwrap();
        drop(db);
        std::fs::write(&path, &backup).unwrap();
        let db = Db::open(&path).await.unwrap();
        assert_eq!(ssh(&db), on);
        let mut groups = db.access().0;
        drop(db);

        let mut v: serde_json::Value = serde_json::from_slice(&backup).unwrap();
        for g in v["groups"].as_array_mut().unwrap() {
            assert!(g.as_object_mut().unwrap().remove("ssh").is_some());
        }
        let old = serde_json::to_vec(&v).unwrap();
        check(&old).unwrap();
        std::fs::write(&path, old).unwrap();
        let db = Db::open(&path).await.unwrap();
        groups[2].ssh = false;
        assert_eq!(db.access().0, groups);

        // A program that does not know the field turns it off, never on, and
        // the log says so
        groups[2].ssh = true;
        db.set_group(groups[2].clone()).unwrap();
        let mut v = serde_json::to_value(&groups[2]).unwrap();
        assert!(v.as_object_mut().unwrap().remove("ssh").is_some());
        db.set_group(serde_json::from_value(v.clone()).unwrap())
            .unwrap();
        assert_eq!(ssh(&db)[2], (games, false));
        db.set_group(serde_json::from_value(v).unwrap()).unwrap();
        let log = crate::audit::read(&dir.join("retail.audit.log"), 100).unwrap();
        let said: Vec<_> = log.iter().filter_map(|e| e.detail.as_deref()).collect();
        assert_eq!(
            said,
            [
                "Games: files on, ssh on",
                "Games: ssh on",
                "Games: ssh off",
                "Games"
            ]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn an_invite_says_which_groups_its_devices_go_in() {
        let dir = std::env::temp_dir().join(format!("retail-groups-{}", random_secret()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("retail.json")).await.unwrap();
        let hour = Duration::from_secs(3600);
        assert!(db.create_preauth(true, hour, &[]).await.is_err());
        assert!(db.create_preauth(true, hour, &[99]).await.is_err());
        assert!(db.set_named("friends", None, &[]).await.is_err());

        let named = |name: &str| Group {
            name: name.into(),
            ..Default::default()
        };
        let games = db.set_group(named(" Games ")).unwrap();
        assert!(games > group::GUESTS);
        for bad in ["games", "mine", ""] {
            assert!(db.set_group(named(bad)).is_err(), "{bad:?}");
        }
        let (friends, code) = db
            .set_named("friends", None, &[games, group::GUESTS, games])
            .await
            .unwrap();
        let first = db.register(&req(&code, 1)).await.unwrap();
        let groups_of = async |id: i64| {
            let nodes = db.all_nodes().await.unwrap();
            nodes.into_iter().find(|n| n.id == id).unwrap().groups
        };
        assert_eq!(groups_of(first.node_id).await, [group::GUESTS, games]);

        // A new code keeps the groups; a device keeps its own on rejoining
        let (friends, code) = {
            let (id, code) = db.set_named("friends", None, &[]).await.unwrap();
            assert_ne!(id, friends);
            (id, code)
        };
        let list = db.list_preauth().await.unwrap();
        assert_eq!(list[0].groups, [group::GUESTS, games]);
        db.set_node_groups(first.node_id, &[group::GUESTS]).unwrap();
        let again = RegisterRequest {
            token: Some(first.token.clone()),
            ..req(&code, 1)
        };
        db.register(&again).await.unwrap();
        assert_eq!(groups_of(first.node_id).await, [group::GUESTS]);

        // Reaching a device or a group ends with it
        let mut g = named("Games");
        g.id = games;
        g.reach.nodes = vec![first.node_id];
        g.reach.groups = vec![games];
        db.set_group(g.clone()).unwrap();
        g.reach.nodes = vec![first.node_id + 1000];
        assert!(db.set_group(g).is_err(), "no such device");
        db.delete_node(first.node_id, false).await.unwrap();
        let find = |id: i64| db.access().0.into_iter().find(|g| g.id == id);
        assert!(find(games).unwrap().reach.nodes.is_empty());

        // An invite never ends up without a group
        assert!(db.set_invite_groups(friends, &[games]).unwrap());
        assert!(db.set_invite_groups(friends, &[]).is_err());
        assert!(!db.set_invite_groups(friends + 1000, &[games]).unwrap());
        assert!(db.delete_group(games).is_err());
        db.set_invite_groups(friends, &[games, group::GUESTS])
            .unwrap();
        let late = db.register(&req(&code, 2)).await.unwrap();
        assert!(db.delete_group(games).unwrap());
        assert!(!db.delete_group(games).unwrap());
        assert_eq!(groups_of(late.node_id).await, [group::GUESTS]);
        assert_eq!(db.list_preauth().await.unwrap()[0].groups, [group::GUESTS]);

        // The two built-in ones stay, and the administrator's stays as it is
        for id in [group::MINE, group::GUESTS] {
            assert!(db.delete_group(id).is_err());
        }
        let mut mine = Group::defaults().remove(0);
        mine.ssh = false;
        assert!(db.set_group(mine).is_err());
        assert_eq!(find(group::MINE).unwrap(), Group::defaults()[0]);
        let guests = Group {
            id: group::GUESTS,
            name: "renamed".into(),
            exit_node: true,
            ssh: true,
            ..Default::default()
        };
        db.set_group(guests).unwrap();
        let guests = find(group::GUESTS).unwrap();
        assert!(guests.name.is_empty() && !guests.files);
        assert!(guests.exit_node && guests.ssh);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
