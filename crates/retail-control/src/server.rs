use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code};
use axum::extract::{ConnectInfo, DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use retail_proto::Key;
use retail_proto::api::{
    ApiError, ClientMessage, NetMap, Node, RegisterRequest, RegisterResponse, ServerMessage,
};
use retail_proto::mesh::{CAPABILITY_HEADER, DEFAULT_CIDR};
use retail_proto::relay;
use tokio::sync::{mpsc, oneshot, watch};

use crate::db::{Db, NodeRow, RegisterError};
use retail_proto::route::Ipv4Net;

/// Keeps netmaps small
const MAX_ENDPOINTS: usize = 16;
const CLIENT_UPGRADE: &str = "update retail to join this VPN address range";
/// Endpoint updates from one connection cost every node a netmap. A device
/// sends a few in quick succession while it finds its addresses, and those go
/// through at once; beyond `ENDPOINTS_BURST` within `ENDPOINTS_WINDOW` they
/// wait, and only the newest is applied.
const ENDPOINTS_BURST: usize = 5;
const ENDPOINTS_WINDOW: Duration = Duration::from_secs(5);
/// Spaces one node's updates that cost every node a netmap (endpoints, exit
/// node and route offers), across all its connections and reconnects: a
/// burst goes through, then one per window
struct Pacer {
    due: tokio::time::Instant,
    applied: VecDeque<tokio::time::Instant>,
}

impl Pacer {
    fn new() -> Self {
        Pacer {
            due: tokio::time::Instant::now(),
            applied: Default::default(),
        }
    }

    fn applied(&mut self) {
        let now = tokio::time::Instant::now();
        self.applied.push_back(now);
        if self.applied.len() > ENDPOINTS_BURST {
            self.applied.pop_front();
        }
        self.due = if self.applied.len() == ENDPOINTS_BURST {
            self.applied[0] + ENDPOINTS_WINDOW
        } else {
            now
        };
    }
}

/// When a device counts as gone. TCP alone takes minutes to notice, and the
/// others would see it online, and send to it, all the while.
#[derive(Clone, Copy)]
struct Limits {
    ping: Duration,
    /// Without a word from it. Older versions only answer pings, and one
    /// answer may be late.
    silent: Duration,
    /// For one message to be taken: 64 KiB in this time is 35 kbit/s
    send: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            ping: Duration::from_secs(30),
            silent: Duration::from_secs(75),
            send: Duration::from_secs(15),
        }
    }
}

impl Limits {
    async fn send(self, sent: impl Future<Output = Result<(), axum::Error>>) -> Result<()> {
        self.send_long(0, sent).await
    }

    /// The same for a message that can be long: a slow line gets the time it
    /// needs for `len` bytes
    async fn send_long(
        self,
        len: usize,
        sent: impl Future<Output = Result<(), axum::Error>>,
    ) -> Result<()> {
        let within = self.send + Duration::from_secs_f64(len as f64 / (16.0 * 1024.0));
        (tokio::time::timeout(within, sent).await)
            .map_err(|_| anyhow::anyhow!("the connection stalled"))??;
        Ok(())
    }
}

/// Per client address
const REGISTER_PER_MINUTE: u32 = 10;
/// Frames (up to 64 KiB each) queued towards one node before further ones are
/// dropped. WireGuard and TCP inside it recover from loss, and a stuck reader
/// must not grow the server without bound. A longer queue only added delay.
const RELAY_QUEUE: usize = 48;
const MAX_CLIENT_MESSAGE: usize = relay::MAX_FRAME;

/// The longest message a device takes (`retail-daemon/src/control.rs`). The
/// netmap of a network with `db::MAX_NODES` devices is below it.
const MAX_NETMAP: usize = 4 << 20;

/// How long a device is left alone after a netmap of `len` bytes. In a large
/// network somebody's addresses change all the time, and netmaps one after the
/// other would leave no room on the line for the traffic relayed next to them.
fn netmap_gap(len: usize) -> Duration {
    Duration::from_secs_f64(len as f64 / (256.0 * 1024.0)).min(Duration::from_secs(5))
}
/// Relay frames written before one flush
const RELAY_BATCH_BYTES: usize = 128 * 1024;

/// Poll connections one device may have. It uses one, and the others are those
/// it lost and the server has not given up yet.
const MAX_PER_NODE: usize = 4;

#[derive(Default)]
struct Relays {
    /// Inbox of the newest poll connection per node key, tagged with its connection id
    by_key: HashMap<Key, (u64, Inbox)>,
    /// All of a node's, oldest first, each closed when its sender drops
    of_node: HashMap<i64, VecDeque<(u64, oneshot::Sender<()>)>>,
}

/// A relay frame and when it was queued
type Queued = (Instant, Bytes);

/// Of one lane, what one sender may hold: a flood from one node, even one the
/// ACL keeps apart, leaves room for the others
const RELAY_PER_SENDER: usize = RELAY_QUEUE / 2;

/// Frames each sender has queued, per lane (small: true)
type Held = Arc<Mutex<HashMap<(bool, Key), usize>>>;

/// Relay frames towards one node, in two lanes so small ones go first
#[derive(Clone)]
struct Inbox {
    small: mpsc::Sender<Queued>,
    bulk: mpsc::Sender<Queued>,
    held: Held,
}

struct Outbox {
    small: mpsc::Receiver<Queued>,
    bulk: mpsc::Receiver<Queued>,
    held: Held,
}

fn relay_queue() -> (Inbox, Outbox) {
    let (small, small_rx) = mpsc::channel(RELAY_QUEUE);
    let (bulk, bulk_rx) = mpsc::channel(RELAY_QUEUE);
    let held = Held::default();
    (
        Inbox {
            small,
            bulk,
            held: held.clone(),
        },
        Outbox {
            small: small_rx,
            bulk: bulk_rx,
            held,
        },
    )
}

/// Its lane and its sender, which the server wrote into it
fn share_of(frame: &[u8]) -> Option<(bool, Key)> {
    relay::parse(frame).map(|(k, _)| (frame.len() <= relay::SMALL_FRAME, k))
}

impl Inbox {
    /// Never waits: a full lane, or the sender's full share of it, drops the frame
    fn push(&self, frame: Bytes) {
        let Some(share) = share_of(&frame) else {
            return;
        };
        let mut held = self.held.lock().unwrap();
        let n = held.entry(share).or_insert(0);
        let lane = if share.0 { &self.small } else { &self.bulk };
        if *n < RELAY_PER_SENDER && lane.try_send((Instant::now(), frame)).is_ok() {
            *n += 1;
        } else if *n == 0 {
            held.remove(&share);
        }
    }
}

impl Outbox {
    fn taken(&self, frame: &[u8]) {
        let Some(share) = share_of(frame) else { return };
        let mut held = self.held.lock().unwrap();
        if let Some(n) = held.get_mut(&share) {
            *n -= 1;
            if *n == 0 {
                held.remove(&share);
            }
        }
    }

    /// The next frame, small ones first; those that waited too long are dropped
    async fn recv(&mut self) -> Option<Bytes> {
        loop {
            let (at, frame) = tokio::select! {
                biased;
                Some(f) = self.small.recv() => f,
                Some(f) = self.bulk.recv() => f,
                else => return None,
            };
            self.taken(&frame);
            if at.elapsed() <= relay::MAX_WAIT {
                return Some(frame);
            }
        }
    }

    fn try_recv(&mut self) -> Option<Bytes> {
        loop {
            let (at, frame) = self
                .small
                .try_recv()
                .or_else(|_| self.bulk.try_recv())
                .ok()?;
            self.taken(&frame);
            if at.elapsed() <= relay::MAX_WAIT {
                return Some(frame);
            }
        }
    }
}

/// Where the network is managed over itself, and the nodes that may
pub type Managers = (std::net::SocketAddrV4, Vec<i64>);

#[derive(Clone)]
pub struct AppState {
    pub(crate) db: Db,
    /// Bumped on every change that may alter some node's netmap
    changes: Arc<watch::Sender<u64>>,
    /// Open poll connections per node id
    online: Arc<Mutex<HashMap<i64, usize>>>,
    stun_servers: Arc<Mutex<Vec<String>>>,
    /// (count, window start) per client address
    register_attempts: Arc<Mutex<HashMap<std::net::IpAddr, (u32, std::time::Instant)>>>,
    relays: Arc<Mutex<Relays>>,
    next_conn: Arc<AtomicU64>,
    /// Reported on connect, forgotten on disconnect
    exit_nodes: Arc<Mutex<std::collections::HashSet<i64>>>,
    /// Nodes passing traffic on for others; reported on connect
    peer_relays: Arc<Mutex<std::collections::HashSet<i64>>>,
    /// Plain WireGuard devices the hosting device hears
    wireguard_online: Arc<Mutex<std::collections::HashSet<i64>>>,
    /// Networks each connected node offers to route
    offered_routes: Arc<Mutex<HashMap<i64, Vec<Ipv4Net>>>>,
    /// Where the server is reachable now, sent to nodes
    server_addrs: Arc<Mutex<Vec<String>>>,
    /// HTTPS URLs forwarding to the server, sent to nodes once set
    server_fronts: Arc<Mutex<Option<Vec<String>>>>,
    /// Where the network is managed over itself, and the nodes that may
    managers: Arc<Mutex<Option<Managers>>>,
    /// Helper codes of member devices acting as helper nodes, while connected
    helper_codes: Arc<Mutex<HashMap<i64, String>>>,
    /// The chosen helper device's code, for the hosting daemon to link to
    pub(crate) helper_code: Arc<watch::Sender<Option<String>>>,
    /// Upgraded WebSockets live outside the HTTP server's graceful shutdown,
    /// so they watch this.
    shutdown: Arc<watch::Sender<bool>>,
    /// Where tunnels hand over the connections they carry
    pub(crate) inject: Arc<std::sync::OnceLock<crate::tls::Injector>>,
    polls: Arc<Mutex<HashMap<String, Arc<crate::tunnel::PollSession>>>>,
    /// Endpoints and Hostinfo pacing per node id
    pacers: Arc<Mutex<HashMap<i64, [Pacer; 2]>>>,
    limits: Limits,
}

impl AppState {
    pub fn new(db: Db, stun_servers: Vec<String>) -> Self {
        let (tx, _) = watch::channel(0);
        AppState {
            db,
            changes: Arc::new(tx),
            online: Arc::default(),
            pacers: Arc::default(),
            stun_servers: Arc::new(Mutex::new(stun_servers)),
            register_attempts: Arc::default(),
            relays: Arc::default(),
            next_conn: Arc::default(),
            exit_nodes: Arc::default(),
            peer_relays: Arc::default(),
            wireguard_online: Arc::default(),
            offered_routes: Arc::default(),
            server_addrs: Arc::default(),
            server_fronts: Arc::default(),
            managers: Arc::default(),
            helper_codes: Arc::default(),
            helper_code: Arc::new(watch::channel(None).0),
            shutdown: Arc::new(watch::channel(false).0),
            inject: Arc::default(),
            polls: Arc::default(),
            limits: Limits::default(),
        }
    }

    /// Closes every poll connection
    pub fn shut_down(&self) {
        self.shutdown.send_replace(true);
    }

    pub fn set_stun_servers(&self, servers: Vec<String>) {
        *self.stun_servers.lock().unwrap() = servers;
        self.notify();
    }

    fn register_allowed(&self, ip: std::net::IpAddr) -> bool {
        let mut attempts = self.register_attempts.lock().unwrap();
        let now = std::time::Instant::now();
        if attempts.len() > 10_000 {
            attempts.retain(|_, (_, since)| now.duration_since(*since) < Duration::from_secs(60));
        }
        // One IPv6 /64 is one source: its addresses cost nothing
        let entry = attempts
            .entry(crate::net::same_network(ip))
            .or_insert((0, now));
        if now.duration_since(entry.1) >= Duration::from_secs(60) {
            *entry = (0, now);
        }
        entry.0 += 1;
        entry.0 <= REGISTER_PER_MINUTE
    }

    pub fn notify(&self) {
        self.changes.send_modify(|v| *v += 1);
    }

    /// Publishes the chosen helper device's code, if it has sent one
    pub(crate) fn refresh_helper_code(&self) {
        let code = self
            .db
            .helper_device()
            .and_then(|id| self.helper_codes.lock().unwrap().get(&id).cloned());
        self.helper_code.send_if_modified(|c| {
            let changed = *c != code;
            *c = code;
            changed
        });
    }

    pub(crate) fn set_server_addrs(&self, addrs: Vec<String>) {
        let changed = {
            let mut cur = self.server_addrs.lock().unwrap();
            let changed = *cur != addrs;
            *cur = addrs;
            changed
        };
        if changed {
            self.notify();
        }
    }

    pub(crate) fn set_server_fronts(&self, fronts: Vec<String>) {
        let changed = {
            let mut cur = self.server_fronts.lock().unwrap();
            let changed = cur.as_ref() != Some(&fronts);
            *cur = Some(fronts);
            changed
        };
        if changed {
            self.notify();
        }
    }

    pub(crate) fn set_managers(&self, managers: Option<Managers>) {
        let changed = {
            let mut cur = self.managers.lock().unwrap();
            let changed = *cur != managers;
            *cur = managers;
            changed
        };
        if changed {
            self.notify();
        }
    }

    pub(crate) fn offered_routes(&self, id: i64) -> Vec<Ipv4Net> {
        self.offered_routes
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .unwrap_or_default()
    }

    /// The approved networks each connected node offers, by its age
    fn routers(&self, nodes: &[NodeRow], now: i64) -> BTreeMap<i64, Vec<Ipv4Net>> {
        let offered = self.offered_routes.lock().unwrap();
        let online = self.online.lock().unwrap();
        (nodes.iter())
            .filter(|n| online.contains_key(&n.id) && !n.expired(now))
            .map(|n| {
                let mut nets = offered.get(&n.id).cloned().unwrap_or_default();
                nets.retain(|r| n.approved_routes.contains(r));
                (n.id, nets)
            })
            .collect()
    }

    /// Runs the clock-driven work: expiring keys (by sending new netmaps),
    /// removing inactive devices, and saving last-seen times
    pub(crate) async fn maintain(self) {
        let period = Duration::from_secs(crate::db::day_secs().clamp(1, 60) as u64);
        let mut expired: std::collections::HashSet<i64> = Default::default();
        let mut tick = tokio::time::interval(period);
        let mut last_save = std::time::Instant::now();
        loop {
            tick.tick().await;
            let now = crate::db::now_unix();
            let Ok(nodes) = self.db.all_nodes().await else {
                continue;
            };
            self.forget_gone(&nodes.iter().map(|n| n.id).collect());
            let now_expired: std::collections::HashSet<i64> = nodes
                .iter()
                .filter(|n| n.expired(now))
                .map(|n| n.id)
                .collect();
            let mut changed = now_expired != expired;
            for id in now_expired.difference(&expired) {
                tracing::info!(node_id = id, "device key expired");
            }
            expired = now_expired;
            match self.db.remove_inactive(&|id| self.is_online(id)) {
                Ok(gone) if !gone.is_empty() => {
                    tracing::info!(?gone, "removed devices not seen for too long");
                    changed = true;
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("removing inactive devices: {e:#}"),
            }
            if changed {
                self.notify();
            }
            if last_save.elapsed() >= Duration::from_secs(600) {
                last_save = std::time::Instant::now();
                if let Err(e) = self.db.save() {
                    tracing::warn!("saving the server state: {e:#}");
                }
            }
        }
    }

    /// Drops what is kept per device or address once nothing needs it
    fn forget_gone(&self, nodes: &std::collections::HashSet<i64>) {
        crate::tunnel::drop_idle_polls(&mut self.polls.lock().unwrap());
        self.pacers
            .lock()
            .unwrap()
            .retain(|id, _| nodes.contains(id));
        self.register_attempts
            .lock()
            .unwrap()
            .retain(|_, (_, since)| since.elapsed() < Duration::from_secs(60));
    }

    pub(crate) fn is_exit_node(&self, id: i64) -> bool {
        self.exit_nodes.lock().unwrap().contains(&id)
    }

    pub(crate) fn is_online(&self, id: i64) -> bool {
        self.online.lock().unwrap().contains_key(&id)
            || self.wireguard_online.lock().unwrap().contains(&id)
    }

    /// The plain WireGuard devices the hosting device hears now, by key
    pub(crate) async fn set_wireguard_online(&self, keys: &[Key]) {
        let ids: std::collections::HashSet<i64> = self
            .db
            .all_nodes_with_mesh()
            .1
            .iter()
            .filter(|n| n.via.is_some() && keys.contains(&n.node_key))
            .map(|n| n.id)
            .collect();
        for id in &ids {
            let _ = self.db.touch(*id).await;
        }
        let changed = {
            let mut cur = self.wireguard_online.lock().unwrap();
            std::mem::replace(&mut *cur, ids.clone()) != ids
        };
        if changed {
            self.notify();
        }
    }

    /// Whether the node came online or went offline with this
    fn set_online(&self, id: i64, delta: isize) -> bool {
        let mut online = self.online.lock().unwrap();
        let count = online.entry(id).or_insert(0);
        let was = *count;
        *count = count.saturating_add_signed(delta);
        let now = *count;
        if now == 0 {
            online.remove(&id);
        }
        (was == 0) != (now == 0)
    }

    /// Notifies when a node's coming or going is visible to others
    async fn online_changed(&self, id: i64, delta: isize) {
        if self.set_online(id, delta) {
            let now = crate::db::now_unix();
            let live = self
                .db
                .all_nodes()
                .await
                .is_ok_and(|n| n.iter().any(|n| n.id == id && !n.expired(now)));
            if live {
                self.notify();
            }
        }
    }

    fn pace_due(&self, id: i64, which: usize) -> tokio::time::Instant {
        self.pacers
            .lock()
            .unwrap()
            .entry(id)
            .or_insert_with(|| [Pacer::new(), Pacer::new()])[which]
            .due
    }

    fn paced(&self, id: i64, which: usize) {
        self.pacers
            .lock()
            .unwrap()
            .entry(id)
            .or_insert_with(|| [Pacer::new(), Pacer::new()])[which]
            .applied();
    }

    /// Never waits. A full or missing inbox drops the frame.
    fn forward(&self, from: &Key, frame: Bytes) {
        let Some((to, _)) = relay::parse(&frame) else {
            return;
        };
        crate::passed_on::add(frame.len());
        let Some(inbox) = self
            .relays
            .lock()
            .unwrap()
            .by_key
            .get(&to)
            .map(|(_, inbox)| inbox.clone())
        else {
            return;
        };
        let mut frame = Vec::from(frame);
        relay::set_key(&mut frame, from);
        inbox.push(Bytes::from(frame));
    }

    /// `None` if the node no longer exists
    async fn netmap_for(&self, node_id: i64) -> Result<Option<NetMap>> {
        let now = crate::db::now_unix();
        let (mesh_cidr, nodes) = self.db.all_nodes_with_mesh();
        let routers = self.routers(&nodes, now);
        let online = self.online.lock().unwrap().clone();
        let exits = self.exit_nodes.lock().unwrap().clone();
        let peer_relays = self.peer_relays.lock().unwrap().clone();
        let wireguard_online = self.wireguard_online.lock().unwrap().clone();
        let (groups, acl) = self.db.access();
        let access = crate::acl::Access {
            groups: &groups,
            policy: acl.as_ref(),
        };
        let Some(me) = nodes.iter().find(|n| n.id == node_id) else {
            return Ok(None);
        };
        let expired = me.expired(now);
        fn member(n: &NodeRow) -> crate::acl::Member<'_> {
            crate::acl::Member {
                id: n.id,
                tags: &n.tags,
                groups: &n.groups,
            }
        }
        let view = |viewer: &NodeRow, peer: &NodeRow| access.view(&member(viewer), &member(peer));
        // Through which router a device gets to a network: the oldest that it
        // has full access to or is itself, so the choice does not flap
        let router_for = |of: &NodeRow, net: &Ipv4Net| {
            let open = |id: &i64| {
                let router = nodes.iter().find(|n| n.id == *id);
                *id == of.id || router.is_some_and(|r| view(of, r).is_some_and(|v| v.to_all))
            };
            let mut routers = routers.iter().filter(|(_, nets)| nets.contains(net));
            routers.find(|(id, _)| open(id)).map(|(id, _)| *id)
        };
        // A router is told to pass on a network that somebody gets to through
        // it, and then needs no other one for it. Plain WireGuard devices get
        // to no networks.
        let mut routes_of: HashMap<i64, Vec<Ipv4Net>> = HashMap::new();
        for net in routers.values().flatten().collect::<BTreeSet<_>>() {
            let offers = routers.get(&node_id).is_some_and(|n| n.contains(net));
            let mut others = nodes.iter().filter(|n| n.via.is_none() && !n.expired(now));
            let router = if offers && others.any(|n| router_for(n, net) == Some(node_id)) {
                Some(node_id)
            } else {
                router_for(me, net)
            };
            if let Some(id) = router {
                routes_of.entry(id).or_default().push(*net);
            }
        }
        let is_mine = |n: &NodeRow| n.groups.contains(&retail_proto::group::MINE);
        let to_node = |n: &NodeRow, v: crate::acl::View| Node {
            online: online.contains_key(&n.id) || wireguard_online.contains(&n.id),
            exit_node: v.to_exit_node && exits.contains(&n.id) && online.contains_key(&n.id),
            id: n.id,
            hostname: n.hostname.clone(),
            os: n.os.clone(),
            node_key: n.node_key,
            ip: n.ip,
            endpoints: n.endpoints.clone(),
            dns_name: n.dns_name.clone(),
            accept: v.accept,
            no_files: !v.files,
            no_exit: !v.exit_node,
            refuses_files: !v.to_files,
            ssh: v.ssh,
            takes_ssh: v.to_ssh,
            own: is_mine(me) && is_mine(n),
            routes: routes_of.get(&n.id).cloned().unwrap_or_default(),
            // For waking it up, which is not for those who may only answer it
            lan: if v.to_any { n.lan.clone() } else { Vec::new() },
            // Whoever relays sees who talks to whom, and can lose it on the
            // way: only the administrator's own devices do
            relay: peer_relays.contains(&n.id) && online.contains_key(&n.id) && is_mine(n),
            via: n.via,
            takes: Vec::new(),
        };
        let phones: Vec<&NodeRow> = nodes
            .iter()
            .filter(|n| n.via.is_some() && !n.expired(now))
            .collect();
        // The hosting device passes on what plain WireGuard devices say to
        // the others, so it needs a tunnel to both sides, whatever the rules
        // let itself do
        let carries = |a: &NodeRow, b: &NodeRow| {
            b.via == Some(a.node_key)
                || phones
                    .iter()
                    .any(|p| p.via == Some(a.node_key) && p.id != b.id && view(p, b).is_some())
        };
        // Devices that may not talk either way do not see each other at all,
        // and one whose key expired sees and is seen by nobody
        let peers = nodes
            .iter()
            .filter(|n| n.id != node_id && !expired && !n.expired(now))
            .filter_map(|n| {
                let v = view(me, n).or_else(|| {
                    (carries(me, n) || carries(n, me))
                        .then(|| access.carrier(&member(me), &member(n)))
                })?;
                let mut node = to_node(n, v);
                if n.via == Some(me.node_key) {
                    for o in nodes.iter().filter(|o| o.id != n.id && !o.expired(now)) {
                        let Some(accept) = view(n, o).map(|v| v.accept) else {
                            continue;
                        };
                        match node.takes.iter_mut().find(|t| t.accept == accept) {
                            Some(t) => t.ips.push(o.ip),
                            None => node.takes.push(retail_proto::api::Takes {
                                ips: vec![o.ip],
                                accept,
                            }),
                        }
                    }
                }
                Some(node)
            })
            .collect();
        Ok(Some(NetMap {
            self_node: to_node(
                me,
                crate::acl::View {
                    accept: retail_proto::acl::Accept::All,
                    files: true,
                    exit_node: true,
                    ssh: false,
                    to_all: true,
                    to_any: true,
                    to_files: true,
                    to_exit_node: true,
                    to_ssh: false,
                },
            ),
            mesh_cidr,
            peers,
            stun_servers: self.stun_servers.lock().unwrap().clone(),
            helper: self.db.helper_device() == Some(node_id) && !expired,
            expires_at: me.expires_at,
            expired,
            server_addrs: self.server_addrs.lock().unwrap().clone(),
            server_fronts: self.server_fronts.lock().unwrap().clone(),
            manage: (self.managers.lock().unwrap().as_ref())
                .filter(|(at, ids)| !expired && *at.ip() != me.ip && ids.contains(&node_id))
                .map(|(at, _)| *at),
        }))
    }
}

/// A request's body is read whole before anything is known of who sent it. A
/// registration has less than 1 KiB.
const MAX_BODY: usize = 16 * 1024;

pub fn router(state: AppState) -> Router {
    let chunks = DefaultBodyLimit::max(crate::tunnel::MAX_MESSAGE);
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/api/v1/register", post(register))
        .route("/api/v1/poll", get(poll))
        .route("/api/v1/tunnel", get(crate::tunnel::websocket))
        .route("/api/v1/tunnel/poll", post(crate::tunnel::poll_open))
        .route(
            "/api/v1/tunnel/poll/{id}",
            get(crate::tunnel::poll_down)
                .post(crate::tunnel::poll_up)
                .layer(chunks),
        )
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(state)
}

impl AppState {
    pub(crate) fn polls(&self) -> &Mutex<HashMap<String, Arc<crate::tunnel::PollSession>>> {
        &self.polls
    }
}

/// Plain HTTP connections only reach the tunnel endpoints
fn insecure(peer: &crate::tls::PeerAddr) -> Option<Response> {
    (!peer.1).then(|| api_error(StatusCode::FORBIDDEN, "use HTTPS"))
}

fn api_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (
        status,
        Json(ApiError {
            error: msg.into(),
            reason: None,
            detail: None,
        }),
    )
        .into_response()
}

async fn register(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<crate::tls::PeerAddr>,
    body: Bytes,
) -> Response {
    if let Some(r) = insecure(&peer) {
        return r;
    }
    // Parsed here so the check above comes first
    let Ok(req) = serde_json::from_slice::<RegisterRequest>(&body) else {
        return api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "malformed registration request",
        );
    };
    if !state.register_allowed(peer.0.ip()) {
        return api_error(
            StatusCode::TOO_MANY_REQUESTS,
            "too many attempts; try again in a minute",
        );
    }
    match state.db.register(&req).await {
        Ok(resp) => {
            tracing::info!(node_id = resp.node_id, ip = %resp.ip, hostname = %req.hostname, "node registered");
            state.notify();
            Json::<RegisterResponse>(resp).into_response()
        }
        Err(RegisterError::InvalidAuthKey) => api_error(
            StatusCode::UNAUTHORIZED,
            "invalid, used or expired auth key",
        ),
        Err(RegisterError::KeyInUse) => {
            let error =
                "this device key is registered already; only that device can register it again";
            let body = retail_proto::api::KeyInUse {
                error: error.into(),
                challenge: state.db.challenge(),
            };
            (StatusCode::CONFLICT, Json(body)).into_response()
        }
        Err(RegisterError::AddressSpaceExhausted) => {
            api_error(StatusCode::INSUFFICIENT_STORAGE, "no free addresses left")
        }
        Err(RegisterError::NetworkFull) => api_error(
            StatusCode::INSUFFICIENT_STORAGE,
            format!(
                "a network has at most {} devices; remove one first",
                crate::db::MAX_NODES
            ),
        ),
        Err(RegisterError::InviteFull) => api_error(
            StatusCode::FORBIDDEN,
            format!(
                "{} devices have joined with this invite, the most one is for; the administrator has to remove some of them or make an invite with another name",
                crate::db::MAX_PER_INVITE
            ),
        ),
        Err(RegisterError::ClientUpgradeRequired) => {
            api_error(StatusCode::UPGRADE_REQUIRED, CLIENT_UPGRADE)
        }
        Err(RegisterError::Internal(e)) => {
            tracing::error!("register failed: {e:#}");
            api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
}

async fn poll(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<crate::tls::PeerAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if let Some(r) = insecure(&peer) {
        return r;
    }
    let Some(token) = bearer(&headers) else {
        return api_error(StatusCode::UNAUTHORIZED, "missing bearer token");
    };
    let node_id = match state.db.node_id_by_token(token).await {
        Ok(Some(id)) => id,
        Ok(None) => return api_error(StatusCode::UNAUTHORIZED, "unknown token"),
        Err(e) => {
            tracing::error!("token lookup failed: {e:#}");
            return api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    };
    let configurable_mesh = headers.get(CAPABILITY_HEADER).is_some_and(|h| h == "1");
    if !configurable_mesh && state.db.mesh_cidr() != DEFAULT_CIDR {
        return api_error(StatusCode::UPGRADE_REQUIRED, CLIENT_UPGRADE);
    }
    let ws = ws
        .max_message_size(MAX_CLIENT_MESSAGE)
        .max_frame_size(MAX_CLIENT_MESSAGE)
        .read_buffer_size(16 * 1024)
        // Straight to TLS: what waits here waits in front of small frames
        .write_buffer_size(0)
        // One message must fit whole, or the connection ends
        .max_write_buffer_size(MAX_NETMAP + 1024);
    ws.on_upgrade(move |socket| async move {
        state.online_changed(node_id, 1).await;
        tracing::info!(node_id, "node connected");
        if let Err(e) = serve_node(&state, node_id, socket, configurable_mesh, peer.2).await {
            tracing::debug!(node_id, "poll connection ended: {e:#}");
        }
        state.online_changed(node_id, -1).await;
        tracing::info!(node_id, "node disconnected");
    })
}

async fn serve_node(
    state: &AppState,
    node_id: i64,
    socket: WebSocket,
    configurable_mesh: bool,
    slot: crate::slots::Slot,
) -> Result<()> {
    let key = state
        .db
        .all_nodes()
        .await?
        .into_iter()
        .find(|n| n.id == node_id)
        .map(|n| n.node_key);
    let Some(key) = key else { return Ok(()) };
    let conn = state.next_conn.fetch_add(1, Ordering::Relaxed);
    let (inbox, outbox) = relay_queue();
    let (close, closed) = oneshot::channel();
    {
        let mut relays = state.relays.lock().unwrap();
        relays.by_key.insert(key, (conn, inbox));
        let all = relays.of_node.entry(node_id).or_default();
        all.push_back((conn, close));
        if all.len() > MAX_PER_NODE {
            all.pop_front();
        }
    }
    // A known device, counted here from now on: its connection may stay as
    // long as it likes
    slot.release();
    let result = tokio::select! {
        r = serve_connection(state, node_id, key, socket, outbox, configurable_mesh) => r,
        _ = closed => Ok(()),
    };
    let mut relays = state.relays.lock().unwrap();
    if let Some(all) = relays.of_node.get_mut(&node_id) {
        all.retain(|(c, _)| *c != conn);
        if all.is_empty() {
            relays.of_node.remove(&node_id);
        }
    }
    if relays.by_key.get(&key).is_some_and(|(c, _)| *c == conn) {
        relays.by_key.remove(&key);
        // The exit node and route offers end with the node's newest connection
        state.exit_nodes.lock().unwrap().remove(&node_id);
        state.peer_relays.lock().unwrap().remove(&node_id);
        state.offered_routes.lock().unwrap().remove(&node_id);
        // So does a helper node on it
        if state
            .helper_codes
            .lock()
            .unwrap()
            .remove(&node_id)
            .is_some()
        {
            state.refresh_helper_code();
        }
    }
    result
}

/// What a device has said and is not done yet
#[derive(Default)]
struct Pending {
    endpoints: Option<Vec<std::net::SocketAddr>>,
    /// Exit node, routes, network ports, relays for others
    hostinfo: Option<(bool, Vec<Ipv4Net>, Vec<retail_proto::api::LanPort>, bool)>,
}

/// Takes what a device has sent. Says whether its connection is over.
fn heard(
    state: &AppState,
    node_id: i64,
    key: &Key,
    blocked: bool,
    msg: Option<Result<Message, axum::Error>>,
    pending: &mut Pending,
) -> Result<bool> {
    match msg {
        Some(Ok(Message::Text(text))) => match serde_json::from_str::<ClientMessage>(&text) {
            Ok(ClientMessage::Endpoints { mut endpoints }) => {
                endpoints.truncate(MAX_ENDPOINTS);
                pending.endpoints = Some(endpoints);
            }
            Ok(ClientMessage::Hostinfo {
                exit_node,
                routes,
                lan,
                relay,
            }) => {
                pending.hostinfo = Some((exit_node, routes, lan, relay));
            }
            Ok(ClientMessage::HelperCode { code }) => {
                // A device whose key expired is no longer the helper
                let code = if blocked { None } else { code };
                // Any device can say this, as often as it likes: only the
                // chosen one's is worth a line in the log
                if state.db.helper_device() == Some(node_id) {
                    tracing::info!(node_id, ready = code.is_some(), "helper device reported");
                }
                {
                    let mut codes = state.helper_codes.lock().unwrap();
                    match code {
                        Some(c) if c.len() < 4096 => codes.insert(node_id, c),
                        _ => codes.remove(&node_id),
                    };
                }
                state.refresh_helper_code();
            }
            // Quoted, since it can hold what the device wrote
            Err(e) => tracing::debug!(node_id, error = ?e.to_string(), "bad client message"),
        },
        Some(Ok(Message::Binary(frame))) if !blocked => state.forward(key, frame),
        Some(Ok(Message::Pong(p))) => {
            // Regular pings carry nothing
            if let Ok(r) = <[u8; 8]>::try_from(&p[..]) {
                state.db.told(node_id, i64::from_be_bytes(r));
            }
        }
        Some(Ok(Message::Close(_))) | None => return Ok(true),
        Some(Ok(_)) => {}
        Some(Err(e)) => return Err(e.into()),
    }
    Ok(false)
}

/// Does `work` and still takes what the device sends meanwhile: on a slow line
/// that can be long. Says whether its connection is over.
async fn while_hearing<M>(
    work: impl Future<Output = Result<()>>,
    rx: &mut (impl futures_util::Stream<Item = M> + Unpin),
    mut heard: impl FnMut(Option<M>) -> Result<bool>,
) -> Result<bool> {
    let mut work = std::pin::pin!(work);
    loop {
        tokio::select! {
            biased;
            done = &mut work => return done.map(|()| false),
            msg = rx.next() => {
                if heard(msg)? {
                    return Ok(true);
                }
            }
        }
    }
}

async fn serve_connection(
    state: &AppState,
    node_id: i64,
    key: Key,
    socket: WebSocket,
    mut outbox: Outbox,
    configurable_mesh: bool,
) -> Result<()> {
    let mut changes = state.changes.subscribe();
    let mut shutdown = state.shutdown.subscribe();
    let (mut tx, mut rx) = socket.split();
    let limits = state.limits;
    let mut ping = tokio::time::interval(limits.ping);
    let mut last_in = tokio::time::Instant::now();
    // Of the last netmap, only what tells it from the next: in a large
    // network they are long, and there is one for every connection
    let hasher = std::hash::RandomState::new();
    let mut last_sent: Option<u64> = None;
    let mut next_netmap = last_in;
    // An expired node may not relay to anyone, cause netmap rounds or act as helper
    let mut blocked = true;
    let mut pending = Pending::default();
    const ENDPOINTS: usize = 0;
    const HOSTINFO: usize = 1;
    // Send the first netmap immediately
    changes.mark_changed();

    loop {
        let (endpoints_due, hostinfo_due) = (
            state.pace_due(node_id, ENDPOINTS),
            state.pace_due(node_id, HOSTINFO),
        );
        tokio::select! {
            biased;
            changed = async {
                if next_netmap > tokio::time::Instant::now() {
                    tokio::time::sleep_until(next_netmap).await;
                }
                changes.changed().await
            } => {
                changed?;
                // Read before the netmap, which then has that removal in it
                let removal = state.db.untold(node_id);
                let Some(nm) = state.netmap_for(node_id).await? else {
                    tracing::info!(node_id, "node was deleted; closing its connection");
                    let _ = limits.send(tx.send(Message::Close(None))).await;
                    return Ok(());
                };
                if !configurable_mesh && nm.mesh_cidr != DEFAULT_CIDR {
                    let _ = limits.send(tx.send(Message::Close(Some(CloseFrame {
                        code: close_code::POLICY,
                        reason: CLIENT_UPGRADE.into(),
                    })))).await;
                    return Ok(());
                }
                blocked = nm.expired;
                // Expiry ends the helper role here, without relying on the device to withdraw
                if blocked && state.helper_codes.lock().unwrap().remove(&node_id).is_some() {
                    state.refresh_helper_code();
                }
                let json = serde_json::to_string(&ServerMessage::NetMap(nm))?;
                let (len, hash) = (json.len(), hasher.hash_one(&json));
                if len > MAX_NETMAP {
                    // It would end the connection, and every one after it
                    tracing::error!(node_id, len, "the network is too large for this device's list");
                } else if last_sent != Some(hash) {
                    let sent = limits.send_long(len, tx.send(Message::Text(json.into())));
                    let over = while_hearing(sent, &mut rx, |msg| {
                        last_in = tokio::time::Instant::now();
                        heard(state, node_id, &key, blocked, msg, &mut pending)
                    });
                    if over.await? {
                        return Ok(());
                    }
                    last_sent = Some(hash);
                    next_netmap = tokio::time::Instant::now() + netmap_gap(len);
                }
                // The answer to this ping says the device has read the netmap
                if let Some(r) = removal
                    && last_sent == Some(hash)
                {
                    let ping = Message::Ping(r.to_be_bytes().to_vec().into());
                    limits.send(tx.send(ping)).await?;
                }
            }
            // Ahead of the socket so a busy relay cannot starve it
            _ = tokio::time::sleep_until(endpoints_due), if pending.endpoints.is_some() => {
                // Another connection of this node may have used the slot meanwhile
                if state.pace_due(node_id, ENDPOINTS) > tokio::time::Instant::now() {
                    continue;
                }
                let endpoints = pending.endpoints.take().unwrap_or_default();
                state.paced(node_id, ENDPOINTS);
                if state.db.set_endpoints(node_id, &endpoints).await? && !blocked {
                    tracing::debug!(node_id, ?endpoints, "endpoints updated");
                    state.notify();
                }
            }
            // An expired node offers nothing and causes no netmap rounds, but
            // says only once what it offers, so that waits until it is renewed
            _ = tokio::time::sleep_until(hostinfo_due), if pending.hostinfo.is_some() && !blocked => {
                if state.pace_due(node_id, HOSTINFO) > tokio::time::Instant::now() {
                    continue;
                }
                let (exit_node, mut routes, lan, relay) = pending.hostinfo.take().unwrap_or_default();
                state.paced(node_id, HOSTINFO);
                let mut changed = {
                    let mut exits = state.exit_nodes.lock().unwrap();
                    if exit_node { exits.insert(node_id) } else { exits.remove(&node_id) }
                };
                if changed {
                    tracing::info!(node_id, exit_node, "exit node offer changed");
                }
                let relay_changed = {
                    let mut relays = state.peer_relays.lock().unwrap();
                    if relay { relays.insert(node_id) } else { relays.remove(&node_id) }
                };
                if relay_changed {
                    tracing::info!(node_id, relay, "relay offer changed");
                    changed = true;
                }
                // Kept while it is off; one with no local network keeps its last
                if !lan.is_empty() && state.db.set_lan(node_id, &lan)? {
                    changed = true;
                }
                let cidr = state.db.mesh_cidr();
                routes.retain(|r| r.check_route_for(cidr).is_ok());
                routes.sort();
                routes.dedup();
                routes.truncate(retail_proto::route::MAX_ROUTES);
                {
                    let mut offered = state.offered_routes.lock().unwrap();
                    let before = offered.get(&node_id).cloned().unwrap_or_default();
                    if before != routes {
                        tracing::info!(node_id, ?routes, "routes offered");
                        changed = true;
                        if routes.is_empty() { offered.remove(&node_id) } else { offered.insert(node_id, routes) };
                    }
                }
                if changed {
                    state.notify();
                }
            }
            msg = rx.next() => {
                last_in = tokio::time::Instant::now();
                if heard(state, node_id, &key, blocked, msg, &mut pending)? {
                    return Ok(());
                }
            }
            // After the socket: what waits there is a word from it
            _ = tokio::time::sleep_until(last_in + limits.silent) => {
                tracing::debug!(node_id, "no word from it for {:?}", limits.silent);
                return Ok(());
            }
            Some(first) = outbox.recv() => {
                // Frames already queued go out with it, flushed together
                let batch = async {
                    let mut bytes = first.len();
                    limits.send(tx.feed(Message::Binary(first))).await?;
                    while bytes < RELAY_BATCH_BYTES {
                        // Taken from the queue only then, as a small one may
                        // have come that goes first
                        limits.send(tx.flush()).await?;
                        let Some(next) = outbox.try_recv() else { break };
                        bytes += next.len();
                        limits.send(tx.feed(Message::Binary(next))).await?;
                    }
                    limits.send(tx.flush()).await
                };
                let over = while_hearing(batch, &mut rx, |msg| {
                    last_in = tokio::time::Instant::now();
                    heard(state, node_id, &key, blocked, msg, &mut pending)
                });
                if over.await? {
                    return Ok(());
                }
            }
            Ok(()) = shutdown.changed() => {
                let stopping = *shutdown.borrow_and_update();
                if stopping {
                    let _ = limits.send(tx.send(Message::Close(None))).await;
                    return Ok(());
                }
            }
            _ = ping.tick() => {
                limits.send(tx.send(Message::Ping(Vec::new().into()))).await?;
                state.db.touch(node_id).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn frame(from: u8) -> Bytes {
        let mut f = Vec::new();
        relay::begin(&Key([from; 32]), &mut f);
        relay::push(&mut f, &[0; 100]);
        Bytes::from(f)
    }

    #[test]
    fn one_sender_cannot_fill_a_relay_inbox() {
        let (inbox, mut outbox) = relay_queue();
        for _ in 0..RELAY_QUEUE * 2 {
            inbox.push(frame(1));
        }
        inbox.push(frame(2));
        let got: Vec<Bytes> = std::iter::from_fn(|| outbox.try_recv()).collect();
        assert_eq!(got.len(), RELAY_PER_SENDER + 1);
        assert_eq!(share_of(got.last().unwrap()).unwrap().1, Key([2; 32]));
        // What was taken out makes room again
        inbox.push(frame(1));
        assert!(outbox.try_recv().is_some());
        assert!(outbox.held.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn only_devices_that_may_manage_hear_where() {
        let s = Served::new(Limits::default()).await;
        let id = s.node.node_id;
        let told = async || s.state.netmap_for(id).await.unwrap().unwrap().manage;
        let at = |ip: std::net::Ipv4Addr| std::net::SocketAddrV4::new(ip, 41180);
        let host = "100.64.0.9".parse().unwrap();
        assert_eq!(told().await, None);
        s.state.set_managers(Some((at(host), vec![id + 1])));
        assert_eq!(told().await, None, "another device may");
        s.state.set_managers(Some((at(host), vec![id])));
        assert_eq!(told().await, Some(at(host)));
        s.state.set_managers(Some((at(s.node.ip), vec![id])));
        assert_eq!(told().await, None, "it hosts the network itself");
        s.state.set_managers(None);
        assert_eq!(told().await, None);
    }

    /// A server with one device
    struct Served {
        state: AppState,
        node: RegisterResponse,
        addr: std::net::SocketAddr,
        path: std::path::PathBuf,
        task: tokio::task::JoinHandle<std::io::Result<()>>,
    }

    impl Drop for Served {
        fn drop(&mut self) {
            self.task.abort();
            let _ = std::fs::remove_file(&self.path);
        }
    }

    impl Served {
        async fn new(limits: Limits) -> Self {
            let path = std::env::temp_dir().join(format!(
                "retail-served-{}.json",
                rand::RngCore::next_u64(&mut rand::rngs::OsRng)
            ));
            let db = crate::db::Db::open(&path).await.unwrap();
            let mut state = AppState::new(db, Vec::new());
            state.limits = limits;
            let (long, mine) = (Duration::from_secs(60), [retail_proto::group::MINE]);
            let code = (state.db.create_preauth(false, long, &mine)).await.unwrap();
            let req = RegisterRequest {
                auth_key: code,
                node_key: Key([1; 32]),
                hostname: "n1".into(),
                os: "linux".into(),
                token: None,
                key_proof: None,
                configurable_mesh: true,
            };
            let node = state.db.register(&req).await.unwrap();
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = l.local_addr().unwrap();
            let app = router(state.clone());
            let app = app.into_make_service_with_connect_info::<crate::tls::PeerAddr>();
            let task = tokio::spawn(async move { axum::serve(l, app).await });
            Served {
                state,
                node,
                addr,
                path,
                task,
            }
        }

        /// The device's connection
        async fn poll(&self) -> tokio::net::TcpStream {
            let mut tcp = tokio::net::TcpStream::connect(self.addr).await.unwrap();
            let hello = format!(
                "GET /api/v1/poll HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\n\
                 Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
                 Sec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\n\
                 Authorization: Bearer {}\r\n{CAPABILITY_HEADER}: 1\r\n\r\n",
                self.node.token
            );
            tcp.write_all(hello.as_bytes()).await.unwrap();
            let mut first = [0; 12];
            tcp.read_exact(&mut first).await.unwrap();
            assert_eq!(&first, b"HTTP/1.1 101");
            tcp
        }
    }

    /// One token holds a few connections, the newest ones, however many it opens
    #[tokio::test]
    async fn one_device_has_few_connections() {
        let served = Served::new(Limits::default()).await;
        let mut all = Vec::new();
        for _ in 0..MAX_PER_NODE * 3 {
            all.push(served.poll().await);
        }
        let newest = all.split_off(all.len() - MAX_PER_NODE);
        for mut old in all {
            // Closed: all it was sent, and then the end
            let mut rest = Vec::new();
            let end = old.read_to_end(&mut rest);
            let end = tokio::time::timeout(Duration::from_secs(10), end).await;
            assert!(end.is_ok(), "still open");
        }
        assert!(served.state.is_online(served.node.node_id));
        let held = |s: &AppState| {
            s.relays
                .lock()
                .unwrap()
                .of_node
                .values()
                .next()
                .map(VecDeque::len)
        };
        assert_eq!(held(&served.state), Some(MAX_PER_NODE));
        drop(newest);
        let start = Instant::now();
        while held(&served.state).is_some() || served.state.is_online(served.node.node_id) {
            assert!(start.elapsed() < Duration::from_secs(10), "never let go");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The more devices there are, the longer the list each gets. If the
    /// longest did not fit, none of them could stay connected: anyone with a
    /// reusable invite could then cut the whole network off
    #[tokio::test]
    async fn the_list_of_a_full_network_still_goes_out() {
        let served = Served::new(Limits::default()).await;
        let (state, me) = (&served.state, served.node.node_id);
        let long = Duration::from_secs(60);
        let guests = [retail_proto::group::GUESTS];
        let mut codes = Vec::new();
        for _ in 0..4 {
            codes.push(state.db.create_preauth(true, long, &guests).await.unwrap());
        }
        let endpoints: Vec<std::net::SocketAddr> = (0..MAX_ENDPOINTS as u16)
            .map(|i| {
                let ip = std::net::Ipv6Addr::from(u128::MAX - u128::from(i));
                std::net::SocketAddr::from((ip, 65535 - i))
            })
            .collect();
        let lan: Vec<_> = (0..retail_proto::api::LanPort::MAX as u8)
            .map(|i| retail_proto::api::LanPort {
                mac: [254, 255, 255, 255, 255, 255 - i],
                addr: std::net::Ipv4Addr::new(192, 168, 100 + i, 200),
                prefix: 24,
            })
            .collect();
        let join = async |i: usize| {
            let mut node_key = [2; 32];
            node_key[..8].copy_from_slice(&(i as u64).to_be_bytes());
            let req = RegisterRequest {
                auth_key: codes[i / crate::db::MAX_PER_INVITE].clone(),
                node_key: Key(node_key),
                hostname: "x".repeat(63),
                os: "a".repeat(16),
                token: None,
                key_proof: None,
                configurable_mesh: true,
            };
            state.db.register(&req).await
        };
        let list = async || {
            let nm = state.netmap_for(me).await.unwrap().unwrap();
            serde_json::to_string(&ServerMessage::NetMap(nm)).unwrap()
        };
        let alone = list().await.len();
        let some = 310;
        for i in 0..some {
            let id = join(i).await.unwrap().node_id;
            state.db.set_endpoints(id, &endpoints).await.unwrap();
            state.db.set_lan(id, &lan).unwrap();
        }
        let sent = list().await;
        assert!(sent.len() > 512 * 1024, "{}", sent.len());
        let each = (sent.len() - alone).div_ceil(some);
        // The hosting device also gets what each phone takes from the others
        // (`Node.takes`), here under ten different access rules. More than
        // that is kept from ending the connection where it is sent.
        let ip = "\"100.100.100.100\",".len();
        let rules = 10 * 200;
        let phones = crate::db::MAX_WIREGUARD * (ip * crate::db::MAX_NODES + rules);
        let most = each * crate::db::MAX_NODES + phones;
        assert!(most < MAX_NETMAP, "{each} {phones}");

        let mut tcp = served.poll().await;
        let (mut got, mut buf) = (0, vec![0; 64 * 1024]);
        while got < sent.len() {
            let read = tokio::time::timeout(Duration::from_secs(10), tcp.read(&mut buf));
            let n = read.await.expect("nothing more came").unwrap();
            assert!(n > 0, "cut off after {got} of {}", sent.len());
            got += n;
        }
        assert!(state.is_online(me));
    }

    /// Changes one after the other do not fill the line with netmaps, and the
    /// last of them arrives all the same
    #[tokio::test]
    async fn long_netmaps_are_spaced_out() {
        assert!(
            netmap_gap(2000) < Duration::from_millis(10),
            "a few devices"
        );
        assert_eq!(netmap_gap(MAX_NETMAP), Duration::from_secs(5));
        let served = Served::new(Limits::default()).await;
        let (state, me) = (&served.state, served.node.node_id);
        let long = Duration::from_secs(60);
        let mine = [retail_proto::group::MINE];
        let code = state.db.create_preauth(true, long, &mine).await.unwrap();
        let mut last = 0;
        for i in 0..90u8 {
            let req = RegisterRequest {
                auth_key: code.clone(),
                node_key: Key([100 + i; 32]),
                hostname: "x".repeat(63),
                os: "linux".into(),
                token: None,
                key_proof: None,
                configurable_mesh: true,
            };
            last = state.db.register(&req).await.unwrap().node_id;
        }
        let nm = state.netmap_for(me).await.unwrap().unwrap();
        let len = serde_json::to_string(&ServerMessage::NetMap(nm))
            .unwrap()
            .len();
        let mut tcp = served.poll().await;
        let reader = tokio::spawn(async move {
            let (mut got, mut buf) = (Vec::new(), vec![0; 64 * 1024]);
            while let Ok(n) = tcp.read(&mut buf).await
                && n > 0
            {
                got.extend_from_slice(&buf[..n]);
                if got
                    .windows(12)
                    .rev()
                    .take(n + 12)
                    .any(|w| w == b"10.9.8.7:999")
                {
                    break;
                }
            }
            got.len()
        });
        let start = Instant::now();
        let mut port = 1000;
        while start.elapsed() < Duration::from_secs(1) {
            port += 1;
            let at = std::net::SocketAddr::from(([10, 9, 8, 6], port));
            state.db.set_endpoints(last, &[at]).await.unwrap();
            state.notify();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let at = std::net::SocketAddr::from(([10, 9, 8, 7], 999));
        state.db.set_endpoints(last, &[at]).await.unwrap();
        state.notify();
        let got = tokio::time::timeout(Duration::from_secs(10), reader).await;
        let got = got.expect("the last change did not come").unwrap();
        let most = start.elapsed().as_secs_f64() / netmap_gap(len).as_secs_f64() + 2.0;
        assert!((got as f64) < most * (len as f64 + 200.0), "{got} of {len}");
        assert!(port > 1050, "{port}: there was little to hold back");
    }

    /// Nobody makes the server keep more of a request than it can need
    #[tokio::test]
    async fn long_requests_are_refused_early() {
        let served = Served::new(Limits::default()).await;
        let tunnel = crate::tunnel::MAX_MESSAGE;
        for (path, max) in [("register", MAX_BODY), ("tunnel/poll/0", tunnel)] {
            for (sent, status) in [(max, "4"), (max + 1, "HTTP/1.1 413")] {
                let mut tcp = tokio::net::TcpStream::connect(served.addr).await.unwrap();
                // More is announced than comes, unless it is allowed
                let all = if sent > max { 2_000_000 } else { sent };
                let head = format!(
                    "POST /api/v1/{path} HTTP/1.1\r\nHost: x\r\nContent-Length: {all}\r\n\r\n"
                );
                tcp.write_all(head.as_bytes()).await.unwrap();
                tcp.write_all(&vec![b' '; sent]).await.unwrap();
                let mut answer = [0; 12];
                let read = tcp.read_exact(&mut answer);
                let read = tokio::time::timeout(Duration::from_secs(10), read).await;
                read.expect("it waits for more").unwrap();
                let answer = String::from_utf8_lossy(&answer).into_owned();
                assert_eq!(
                    answer.ends_with("413"),
                    sent > max,
                    "{path} {sent}: {answer}"
                );
                assert!(answer.contains(status), "{path} {sent}: {answer}");
            }
        }
    }

    /// A device that is gone without a word, as one that is switched off is,
    /// does not look online for long, nor does what is sent to it pile up
    #[tokio::test]
    async fn a_silent_device_is_let_go() {
        let ms = Duration::from_millis;
        let long = Duration::from_secs(60);
        for (silent, send, busy) in [(ms(700), long, false), (long, ms(300), true)] {
            let ping = ms(200);
            let served = Served::new(Limits { ping, silent, send }).await;
            let (state, node) = (&served.state, &served.node);
            let mut tcp = served.poll().await;
            let start = Instant::now();
            while !state.is_online(node.node_id) {
                assert!(start.elapsed() < long, "never online");
                tokio::time::sleep(ms(5)).await;
            }
            // A word now and then keeps it: an empty ping, masked with zeros
            for _ in 0..if busy { 0 } else { 6 } {
                tcp.write_all(&[0x89, 0x80, 0, 0, 0, 0]).await.unwrap();
                tokio::time::sleep(ms(200)).await;
                assert!(state.is_online(node.node_id));
            }
            let start = Instant::now();
            while state.is_online(node.node_id) {
                assert!(start.elapsed() < Duration::from_secs(10), "{busy}: online");
                let mut f = Vec::new();
                relay::begin(&Key([1; 32]), &mut f);
                relay::push(&mut f, &[0; 30_000]);
                if busy {
                    state.forward(&Key([2; 32]), Bytes::from(f));
                }
                tokio::time::sleep(ms(1)).await;
            }
            assert!(start.elapsed() > ms(250), "{busy}: too soon");
        }
    }

    #[tokio::test]
    async fn a_second_connection_shares_the_node_pace() {
        let path = std::env::temp_dir().join(format!(
            "retail-pace-{}.json",
            rand::RngCore::next_u64(&mut rand::rngs::OsRng)
        ));
        let state = AppState::new(crate::db::Db::open(&path).await.unwrap(), Vec::new());
        assert!(state.set_online(7, 1));
        assert!(!state.set_online(7, 1), "a second connection is no news");
        assert!(!state.set_online(7, -1));
        assert!(state.set_online(7, -1));
        // A removed device leaves nothing behind
        state.paced(8, 0);
        state.forget_gone(&[7].into());
        assert!(!state.pacers.lock().unwrap().contains_key(&8));
        for _ in 0..ENDPOINTS_BURST {
            assert!(state.pace_due(7, 1) <= tokio::time::Instant::now());
            state.paced(7, 1);
        }
        assert!(
            state.pace_due(7, 1) > tokio::time::Instant::now(),
            "every connection of node 7 waits now"
        );
        assert!(state.pace_due(7, 0) <= tokio::time::Instant::now());
        let _ = std::fs::remove_file(path);
    }

    /// A phone shows up for the others through the hosting device, which is
    /// told the phone's own rules and gets a tunnel to whoever may talk to it
    #[tokio::test]
    async fn plain_wireguard_devices_go_through_the_host() {
        use retail_proto::acl::{Accept, AclPolicy, AclRule};
        use retail_proto::group::MINE;
        let path = std::env::temp_dir().join(format!(
            "retail-wg-{}.json",
            rand::RngCore::next_u64(&mut rand::rngs::OsRng)
        ));
        let db = crate::db::Db::open(&path).await.unwrap();
        let state = AppState::new(db, Vec::new());
        let invite = state
            .db
            .create_preauth(true, Duration::from_secs(60), &[MINE])
            .await
            .unwrap();
        let mut ids = Vec::new();
        for n in 1..=3u8 {
            let req = retail_proto::api::RegisterRequest {
                auth_key: invite.clone(),
                node_key: Key([n; 32]),
                hostname: format!("n{n}"),
                os: "linux".into(),
                token: None,
                key_proof: None,
                configurable_mesh: true,
            };
            ids.push(state.db.register(&req).await.unwrap().node_id);
        }
        let (host, phone_key) = (Key([1; 32]), Key([9; 32]));
        assert!(
            state
                .db
                .set_wireguard(None, "x", phone_key, Key([8; 32]), &[MINE])
                .is_err(),
            "the host is not in the network"
        );
        let phone = state
            .db
            .set_wireguard(None, "My iPhone", phone_key, host, &[MINE])
            .unwrap();
        assert_eq!(
            (phone.hostname.as_str(), phone.os.as_str()),
            ("my-iphone", "wireguard")
        );
        // Names keep English letters and digits only
        let nameless = state
            .db
            .set_wireguard(None, "내 아이폰", Key([12; 32]), host, &[MINE]);
        assert!(nameless.is_err());
        let map = async |id| state.netmap_for(id).await.unwrap().unwrap();
        let find = |nm: &NetMap, id: i64| nm.peers.iter().find(|p| p.id == id).cloned();

        let at_host = find(&map(ids[0]).await, phone.id).unwrap();
        assert_eq!(at_host.takes.len(), 1, "the same rules for all");
        assert_eq!(at_host.takes[0].ips.len(), 3);
        let at_other = find(&map(ids[1]).await, phone.id).unwrap();
        assert_eq!((at_other.via, at_other.takes.len()), (Some(host), 0));
        assert!(!at_other.online);
        state.set_wireguard_online(&[phone_key]).await;
        assert!(find(&map(ids[1]).await, phone.id).unwrap().online);
        assert!(state.is_online(phone.id));

        // Only the phone may reach n2, and nobody else anybody
        let policy = AclPolicy {
            rules: vec![AclRule {
                from: vec![format!("id:{}", phone.id)],
                to: vec![format!("id:{}", ids[1])],
                ports: vec!["tcp:22".into()],
            }],
        };
        state.db.set_acl(Some(policy)).unwrap();
        let replies = Accept::Ports { ports: Vec::new() };
        let at_host = map(ids[0]).await;
        let p = find(&at_host, phone.id).unwrap();
        assert_eq!(p.accept, replies);
        assert_eq!(p.takes.len(), 1);
        assert_eq!(p.takes[0].ips, [find(&at_host, ids[1]).unwrap().ip]);
        assert_eq!(p.takes[0].accept, replies);
        assert_eq!(find(&at_host, ids[1]).unwrap().accept, replies);
        assert!(find(&at_host, ids[2]).is_none());
        let at_two = map(ids[1]).await;
        assert_eq!(find(&at_two, ids[0]).unwrap().accept, replies);
        assert!(matches!(find(&at_two, phone.id).unwrap().accept,
            Accept::Ports { ports } if ports.len() == 1));
        assert!(map(ids[2]).await.peers.is_empty());

        // A new configuration keeps the device and its address
        let again = state
            .db
            .set_wireguard(Some(phone.id), "", Key([10; 32]), host, &[MINE])
            .unwrap();
        assert_eq!((again.id, again.ip), (phone.id, phone.ip));
        assert_eq!(again.node_key, Key([10; 32]));
        assert!(
            state
                .db
                .set_wireguard(Some(ids[1]), "", Key([11; 32]), host, &[MINE])
                .is_err(),
            "only of such a device"
        );
        assert!(state.db.set_helper_device(Some(phone.id)).is_err());
        let _ = std::fs::remove_file(path);
    }
    #[tokio::test]
    async fn a_guest_gets_what_its_groups_allow_and_nothing_more() {
        use retail_proto::acl::Accept;
        use retail_proto::group::{GUESTS, Group, MINE};
        let path = std::env::temp_dir().join(format!(
            "retail-guest-{}.json",
            rand::RngCore::next_u64(&mut rand::rngs::OsRng)
        ));
        let db = crate::db::Db::open(&path).await.unwrap();
        let state = AppState::new(db, Vec::new());
        let mut ids = Vec::new();
        for (n, group) in [MINE, MINE, GUESTS, GUESTS].into_iter().enumerate() {
            let ttl = Duration::from_secs(60);
            let invite = state.db.create_preauth(false, ttl, &[group]).await.unwrap();
            let req = retail_proto::api::RegisterRequest {
                auth_key: invite,
                node_key: Key([n as u8 + 1; 32]),
                hostname: format!("n{n}"),
                os: "linux".into(),
                token: None,
                key_proof: None,
                configurable_mesh: true,
            };
            ids.push(state.db.register(&req).await.unwrap().node_id);
        }
        let (host, desk, guest, other) = (ids[0], ids[1], ids[2], ids[3]);
        let _ = state.set_online(host, 1);
        state.exit_nodes.lock().unwrap().insert(host);
        let peer = async |of: i64, id: i64| {
            let map = state.netmap_for(of).await.unwrap().unwrap();
            map.peers.into_iter().find(|p| p.id == id)
        };
        let replies = Accept::Ports { ports: Vec::new() };
        // Between the owner's devices nothing is held back
        let p = peer(desk, host).await.unwrap();
        assert!(p.accept == Accept::All && p.exit_node && !p.no_files && !p.no_exit);
        assert!(p.ssh && p.takes_ssh);
        // Only they are each other's own: a guest has none here
        let me = async |of: i64| state.netmap_for(of).await.unwrap().unwrap().self_node;
        assert!(p.own && me(desk).await.own && !me(guest).await.own);
        assert!(!peer(host, guest).await.unwrap().own);
        assert!(!peer(guest, host).await.unwrap().own);
        // Only the owner's devices relay for others, whoever offers it
        let _ = state.set_online(guest, 1);
        state.peer_relays.lock().unwrap().extend([host, guest]);
        assert!(peer(desk, host).await.unwrap().relay);
        assert!(!peer(desk, guest).await.unwrap().relay);
        // Where the host is at home is for those who may reach it
        let port = retail_proto::api::LanPort {
            addr: "192.168.0.5".parse().unwrap(),
            mac: [2, 0, 0, 0, 0, 1],
            prefix: 24,
        };
        state.db.set_lan(host, &[port]).unwrap();
        assert_eq!(peer(desk, host).await.unwrap().lan.len(), 1);
        assert!(peer(guest, host).await.unwrap().lan.is_empty());
        // A guest may only answer, and guests do not see each other
        let p = peer(host, guest).await.unwrap();
        assert!(p.accept == replies && p.no_files && p.no_exit && !p.refuses_files);
        assert!(!p.ssh && p.takes_ssh);
        let p = peer(guest, host).await.unwrap();
        assert!(p.refuses_files && !p.exit_node, "nothing to offer it");
        assert!(p.ssh && !p.takes_ssh);
        assert!(peer(guest, other).await.is_none());

        // Guests get to the host, and later out through it
        let mut guests = Group {
            files: true,
            ..Group::defaults().remove(1)
        };
        guests.reach.nodes = vec![host];
        state.db.set_group(guests.clone()).unwrap();
        let p = peer(host, guest).await.unwrap();
        assert!(p.accept == Accept::All && !p.no_files && p.no_exit);
        let p = peer(guest, host).await.unwrap();
        assert!(!p.exit_node && p.lan.len() == 1);
        assert_eq!(peer(desk, guest).await.unwrap().accept, replies);
        guests.exit_node = true;
        state.db.set_group(guests).unwrap();
        assert!(!peer(host, guest).await.unwrap().no_exit);
        assert!(peer(guest, host).await.unwrap().exit_node);

        // Those in a group made for it may ask the host for a terminal
        let mut helpers = Group {
            name: "Helpers".into(),
            ssh: true,
            ..Default::default()
        };
        helpers.reach.nodes = vec![host];
        let helpers = state.db.set_group(helpers).unwrap();
        state.db.set_node_groups(other, &[helpers]).unwrap();
        assert!(peer(host, other).await.unwrap().ssh);
        assert!(peer(other, host).await.unwrap().takes_ssh);
        assert!(!peer(desk, other).await.unwrap().ssh);
        assert!(!peer(other, desk).await.unwrap().takes_ssh);
        assert!(!peer(host, guest).await.unwrap().ssh);
        assert!(!peer(guest, host).await.unwrap().takes_ssh);

        // Two devices route the same network: the older one for the owner,
        // and for guests the one they get to
        let net: Ipv4Net = "192.168.1.0/24".parse().unwrap();
        for id in [host, desk] {
            let _ = state.set_online(id, 1);
            state.db.set_routes(id, &[net]).unwrap();
            state.offered_routes.lock().unwrap().insert(id, vec![net]);
        }
        let mut guests = Group::defaults().remove(1);
        guests.reach.nodes = vec![desk];
        state.db.set_group(guests).unwrap();
        state.db.set_node_groups(other, &[MINE]).unwrap();
        let routes = async |of, id| peer(of, id).await.unwrap().routes;
        assert_eq!(routes(other, host).await, [net]);
        assert!(routes(other, desk).await.is_empty());
        assert!(routes(guest, host).await.is_empty());
        assert_eq!(routes(guest, desk).await, [net]);
        for id in [host, desk] {
            let own = state.netmap_for(id).await.unwrap().unwrap().self_node;
            assert_eq!(own.routes, [net], "both pass it on");
        }
        assert!(routes(host, desk).await.is_empty() && routes(desk, host).await.is_empty());
        // The younger one is not needed without those guests, and may be away
        // from that network itself
        state.db.set_group(Group::defaults().remove(1)).unwrap();
        assert_eq!(routes(desk, host).await, [net]);
        let own = state.netmap_for(desk).await.unwrap().unwrap().self_node;
        assert!(own.routes.is_empty());
        // Nor for a phone on the WireGuard app, which gets to no network
        let mut guests = Group::defaults().remove(1);
        guests.reach.nodes = vec![desk];
        state.db.set_group(guests).unwrap();
        state.db.set_node_groups(guest, &[MINE]).unwrap();
        let (phone, via) = (Key([9; 32]), Key([1; 32]));
        let phone = state.db.set_wireguard(None, "phone", phone, via, &[GUESTS]);
        let phone = peer(desk, phone.unwrap().id).await.unwrap();
        assert!(phone.accept == Accept::All, "though it gets to the router");
        let own = state.netmap_for(desk).await.unwrap().unwrap().self_node;
        assert!(own.routes.is_empty());
        // Until the older one is gone
        state.offered_routes.lock().unwrap().remove(&host);
        assert_eq!(routes(other, desk).await, [net]);
        let _ = std::fs::remove_file(path);
    }
}
