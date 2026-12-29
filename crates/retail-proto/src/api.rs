use std::net::{Ipv4Addr, SocketAddr};

use serde::{Deserialize, Serialize};

use crate::Key;

/// `POST /api/v1/register`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterRequest {
    pub auth_key: String,
    /// WireGuard public key
    pub node_key: Key,
    pub hostname: String,
    pub os: String,
    /// The node's current token, when this key is registered already. A key
    /// alone is public (every member sees it), so it never takes a node over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// Answers [`KeyInUse::challenge`]: the device has the private key, so it
    /// is the one registered, though the server does not know its token
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_proof: Option<String>,
    /// The client can join a network using a configurable address range.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub configurable_mesh: bool,
}

/// The answer (HTTP 409) to a registration whose key a device has already,
/// without that device's current token
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyInUse {
    pub error: String,
    /// A public key of the server's, for proving to have the device's private
    /// one. Servers before 1.5 send none.
    pub challenge: Key,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterResponse {
    pub node_id: i64,
    pub ip: Ipv4Addr,
    pub prefix_len: u8,
    /// Bearer token for `GET /api/v1/poll`. The server stores only its hash.
    pub token: String,
}

/// Sent by the daemon on the poll WebSocket
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    /// LAN and STUN-discovered addresses of this node
    Endpoints { endpoints: Vec<SocketAddr> },
    /// Sent on every connect
    Hostinfo {
        /// Offers to route other nodes' internet traffic
        #[serde(default)]
        exit_node: bool,
        /// Networks it offers to route for the others (subnet routes); they
        /// work once the server's administrator approves them
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        routes: Vec<crate::route::Ipv4Net>,
        /// Its local networks and network cards, so it can be woken
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        lan: Vec<LanPort>,
        /// Passes on traffic between devices that cannot reach each other
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        relay: bool,
    },
    /// This node as a helper for the server (asked by `NetMap::helper`):
    /// its helper code once it listens, `None` if it cannot or stopped
    HelperCode { code: Option<String> },
}

/// Sent by the control server on the poll WebSocket
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    NetMap(NetMap),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NetMap {
    pub self_node: Node,
    #[serde(default = "crate::mesh::default_cidr")]
    pub mesh_cidr: crate::route::Ipv4Net,
    pub peers: Vec<Node>,
    /// `host:port` entries. Empty means the control server's host on port 3478.
    pub stun_servers: Vec<String>,
    /// The server asks this node to be its helper node (the server cannot be
    /// reached from other networks, and an administrator chose this node)
    #[serde(default)]
    pub helper: bool,
    /// When this node's key expires (unix seconds), `None` for never
    #[serde(default)]
    pub expires_at: Option<i64>,
    /// The key expired: the node is cut off from the others until the
    /// administrator renews it, so `peers` is empty
    #[serde(default)]
    pub expired: bool,
    /// The addresses the server is reachable at now (`host:port`), for
    /// nodes to find it after its public address changes
    #[serde(default)]
    pub server_addrs: Vec<String>,
    /// HTTPS URLs that forward to the server (a CDN, or the server's own
    /// internet tunnel, whose address changes). `None` from servers before
    /// 1.0.1, which keeps the ones the invite gave.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_fronts: Option<Vec<String>>,
    /// Where this node may manage the network: the web admin page at the
    /// hosting device's mesh address, which checks again who asks
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manage: Option<std::net::SocketAddrV4>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Node {
    pub id: i64,
    pub hostname: String,
    pub os: String,
    pub node_key: Key,
    pub ip: Ipv4Addr,
    pub endpoints: Vec<SocketAddr>,
    /// Holds a poll connection to the control server
    pub online: bool,
    /// Offers to route other nodes' internet traffic, the netmap's owner's
    /// included
    #[serde(default)]
    pub exit_node: bool,
    /// `<name>.retail.internal`, unique in the network
    #[serde(default)]
    pub dns_name: String,
    /// What the netmap's owner accepts from this node
    #[serde(default)]
    pub accept: crate::acl::Accept,
    /// The netmap's owner takes no files from it (`group.rs`)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_files: bool,
    /// The netmap's owner is no exit node for it
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_exit: bool,
    /// It takes no files from the netmap's owner, so there is no point in
    /// offering any
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refuses_files: bool,
    /// Both it and the netmap's owner are the administrator's own devices
    /// (`group::MINE`)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own: bool,
    /// It may ask the netmap's owner for a terminal (`group.rs`). A server
    /// from before terminals allows none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ssh: bool,
    /// The netmap's owner may ask it for one
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub takes_ssh: bool,
    /// Networks routed through this node (subnet routes), approved and offered
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<crate::route::Ipv4Net>,
    /// Its local networks as it last reported them, kept while it is off
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lan: Vec<LanPort>,
    /// Passes on traffic between devices that cannot reach each other
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub relay: bool,
    /// It runs a plain WireGuard app (a phone) and has a tunnel only to the
    /// device with this key, which passes its traffic on
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<Key>,
    /// To that device only: what the plain WireGuard device takes from each
    /// of the others. It has no access rules of its own, so the device
    /// passing its traffic on applies them. Up to 1.3.2 this was another list,
    /// called `takes`. After the server has moved to another device the two
    /// can be of different versions; without this the phone takes nothing.
    #[serde(rename = "takes_from", default, skip_serializing_if = "Vec::is_empty")]
    pub takes: Vec<Takes>,
}

/// What a plain WireGuard device takes from the devices at `ips`. Those with
/// the same rules are together: there is a list for each such device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Takes {
    pub ips: Vec<Ipv4Addr>,
    pub accept: crate::acl::Accept,
}

/// A device's network card on a local network: enough to wake it from
/// another device on that network (Wake-on-LAN)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LanPort {
    pub mac: [u8; 6],
    pub addr: Ipv4Addr,
    pub prefix: u8,
}

impl LanPort {
    /// At most this many per device
    pub const MAX: usize = 8;

    pub fn broadcast(&self) -> Ipv4Addr {
        let host = u32::MAX.checked_shr(u32::from(self.prefix)).unwrap_or(0);
        Ipv4Addr::from(u32::from(self.addr) | host)
    }

    /// On the same local network as `other`
    pub fn shares_network(&self, other: &LanPort) -> bool {
        self.prefix == other.prefix && self.broadcast() == other.broadcast()
    }

    /// A usable private address on a real network card
    pub fn valid(&self) -> bool {
        (8..=30).contains(&self.prefix)
            && self.addr.is_private()
            && self.mac != [0; 6]
            && self.mac[0] & 1 == 0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
    /// Why the server could not be reached, when that is what failed
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<FailReason>,
    /// All that is known of it, over several lines, for the user to read or
    /// pass on. In English and without secrets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Why a connection to the server failed, as far as this device can tell
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailReason {
    /// No answer at all: something drops the traffic, or the server's computer is off
    Timeout,
    /// Nothing listens there (or a firewall says so)
    Refused,
    /// Cut once made, which networks that block VPNs do
    Reset,
    /// The server's name could not be looked up
    Dns,
    /// This device has no route there
    Unreachable,
    /// Something else answered in the server's place (TLS failed)
    Intercepted,
    /// The server turned this device away (HTTP 401/403)
    Rejected,
    /// A proxy wants a sign-in retail cannot give
    ProxyAuth,
    /// The server answered with an error
    ServerError,
    /// Anything else, a newer daemon's reasons included
    #[serde(other)]
    Other,
}

impl FailReason {
    /// In a line, for the command line
    pub fn summary(self) -> &'static str {
        match self {
            FailReason::Timeout => "no answer: the network may block it, or the server is off",
            FailReason::Refused => "refused: is retail running on the server's computer?",
            FailReason::Reset => {
                "cut on the way: a firewall may have done it, or the server's address changed"
            }
            FailReason::Dns => "the server's name could not be looked up",
            FailReason::Unreachable => "no route to the server: is this device online?",
            FailReason::Intercepted => {
                "something answered in the server's place (a filtering proxy or a sign-in page)"
            }
            FailReason::Rejected => "the server turned this device away: ask for a new invite",
            FailReason::ProxyAuth => "the network's proxy wants a sign-in (retail set --proxy)",
            FailReason::ServerError => "the server answered with an error",
            FailReason::Other => "could not reach the server",
        }
    }
}

/// The control connection is down, and why
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionProblem {
    pub reason: FailReason,
    /// The error itself, in English
    pub detail: String,
    /// The same with every way that was tried, a line each
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full: Option<String>,
}

/// `POST /up`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpRequest {
    /// Base URL such as `https://retail.example.com`. Not needed with an invite.
    #[serde(default)]
    pub server: String,
    /// Required on first login, or to re-register with a different server
    pub auth_key: Option<String>,
    pub hostname: Option<String>,
    /// `retail1.…` code carrying server addresses, key pin and auth key
    #[serde(default)]
    pub invite: Option<String>,
}

/// `GET /server`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerStatus {
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mesh_cidr: Option<crate::route::Ipv4Net>,
    pub port: Option<u16>,
    /// `ip:port` or domain other networks reach the server at, when known
    pub public: Option<String>,
    pub lan: Vec<String>,
    /// Outcome of router port forwarding, as text for the CLI
    pub port_mapping: Option<String>,
    /// Why devices elsewhere may not reach the server, as text for the CLI
    pub warning: Option<String>,
    /// The same two, for apps that word them themselves
    #[serde(default)]
    pub router: Option<RouterState>,
    #[serde(default)]
    pub notice: Option<ServerNotice>,
    pub domain: Option<String>,
    /// Camouflage website, `None` when REALITY is off
    #[serde(default)]
    pub reality: Option<String>,
    #[serde(default)]
    pub fronts: Vec<String>,
    /// Helper node address and whether the link is up
    #[serde(default)]
    pub helper: Option<String>,
    #[serde(default)]
    pub helper_linked: bool,
    /// A member device acting as the helper node
    #[serde(default)]
    pub helper_device: Option<i64>,
    /// The member device's helper is up and linked
    #[serde(default)]
    pub helper_device_linked: bool,
    /// What devices may do, by group. Empty from a server before 1.4.
    #[serde(default)]
    pub groups: Vec<crate::group::Group>,
    /// Rules that narrow what groups allow, `None` for none
    #[serde(default)]
    pub acl: Option<crate::acl::AclPolicy>,
    /// Device keys expire this many days after joining or renewal
    #[serde(default)]
    pub key_expiry_days: Option<u32>,
    /// Devices not seen for this many days are removed
    #[serde(default)]
    pub remove_inactive_days: Option<u32>,
    /// The internet tunnel, `None` when off
    #[serde(default)]
    pub tunnel: Option<TunnelStatus>,
    pub nodes: Vec<ServerNode>,
    /// Those that may manage the network from where they are, by id
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub admins: Vec<i64>,
    /// Which of them this device is
    #[serde(default)]
    pub own: Option<i64>,
    /// This device uses this network now, rather than another it is in
    #[serde(default)]
    pub own_in_use: bool,
    pub invites: Vec<ServerInvite>,
    pub last_error: Option<String>,
}

impl ServerStatus {
    pub fn mesh_cidr(&self) -> crate::route::Ipv4Net {
        self.mesh_cidr.unwrap_or(crate::mesh::DEFAULT_CIDR)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RouterState {
    /// Ports opened by PCP, NAT-PMP or UPnP; `alt` is the second server port
    Opened {
        method: String,
        tcp: u16,
        udp: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alt: Option<u16>,
        /// WireGuard's, for direct connections to this device
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wg: Option<u16>,
    },
    /// The router did not open them
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ServerNotice {
    /// The router's own address is private: other networks cannot reach it
    Cgnat { router_ip: std::net::IpAddr },
    /// Ports must be forwarded by hand; `alt` is the second server port
    ForwardPorts {
        tcp: u16,
        udp: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alt: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wg: Option<u16>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerNode {
    pub id: i64,
    pub hostname: String,
    pub os: String,
    pub ip: Ipv4Addr,
    pub online: bool,
    pub exit_node: bool,
    pub last_seen: Option<i64>,
    #[serde(default)]
    pub dns_name: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Networks the device offers to route, while it is connected
    #[serde(default)]
    pub advertised_routes: Vec<crate::route::Ipv4Net>,
    /// Networks the administrator lets it route
    #[serde(default)]
    pub approved_routes: Vec<crate::route::Ipv4Net>,
    /// When its key expires, `None` for never
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub expired: bool,
    /// The invite it joined with, if that invite still exists
    #[serde(default)]
    pub invite_id: Option<i64>,
    /// A plain WireGuard app, connected through the hosting device
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wireguard: bool,
    /// Has not confirmed hearing that a device was removed. Until it is back
    /// in touch with the server it may still talk to that device directly.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removal_pending: bool,
    /// Groups it is in (`group.rs`)
    #[serde(default)]
    pub groups: Vec<i64>,
}

/// `POST /server/wireguard`: adds a device that runs a plain WireGuard app
/// (an iPhone or an Android phone), or gives one a new configuration
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WireguardRequest {
    /// Name of the new device
    #[serde(default)]
    pub name: String,
    /// Groups the new device goes in, at least one
    #[serde(default)]
    pub groups: Vec<i64>,
    /// This device, whose old configuration stops working
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct WireguardResponse {
    pub id: i64,
    pub name: String,
    pub ip: Ipv4Addr,
    /// The configuration for the app, as a file or a QR code. It holds the
    /// device's private key, which is kept nowhere else.
    pub config: String,
    pub reach: WireguardReach,
}

/// From where a plain WireGuard device gets through to the hosting device
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WireguardReach {
    /// Any network
    Internet,
    /// Any network, once the router forwards this UDP port to the hosting device
    Forward { port: u16 },
    /// Only the hosting device's own network: it has no public address
    LocalOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerInvite {
    pub id: i64,
    pub reusable: bool,
    pub used: bool,
    /// `i64::MAX` for a named invite that never expires
    pub expires_at: i64,
    pub created_at: i64,
    /// Named invites are reusable and keep their code for client downloads
    #[serde(default)]
    pub name: Option<String>,
    /// Devices that joined with it
    #[serde(default)]
    pub uses: u64,
    /// Groups the devices that join with it go in
    #[serde(default)]
    pub groups: Vec<i64>,
}

impl ServerInvite {
    /// Whether a device can still join with it
    pub fn usable(&self, now: i64) -> bool {
        self.expires_at > now && (self.reusable || !self.used)
    }
}

/// `POST /server/start`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerStartRequest {
    /// Also make this device a member of the new network
    #[serde(default = "yes")]
    pub join: bool,
    /// TCP port, 443 when unset
    #[serde(default)]
    pub port: Option<u16>,
    /// Host name pointing at this device (dynamic DNS, for example), used in
    /// invites instead of the router's current public address.
    #[serde(default)]
    pub domain: Option<String>,
    /// Plain HTTP, for tests only
    #[serde(default)]
    pub insecure_http: bool,
    /// REALITY camouflage website (`name` or `name:port`) or `off`. `None`
    /// keeps the current setting.
    #[serde(default)]
    pub reality: Option<String>,
    /// HTTPS URLs of a CDN in front of this server, put in invites. Empty
    /// clears them, `None` keeps the current ones.
    #[serde(default)]
    pub fronts: Option<Vec<String>>,
    /// Helper node code (`retailh1.…`) or `off`. `None` keeps the current one.
    #[serde(default)]
    pub helper: Option<String>,
    /// The internet tunnel (see [`TunnelStatus`]). `None` keeps the current setting.
    #[serde(default)]
    pub tunnel: Option<bool>,
}

/// The internet tunnel: the server reachable through a Cloudflare quick
/// tunnel, which needs no open port (CGNAT, routers that do not forward)
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TunnelStatus {
    /// `https://….trycloudflare.com` once up; `None` while it starts
    pub url: Option<String>,
    /// Why it is not up
    pub error: Option<String>,
}

/// `POST /server/tunnel`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunnelRequest {
    pub on: bool,
}

/// Changes the device address range for the hosted network.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshCidrRequest {
    pub mesh_cidr: String,
}

fn yes() -> bool {
    true
}

/// `POST /server/invite`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InviteRequest {
    /// Usable by more than one device
    #[serde(default)]
    pub reusable: bool,
    #[serde(default)]
    pub ttl_hours: Option<u64>,
    /// Creates the named invite, or replaces its code (voiding the old one).
    /// Named invites are reusable and never expire unless `ttl_hours` is set.
    #[serde(default)]
    pub name: Option<String>,
    /// Groups the devices that join with it go in. An invite needs at least
    /// one; a new code for a named one keeps those it has when this is empty.
    #[serde(default)]
    pub groups: Vec<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InviteResponse {
    pub code: String,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackendState {
    /// No registration yet
    NeedsLogin,
    /// Registered but not connected (`retail down`, or startup failed)
    Stopped,
    /// Data plane up
    Running,
}

/// `GET /status`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusResponse {
    pub state: BackendState,
    pub server: Option<String>,
    pub control_connected: bool,
    pub self_node: Option<SelfStatus>,
    pub peers: Vec<PeerStatus>,
    pub last_error: Option<String>,
    #[serde(default)]
    pub prefs: Prefs,
    /// Whether the configured Exit Node routes are installed. Older daemons omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_routes_active: Option<bool>,
    /// Bytes, where the OS reports it
    #[serde(default)]
    pub memory_peak: Option<u64>,
    /// How the control connection reaches the server, such as "HTTPS" or
    /// "REALITY via proxy"
    #[serde(default)]
    pub control_via: Option<String>,
    /// Servers this device has joined, the current one included
    #[serde(default)]
    pub servers: Vec<SavedServer>,
    #[serde(default)]
    pub update: UpdateStatus,
    /// When this device's key expires, `None` for never
    #[serde(default)]
    pub key_expires_at: Option<i64>,
    /// The key expired: the administrator must renew it
    #[serde(default)]
    pub key_expired: bool,
    /// Why the server cannot be reached, while it cannot
    #[serde(default)]
    pub problem: Option<ConnectionProblem>,
    /// This device's port on the router, while `open_router_port` asks for it
    #[serde(default)]
    pub router_port: Option<PortState>,
    /// Traffic since this device started counting, across restarts
    #[serde(default)]
    pub usage_total: Option<UsageTotal>,
    /// How long this connection has been up
    #[serde(default)]
    pub connected_secs: Option<u64>,
    /// Files other devices want to send, waiting for an answer
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_offers: Vec<FileOffer>,
    /// Another VPN has the mesh's addresses: devices cannot be reached
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict: Option<AddressConflict>,
    /// Terminals other devices open on this one. `None` while in no network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<SshStatus>,
    /// What the server changed and the user has to allow. `None` while in no
    /// network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<TrustStatus>,
    /// Another device hosts the network and lets this one manage it, there
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manage: Option<std::net::SocketAddrV4>,
}

/// What the network's server changed and only the user can make so
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustStatus {
    /// Whatever the server says holds, without asking
    #[serde(default)]
    pub open: bool,
    /// Waiting for the user
    #[serde(default)]
    pub requests: Vec<TrustRequest>,
    /// What the user said no to
    #[serde(default)]
    pub refused: Vec<TrustRequest>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustAsk {
    /// To connect to a device that has the name or address of another
    Device,
    /// To reach this network through it
    Route(crate::route::Ipv4Net),
    /// That this very device passes connections on for the network, for which
    /// it opens ports on the router
    Helper,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustRequest {
    /// This device's own for `Helper`
    pub node_key: Key,
    pub name: String,
    pub ask: TrustAsk,
}

/// `POST /trust`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum TrustAction {
    Answer {
        device: Key,
        ask: TrustAsk,
        on: bool,
    },
    /// Believe the server from now on, or no longer
    Open { on: bool },
}

/// Receiving terminals (SSH) in the current network. All of it is this
/// device's own; the server only says who may ask.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshStatus {
    /// Set if this device cannot receive any
    #[serde(default)]
    pub unavailable: Option<SshUnavailable>,
    pub on: bool,
    /// The account terminals open in: that of whoever turned it on, and the
    /// only one that may allow devices
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub account_id: Option<u32>,
    /// In place of its number, on Windows
    #[serde(default)]
    pub account_sid: Option<String>,
    /// The administrator's own devices are asked about only once each
    #[serde(default)]
    pub always_own: bool,
    /// Devices decided about before, or let in as one's own
    #[serde(default)]
    pub devices: Vec<SshDevice>,
    /// Waiting for an answer
    #[serde(default)]
    pub requests: Vec<SshRequest>,
    #[serde(default)]
    pub sessions: Vec<SshSession>,
    /// Ended a moment ago, for programs that look only now and then
    #[serde(default)]
    pub recent: Vec<SshSession>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SshUnavailable {
    /// Not on this kind of system
    System,
    /// No SSH server (`sshd`) is installed
    NoSshd,
    /// Linux without systemd, or in a container
    NoSystemd,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshDevice {
    pub node_key: Key,
    pub name: String,
    pub state: SshKnown,
    /// It was let in before. Only then can it be allowed without asking first.
    #[serde(default)]
    pub confirmed: bool,
    /// Unix time
    #[serde(default)]
    pub last_used: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SshKnown {
    /// Let in without asking
    Allowed,
    /// Refused without asking, whatever else allows it
    Blocked,
    /// Was let in because one's own devices are
    Own,
    /// Asked about, though one's own devices are not
    Ask,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshRequest {
    pub id: u64,
    pub node_key: Key,
    pub name: String,
    /// Another device had this name when it was allowed or blocked
    #[serde(default)]
    pub renamed: bool,
    /// It is not in 'My devices', and this one is. It chose its name itself.
    #[serde(default)]
    pub guest: bool,
    /// How it is reached now, which tells whether it is near
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathReason>,
    /// The device shows the same one ("7K3 M9P") if it is the one that the
    /// user has at hand. Missing for one that was let in before.
    #[serde(default)]
    pub code: Option<String>,
    /// It was never let in, and its version of retail shows no code: it
    /// cannot be allowed
    #[serde(default)]
    pub outdated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshSession {
    pub id: u64,
    pub node_key: Key,
    pub name: String,
    pub secs: u64,
}

/// `POST /ssh/access`: what is set changes
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SshAccess {
    #[serde(default)]
    pub on: Option<bool>,
    /// Only for root, which has no account terminals could open in
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub always_own: Option<bool>,
}

/// `POST /ssh/devices`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SshDeviceRequest {
    /// Its name, mesh address or key
    pub device: String,
    pub action: SshAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SshAction {
    Allow,
    Block,
    /// Asked about again the next time
    Forget,
}

/// `POST /ssh/requests/{id}`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SshAnswer {
    /// Only for the terminal it asks for now, unless `always`
    pub allow: bool,
    /// It is not asked about again
    #[serde(default)]
    pub always: bool,
    /// The device that was shown
    pub node_key: Key,
}

/// `POST /ssh/open`, answered with a line of JSON (`SshOpening`) for each
/// step
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SshOpen {
    /// The device's name, mesh address or key
    pub device: String,
    /// Go on though the name belonged to another device before
    #[serde(default)]
    pub new_device: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SshOpening {
    /// Someone must allow it on that device first
    Waiting {
        name: String,
        /// To compare with the one shown there
        #[serde(default)]
        code: Option<String>,
    },
    Ready(SshReady),
    /// For a reason the user can do something about
    Refused {
        name: String,
        why: SshRefusal,
    },
    Failed {
        error: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SshRefusal {
    /// The network's groups do not let this device ask
    Groups,
    /// The name belonged to another device the last time, and `new_device`
    /// was not set
    OtherDevice,
    /// It receives no terminals
    Off,
    NoAnswer,
    /// By its user or its settings
    NotAllowed,
    /// Too many terminals or requests there
    Busy,
    /// Its SSH server did not start
    Broken,
}

/// What the system's `ssh` needs for this one connection. None of it works a
/// second time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshReady {
    pub name: String,
    pub account: String,
    /// For `known_hosts`: `ssh-ed25519 AAAA…`
    pub host_key: String,
    /// The private key, in OpenSSH's format
    pub key: String,
    /// For `POST /ssh/stream/{ticket}`, which becomes the connection
    pub ticket: String,
}

/// Another program receives what is sent to the mesh's addresses
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressConflict {
    /// VPNs running here that may be the one; empty if none is known
    #[serde(default)]
    pub programs: Vec<String>,
    pub range: String,
}

impl AddressConflict {
    /// "Tailscale", "Tailscale / NetBird", or `None` if none is known
    pub fn program(&self) -> Option<String> {
        (!self.programs.is_empty()).then(|| self.programs.join(" / "))
    }
}

impl std::fmt::Display for AddressConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let program = self.program().unwrap_or_else(|| "another VPN".into());
        write!(
            f,
            "{program} uses the same addresses ({}), so other devices may be unreachable",
            self.range
        )
    }
}

impl StatusResponse {
    /// The selected peer while its traffic is routed through the tunnel.
    pub fn active_exit_node(&self) -> Option<Key> {
        self.prefs
            .exit_node
            .filter(|_| self.exit_routes_active != Some(false))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageTotal {
    /// Unix seconds when counting began
    pub since: i64,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    /// Time connected, all connections together
    #[serde(default)]
    pub connected_secs: u64,
}

/// This device's WireGuard port on the router
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PortState {
    /// By PCP, NAT-PMP or UPnP, as `port` outside
    Opened { method: String, port: u16 },
    /// The router did not open UDP `port`
    Unavailable { port: u16 },
}

/// New official releases, as the daemon sees them
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UpdateStatus {
    /// The daemon's version
    pub current: String,
    /// The newest release found, once checked
    pub latest: Option<String>,
    /// `latest` is newer than `current`
    pub available: bool,
    /// Downloading or replacing the programs right now
    pub installing: bool,
    /// The last check or installation failed
    pub error: Option<String>,
    /// Official builds exist for this system, so it can update itself
    pub supported: bool,
    /// What the installation is doing now
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<UpdateStage>,
    /// While downloading: bytes so far, and in all when the server says
    #[serde(default)]
    pub done_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
}

/// The steps of installing an update, in order
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateStage {
    Downloading,
    /// Comparing with the release's checksums and taking the programs out
    Checking,
    /// Putting the programs in place
    Replacing,
    /// Shutting down to start again as the new version
    Restarting,
}

/// A server this device has joined and can switch back to without an invite
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SavedServer {
    /// Base URL, which also identifies it
    pub server: String,
    /// This device's address in that network
    pub ip: Option<Ipv4Addr>,
    /// The one in use
    pub current: bool,
}

/// `POST /server/acl`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AclRequest {
    /// `None` lets every device reach every other
    pub acl: Option<crate::acl::AclPolicy>,
}

/// One line of the server's audit log (`GET /server/audit`, newest last):
/// a change to who may join or reach what
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AuditEntry {
    /// Unix seconds
    pub t: i64,
    /// What happened, such as `device_joined` or `acl_changed`
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<i64>,
    /// The device's name when it happened
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invite: Option<i64>,
    /// Anything else worth keeping, in words
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// `GET /server/audit`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuditResponse {
    pub entries: Vec<AuditEntry>,
}

/// `POST /server/nodes/{id}/tags`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TagsRequest {
    pub tags: Vec<String>,
}

/// `POST /server/nodes/{id}/groups` and `POST /server/invites/{id}/groups`:
/// the groups a device is in, or those an invite adds devices to
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GroupsRequest {
    pub groups: Vec<i64>,
}

/// `POST /server/nodes/{id}/admin`: whether the device may manage the network
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminRequest {
    pub allowed: bool,
}

/// The programs for one kind of system, which installers are made of
/// (`GET /server/clients`)
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClientFiles {
    /// `<os>-<arch>`
    pub id: String,
    pub label: String,
    /// Files this server lacks
    pub missing: Vec<String>,
    /// The official release has them
    pub fetchable: bool,
}

/// `POST /server/nodes/{id}/routes`: the networks it may route
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoutesRequest {
    pub routes: Vec<crate::route::Ipv4Net>,
}

/// `POST /server/expiry`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExpiryRequest {
    /// `None`: keys never expire
    pub key_expiry_days: Option<u32>,
    /// `None`: inactive devices stay
    pub remove_inactive_days: Option<u32>,
}

/// `POST /server/nodes/{id}/renew`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RenewRequest {
    /// The key never expires (instead of the network's usual time)
    #[serde(default)]
    pub never: bool,
}

/// `POST /server/nodes/{id}/delete`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RemoveRequest {
    /// Also revoke the invite the device joined with, so nobody can join
    /// with it again
    #[serde(default)]
    pub revoke_invite: bool,
}

/// `POST /server/invites/{id}/remove`: revokes the invite and removes every
/// device that joined with it
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RemoveInvitedRequest {
    /// Devices that stay. The hosting device always does.
    #[serde(default)]
    pub keep: Vec<i64>,
}

/// `POST /server/backup`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BackupRequest {
    /// Encrypts the backup; restoring needs it
    pub passphrase: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BackupResponse {
    /// The backup file's contents
    pub backup: String,
}

/// `POST /server/restore`, while the server is stopped
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RestoreRequest {
    pub backup: String,
    pub passphrase: String,
}

/// `POST /server/helper-device`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HelperDeviceRequest {
    /// The member device to be the helper node, `None` for none
    pub id: Option<i64>,
}

/// `POST /servers/switch` and `POST /servers/forget`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerSelect {
    pub server: String,
}

/// Persisted daemon settings
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Prefs {
    /// Node key of the exit node all internet traffic goes through
    #[serde(default)]
    pub exit_node: Option<Key>,
    #[serde(default)]
    pub advertise_exit_node: bool,
    /// `None` sizes buffers for throughput (about 10 MiB)
    #[serde(default)]
    pub memory_limit_mb: Option<u32>,
    /// Proxy for reaching the server, `http://`, `socks5://` (optionally with
    /// `user:password@`) or `off`. `None` follows the system settings.
    #[serde(default)]
    pub proxy: Option<String>,
    /// The proxy was set by an administrator, so on Windows it may be given
    /// the signed-in user's Windows sign-in
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub proxy_sign_in: bool,
    /// Install new official releases on their own
    #[serde(default)]
    pub auto_update: bool,
    /// Networks this device offers to route for the others
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub advertise_routes: Vec<crate::route::Ipv4Net>,
    /// Ask the router to open this device's WireGuard port, for direct
    /// connections from other networks
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub open_router_port: bool,
    /// Keeps what this device sends under this many Mbit/s, so a download
    /// through it does not slow everything else (bufferbloat)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_limit_mbit: Option<u32>,
    /// Passes on traffic between other devices that reach this one directly
    /// but not each other
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub relay_for_others: bool,
    /// Smoother streams, such as a remote desktop: what else this device sends
    /// makes way for one. On a Mac they also go first on Wi-Fi, and AWDL
    /// (AirDrop, AirPlay), which interrupts it, is off while one comes in.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub steady_wifi: bool,
}

/// `POST /prefs`. Fields left out stay as they are.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PrefsRequest {
    /// Hostname, mesh IP or node key of the exit node. Empty stops using one.
    #[serde(default)]
    pub exit_node: Option<String>,
    #[serde(default)]
    pub advertise_exit_node: Option<bool>,
    /// 0 means automatic
    #[serde(default)]
    pub memory_limit_mb: Option<u32>,
    /// Empty follows the system settings
    #[serde(default)]
    pub proxy: Option<String>,
    #[serde(default)]
    pub auto_update: Option<bool>,
    /// Networks such as `192.168.1.0/24`; empty stops routing any
    #[serde(default)]
    pub advertise_routes: Option<Vec<String>>,
    #[serde(default)]
    pub open_router_port: Option<bool>,
    /// 0 turns the upload limit off
    #[serde(default)]
    pub upload_limit_mbit: Option<u32>,
    #[serde(default)]
    pub relay_for_others: Option<bool>,
    #[serde(default)]
    pub steady_wifi: Option<bool>,
}

/// `POST /proxy/system`: the proxies the signed-in user's settings choose for
/// the server, sent by the tray app, which sees settings a service does not
/// (Windows per-user proxy and PAC scripts)
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SystemProxy {
    /// `http://host:port` or `socks5://host:port`, in order; empty means direct
    pub proxies: Vec<String>,
}

/// `GET /helper`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HelperStatus {
    pub running: bool,
    pub port: Option<u16>,
    /// Given to the server's host (`retail server start --helper CODE`)
    pub code: Option<String>,
    /// A server is linked
    pub linked: bool,
    pub last_error: Option<String>,
}

/// `POST /helper/start`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HelperStartRequest {
    /// TCP port, 443 when unset
    #[serde(default)]
    pub port: Option<u16>,
    /// Public `host` or address put in the code, when the machine cannot tell
    #[serde(default)]
    pub public: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfStatus {
    pub hostname: String,
    pub ip: Ipv4Addr,
    pub node_key: Key,
    pub endpoints: Vec<SocketAddr>,
    #[serde(default)]
    pub dns_name: String,
    /// Whether it is one of the administrator's own devices, known while
    /// connected. Servers before groups say no.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerStatus {
    pub hostname: String,
    pub ip: Ipv4Addr,
    pub node_key: Key,
    pub online: bool,
    /// Source of the last authenticated packet
    pub endpoint: Option<SocketAddr>,
    /// `"direct <addr>"`, `"relay"`, or `None` while no path is established
    #[serde(default)]
    pub path: Option<String>,
    /// Why `path` is what it is
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_reason: Option<PathReason>,
    pub candidates: Vec<SocketAddr>,
    pub last_handshake_secs: Option<u64>,
    /// Offers to route other nodes' internet traffic
    #[serde(default)]
    pub exit_node: bool,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    /// Across restarts, as `usage_total` counts it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tx_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_rx_bytes: Option<u64>,
    #[serde(default)]
    pub dns_name: String,
    /// This device takes only some traffic from it (an access rule)
    #[serde(default)]
    pub restricted: bool,
    /// Networks reached through it
    #[serde(default)]
    pub routes: Vec<crate::route::Ipv4Net>,
    /// The device passing traffic on between us, when `path` is `relay`
    /// through another device rather than the server
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_via: Option<String>,
    /// Round trip through the tunnel, measured while traffic flows
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<u32>,
    /// Round trips 2 s apart, oldest first, up to 5 minutes; `u16::MAX` is a
    /// ping with no answer
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rtt_history: Vec<u16>,
    /// The server knows its network card, so `POST /wake` may wake it
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_wake: bool,
    /// A plain WireGuard app: it takes no files
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wireguard: bool,
    /// It takes no files from this device, as the network's groups have it
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refuses_files: bool,
    /// Another of the administrator's own devices, as this one is
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own: bool,
    /// This device may ask it for a terminal, as the network's groups have
    /// it. Whether it receives any only shows when asked.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub takes_ssh: bool,
    /// The user has not let it in here (`TrustStatus`): nothing goes to it or
    /// comes from it
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held: bool,
}

impl PeerStatus {
    /// Whether to offer sending it files
    pub fn takes_files(&self) -> bool {
        !self.wireguard && !self.refuses_files && !self.held
    }
}

/// A file another device wants to send this one (see `retaild` files.rs)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileOffer {
    pub id: u64,
    /// The sending device's name
    pub from: String,
    /// A plain file name, already made safe
    pub name: String,
    pub size: u64,
    /// From another of the administrator's own devices, as this one is, whose
    /// files the user has taken before
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own: bool,
    /// This device is one of the administrator's own, and the sender is not
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub guest: bool,
}

/// `POST /wake`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WakeRequest {
    /// Hostname, mesh IP or node key
    pub peer: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WakeResponse {
    /// The devices that sent the packet ("this device" for this one)
    pub sent_by: Vec<String>,
}

/// Why a peer is reached directly, through the relay, or not at all
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathReason {
    /// Direct, on the same local network
    Lan,
    /// Direct, across the internet
    Internet,
    /// The peer is not connected to the server
    PeerOffline,
    /// Still trying the first paths
    Connecting,
    /// The direct path went quiet; the relay carries it until UDP answers again
    DirectLost,
    /// Our UDP reaches the peer but its replies do not reach us
    OneWay,
    /// This device learned no public address (UDP to the internet blocked)
    UdpBlockedHere,
    /// The peer offers no public address
    PeerNoAddress,
    /// Both have public addresses, but hole punching got no answer
    PunchFailed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_stage_is_optional() {
        // What a 1.0.1 daemon sends
        let old: UpdateStatus = serde_json::from_str(
            r#"{"current":"1.0.1","latest":"1.0.2","available":true,"installing":true,"error":null,"supported":true}"#,
        )
        .unwrap();
        assert_eq!(
            (old.stage, old.done_bytes, old.total_bytes),
            (None, 0, None)
        );
        let new = UpdateStatus {
            stage: Some(UpdateStage::Downloading),
            done_bytes: 5,
            total_bytes: Some(9),
            ..old
        };
        let s = serde_json::to_string(&new).unwrap();
        assert!(s.contains(r#""stage":"downloading""#), "{s}");
        assert_eq!(serde_json::from_str::<UpdateStatus>(&s).unwrap(), new);
    }

    /// The device that hosted the network before may be one version behind,
    /// or ahead: neither may turn the whole netmap down
    #[test]
    fn the_other_form_of_takes_is_no_error() {
        let accept = r#"{"in":[]}"#;
        let node = format!(
            r#"{{"id":1,"hostname":"phone","os":"wireguard","node_key":"{}","ip":"100.64.0.9",
                "endpoints":[],"online":true,"takes":[{{"ip":"100.64.0.2","accept":{accept}}}]}}"#,
            Key([7; 32])
        );
        let mut node: Node = serde_json::from_str(&node).unwrap();
        assert!(node.takes.is_empty());
        node.takes.push(Takes {
            ips: vec!["100.64.0.2".parse().unwrap()],
            accept: Default::default(),
        });
        let said = serde_json::to_value(&node).unwrap();
        assert!(said.get("takes").is_none() && said["takes_from"][0]["ips"].is_array());
        assert_eq!(serde_json::from_value::<Node>(said).unwrap(), node);
    }

    #[test]
    fn fail_reasons_are_optional_and_open() {
        let old: ApiError = serde_json::from_str(r#"{"error":"x"}"#).unwrap();
        assert_eq!(old.reason, None);
        // A reason this version does not know
        let new: ApiError =
            serde_json::from_str(r#"{"error":"x","reason":"solar_flare"}"#).unwrap();
        assert_eq!(new.reason, Some(FailReason::Other));
        let s = serde_json::to_string(&ApiError {
            error: "x".into(),
            reason: Some(FailReason::ProxyAuth),
            detail: None,
        })
        .unwrap();
        assert!(s.contains(r#""reason":"proxy_auth""#), "{s}");
    }

    #[test]
    fn tagged_messages() {
        let m = ClientMessage::Endpoints {
            endpoints: vec!["1.2.3.4:41641".parse().unwrap()],
        };
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(s, r#"{"type":"endpoints","endpoints":["1.2.3.4:41641"]}"#);
        assert_eq!(serde_json::from_str::<ClientMessage>(&s).unwrap(), m);

        let node = Node {
            id: 1,
            hostname: "a".into(),
            os: "linux".into(),
            node_key: Key([1; 32]),
            ip: Ipv4Addr::new(100, 64, 0, 1),
            endpoints: vec![],
            online: true,
            exit_node: false,
            dns_name: "a.retail.internal".into(),
            no_files: true,
            no_exit: true,
            refuses_files: true,
            own: true,
            ssh: true,
            takes_ssh: true,
            accept: crate::acl::Accept::Ports {
                ports: vec![crate::acl::PortRule::parse("tcp:22").unwrap()],
            },
            routes: vec!["192.168.1.0/24".parse().unwrap()],
            lan: vec![LanPort {
                mac: [2, 0, 0, 0, 0, 1],
                addr: Ipv4Addr::new(192, 168, 1, 5),
                prefix: 24,
            }],
            relay: true,
            via: Some(Key([2; 32])),
            takes: vec![Takes {
                ips: vec![Ipv4Addr::new(100, 64, 0, 2)],
                accept: crate::acl::Accept::All,
            }],
        };
        let nm = ServerMessage::NetMap(NetMap {
            self_node: node.clone(),
            mesh_cidr: crate::mesh::DEFAULT_CIDR,
            peers: vec![node],
            stun_servers: vec![],
            helper: false,
            expires_at: Some(1),
            expired: false,
            server_addrs: vec!["203.0.113.1:443".into()],
            server_fronts: Some(vec!["https://a.trycloudflare.com".into()]),
            manage: Some("100.64.0.1:41180".parse().unwrap()),
        });
        let s = serde_json::to_string(&nm).unwrap();
        assert!(s.starts_with(r#"{"type":"net_map""#));
        assert_eq!(serde_json::from_str::<ServerMessage>(&s).unwrap(), nm);

        // A netmap from an older server: everything accepted, no names
        let old = r#"{"type":"net_map","self_node":{"id":1,"hostname":"a","os":"linux","node_key":"AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=","ip":"100.64.0.1","endpoints":[],"online":true},"peers":[],"stun_servers":[]}"#;
        let ServerMessage::NetMap(nm) = serde_json::from_str::<ServerMessage>(old).unwrap();
        assert_eq!(nm.mesh_cidr, crate::mesh::DEFAULT_CIDR);
        assert_eq!(nm.self_node.accept, crate::acl::Accept::All);
        assert!(!nm.helper);
        assert!(
            !nm.expired
                && nm.expires_at.is_none()
                && nm.server_addrs.is_empty()
                && nm.self_node.routes.is_empty()
        );
        // None: keep the invite's fronts
        assert!(nm.server_fronts.is_none() && nm.manage.is_none());
        // And an older client's hostinfo
        let ClientMessage::Hostinfo { routes, .. } =
            serde_json::from_str(r#"{"type":"hostinfo","exit_node":true}"#).unwrap()
        else {
            panic!()
        };
        assert!(routes.is_empty());
    }
}
