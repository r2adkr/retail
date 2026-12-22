use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::SinkExt;
use retail_proto::Key;
use retail_proto::api::{
    ApiError, ClientMessage, NetMap, Node, RegisterRequest, RegisterResponse, ServerMessage,
};
use retail_proto::mesh::{CAPABILITY_HEADER, DEFAULT_CIDR};
use retail_proto::relay;
use tokio::sync::{mpsc, watch};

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
    applied: std::collections::VecDeque<tokio::time::Instant>,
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
const PING_INTERVAL: Duration = Duration::from_secs(30);
/// Per client address
const REGISTER_PER_MINUTE: u32 = 10;
/// Frames (up to 64 KiB each) queued towards one node before further ones are
/// dropped. WireGuard and TCP inside it recover from loss, and a stuck reader
/// must not grow the server without bound. A longer queue only added delay.
const RELAY_QUEUE: usize = 48;
const MAX_CLIENT_MESSAGE: usize = relay::MAX_FRAME;
/// Relay frames written before one flush
const RELAY_BATCH_BYTES: usize = 128 * 1024;

/// Inbox of the newest poll connection per node key, tagged with its connection id
#[derive(Default)]
struct Relays {
    by_key: HashMap<Key, (u64, Inbox)>,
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
            helper_codes: Arc::default(),
            helper_code: Arc::new(watch::channel(None).0),
            shutdown: Arc::new(watch::channel(false).0),
            inject: Arc::default(),
            polls: Arc::default(),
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

    pub(crate) fn offered_routes(&self, id: i64) -> Vec<Ipv4Net> {
        self.offered_routes
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .unwrap_or_default()
    }

    /// Who routes each network: of the connected nodes offering an approved
    /// network, the oldest, so the choice does not flap
    fn route_owners(&self, nodes: &[NodeRow], now: i64) -> HashMap<Ipv4Net, i64> {
        let offered = self.offered_routes.lock().unwrap();
        let online = self.online.lock().unwrap();
        let mut owners: HashMap<Ipv4Net, i64> = HashMap::new();
        for n in nodes
            .iter()
            .filter(|n| online.contains_key(&n.id) && !n.expired(now))
        {
            for r in offered
                .get(&n.id)
                .into_iter()
                .flatten()
                .filter(|r| n.approved_routes.contains(r))
            {
                owners
                    .entry(*r)
                    .and_modify(|o| *o = (*o).min(n.id))
                    .or_insert(n.id);
            }
        }
        owners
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
        let owners = self.route_owners(&nodes, now);
        let online = self.online.lock().unwrap().clone();
        let exits = self.exit_nodes.lock().unwrap().clone();
        let peer_relays = self.peer_relays.lock().unwrap().clone();
        let wireguard_online = self.wireguard_online.lock().unwrap().clone();
        let acl = self.db.acl();
        let Some(me) = nodes.iter().find(|n| n.id == node_id) else {
            return Ok(None);
        };
        let expired = me.expired(now);
        let routes_of = |id: i64| {
            let mut r: Vec<Ipv4Net> = owners
                .iter()
                .filter(|(_, o)| **o == id)
                .map(|(r, _)| *r)
                .collect();
            r.sort();
            r
        };
        let to_node = |n: &NodeRow, accept| Node {
            online: online.contains_key(&n.id) || wireguard_online.contains(&n.id),
            exit_node: exits.contains(&n.id) && online.contains_key(&n.id),
            id: n.id,
            hostname: n.hostname.clone(),
            os: n.os.clone(),
            node_key: n.node_key,
            ip: n.ip,
            endpoints: n.endpoints.clone(),
            dns_name: n.dns_name.clone(),
            accept,
            routes: routes_of(n.id),
            lan: n.lan.clone(),
            relay: peer_relays.contains(&n.id) && online.contains_key(&n.id),
            via: n.via,
            takes: Vec::new(),
        };
        let view = |viewer: &NodeRow, peer: &NodeRow| {
            crate::acl::view(
                acl.as_ref(),
                &crate::acl::Member {
                    id: viewer.id,
                    tags: &viewer.tags,
                },
                &crate::acl::Member {
                    id: peer.id,
                    tags: &peer.tags,
                },
            )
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
                let accept = view(me, n).or_else(|| {
                    (carries(me, n) || carries(n, me))
                        .then(|| retail_proto::acl::Accept::Ports { ports: Vec::new() })
                })?;
                let mut node = to_node(n, accept);
                if n.via == Some(me.node_key) {
                    node.takes = nodes
                        .iter()
                        .filter(|o| o.id != n.id && !o.expired(now))
                        .filter_map(|o| {
                            Some(retail_proto::api::Takes {
                                ip: o.ip,
                                accept: view(n, o)?,
                            })
                        })
                        .collect();
                }
                Some(node)
            })
            .collect();
        Ok(Some(NetMap {
            self_node: to_node(me, retail_proto::acl::Accept::All),
            mesh_cidr,
            peers,
            stun_servers: self.stun_servers.lock().unwrap().clone(),
            helper: self.db.helper_device() == Some(node_id) && !expired,
            expires_at: me.expires_at,
            expired,
            server_addrs: self.server_addrs.lock().unwrap().clone(),
            server_fronts: self.server_fronts.lock().unwrap().clone(),
        }))
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/api/v1/register", post(register))
        .route("/api/v1/poll", get(poll))
        .route("/api/v1/tunnel", get(crate::tunnel::websocket))
        .route("/api/v1/tunnel/poll", post(crate::tunnel::poll_open))
        .route(
            "/api/v1/tunnel/poll/{id}",
            get(crate::tunnel::poll_down).post(crate::tunnel::poll_up),
        )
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
        Err(RegisterError::KeyInUse) => api_error(
            StatusCode::CONFLICT,
            "this device key is registered already; only that device can register it again",
        ),
        Err(RegisterError::AddressSpaceExhausted) => {
            api_error(StatusCode::INSUFFICIENT_STORAGE, "no free addresses left")
        }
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
    // A known device: its connection may stay as long as it likes
    peer.2.release();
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
        .max_write_buffer_size(512 * 1024);
    ws.on_upgrade(move |socket| async move {
        state.online_changed(node_id, 1).await;
        tracing::info!(node_id, "node connected");
        if let Err(e) = serve_node(&state, node_id, socket, configurable_mesh).await {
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
    state
        .relays
        .lock()
        .unwrap()
        .by_key
        .insert(key, (conn, inbox));
    let result = serve_connection(state, node_id, key, socket, outbox, configurable_mesh).await;
    let mut relays = state.relays.lock().unwrap();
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

async fn serve_connection(
    state: &AppState,
    node_id: i64,
    key: Key,
    mut socket: WebSocket,
    mut outbox: Outbox,
    configurable_mesh: bool,
) -> Result<()> {
    let mut changes = state.changes.subscribe();
    let mut shutdown = state.shutdown.subscribe();
    let mut ping = tokio::time::interval(PING_INTERVAL);
    let mut last_sent: Option<String> = None;
    // An expired node may not relay to anyone, cause netmap rounds or act as helper
    let mut blocked = true;
    let mut pending_endpoints: Option<Vec<std::net::SocketAddr>> = None;
    let mut pending_hostinfo: Option<(bool, Vec<Ipv4Net>, Vec<retail_proto::api::LanPort>, bool)> =
        None;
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
            changed = changes.changed() => {
                changed?;
                let Some(nm) = state.netmap_for(node_id).await? else {
                    tracing::info!(node_id, "node was deleted; closing its connection");
                    let _ = socket.send(Message::Close(None)).await;
                    return Ok(());
                };
                if !configurable_mesh && nm.mesh_cidr != DEFAULT_CIDR {
                    let _ = socket.send(Message::Close(Some(CloseFrame {
                        code: close_code::POLICY,
                        reason: CLIENT_UPGRADE.into(),
                    }))).await;
                    return Ok(());
                }
                blocked = nm.expired;
                // Expiry ends the helper role here, without relying on the device to withdraw
                if blocked && state.helper_codes.lock().unwrap().remove(&node_id).is_some() {
                    state.refresh_helper_code();
                }
                let json = serde_json::to_string(&ServerMessage::NetMap(nm))?;
                if last_sent.as_deref() != Some(json.as_str()) {
                    socket.send(Message::Text(json.clone().into())).await?;
                    last_sent = Some(json);
                }
            }
            // Ahead of the socket so a busy relay cannot starve it
            _ = tokio::time::sleep_until(endpoints_due), if pending_endpoints.is_some() => {
                // Another connection of this node may have used the slot meanwhile
                if state.pace_due(node_id, ENDPOINTS) > tokio::time::Instant::now() {
                    continue;
                }
                let endpoints = pending_endpoints.take().unwrap_or_default();
                state.paced(node_id, ENDPOINTS);
                if state.db.set_endpoints(node_id, &endpoints).await? && !blocked {
                    tracing::debug!(node_id, ?endpoints, "endpoints updated");
                    state.notify();
                }
            }
            _ = tokio::time::sleep_until(hostinfo_due), if pending_hostinfo.is_some() => {
                if state.pace_due(node_id, HOSTINFO) > tokio::time::Instant::now() {
                    continue;
                }
                let (exit_node, mut routes, lan, relay) = pending_hostinfo.take().unwrap_or_default();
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
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Text(text))) => match serde_json::from_str::<ClientMessage>(&text) {
                        Ok(ClientMessage::Endpoints { mut endpoints }) => {
                            endpoints.truncate(MAX_ENDPOINTS);
                            pending_endpoints = Some(endpoints);
                        }
                        // An expired node offers nothing and causes no netmap rounds
                        Ok(ClientMessage::Hostinfo { exit_node, routes, lan, relay }) => {
                            pending_hostinfo = (!blocked).then_some((exit_node, routes, lan, relay));
                        }
                        Ok(ClientMessage::HelperCode { code }) => {
                            // A device whose key expired is no longer the helper
                            let code = if blocked { None } else { code };
                            tracing::info!(node_id, ready = code.is_some(), "helper device reported");
                            {
                                let mut codes = state.helper_codes.lock().unwrap();
                                match code {
                                    Some(c) if c.len() < 4096 => codes.insert(node_id, c),
                                    _ => codes.remove(&node_id),
                                };
                            }
                            state.refresh_helper_code();
                        }
                        Err(e) => tracing::warn!(node_id, "bad client message: {e}"),
                    },
                    Some(Ok(Message::Binary(frame))) if !blocked => state.forward(&key, frame),
                    Some(Ok(Message::Close(_))) | None => return Ok(()),
                    Some(Ok(_)) => {}
                    Some(Err(e)) => return Err(e.into()),
                }
            }
            Some(first) = outbox.recv() => {
                // Frames already queued go out with it, flushed together
                let mut bytes = first.len();
                socket.feed(Message::Binary(first)).await?;
                while bytes < RELAY_BATCH_BYTES {
                    let Some(next) = outbox.try_recv() else { break };
                    bytes += next.len();
                    socket.feed(Message::Binary(next)).await?;
                }
                socket.flush().await?;
            }
            Ok(()) = shutdown.changed() => {
                let stopping = *shutdown.borrow_and_update();
                if stopping {
                    let _ = socket.send(Message::Close(None)).await;
                    return Ok(());
                }
            }
            _ = ping.tick() => {
                socket.send(Message::Ping(Vec::new().into())).await?;
                state.db.touch(node_id).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let path = std::env::temp_dir().join(format!(
            "retail-wg-{}.json",
            rand::RngCore::next_u64(&mut rand::rngs::OsRng)
        ));
        let db = crate::db::Db::open(&path).await.unwrap();
        let state = AppState::new(db, Vec::new());
        let invite = state
            .db
            .create_preauth(true, Duration::from_secs(60))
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
                configurable_mesh: true,
            };
            ids.push(state.db.register(&req).await.unwrap().node_id);
        }
        let (host, phone_key) = (Key([1; 32]), Key([9; 32]));
        assert!(
            state
                .db
                .set_wireguard(None, "x", phone_key, Key([8; 32]))
                .is_err(),
            "the host is not in the network"
        );
        let phone = state
            .db
            .set_wireguard(None, "My iPhone", phone_key, host)
            .unwrap();
        assert_eq!(
            (phone.hostname.as_str(), phone.os.as_str()),
            ("my-iphone", "wireguard")
        );
        // Names keep English letters and digits only
        let nameless = state
            .db
            .set_wireguard(None, "내 아이폰", Key([12; 32]), host);
        assert!(nameless.is_err());
        let map = async |id| state.netmap_for(id).await.unwrap().unwrap();
        let find = |nm: &NetMap, id: i64| nm.peers.iter().find(|p| p.id == id).cloned();

        let at_host = find(&map(ids[0]).await, phone.id).unwrap();
        assert_eq!(at_host.takes.len(), 3);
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
            .set_wireguard(Some(phone.id), "", Key([10; 32]), host)
            .unwrap();
        assert_eq!((again.id, again.ip), (phone.id, phone.ip));
        assert_eq!(again.node_key, Key([10; 32]));
        assert!(
            state
                .db
                .set_wireguard(Some(ids[1]), "", Key([11; 32]), host)
                .is_err(),
            "only of such a device"
        );
        assert!(state.db.set_helper_device(Some(phone.id)).is_err());
        let _ = std::fs::remove_file(path);
    }
}
