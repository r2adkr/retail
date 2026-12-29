//! Throughput comes from batching: Linux TUN offload (TSO reads, GRO writes)
//! and quinn-udp's batched receive and GSO send, so a burst to one peer costs
//! one syscall. Hot-path sends wait for socket space instead of dropping,
//! which pushes back on the TUN queue and lets TCP pace itself.
//!
//! Lock order: `peers` → `Peer::tunn` → `Peer::info`. No std lock is held
//! across an `.await`.

use std::collections::HashMap;
use std::io::IoSliceMut;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, Instant};

#[cfg(target_os = "android")]
use crate::android::Tun;
use anyhow::{Context, Result};
use boringtun::noise::errors::WireGuardError;
use boringtun::noise::handshake::parse_handshake_anon;
use boringtun::noise::{Packet, Tunn, TunnResult};
use boringtun::x25519::{PublicKey, StaticSecret};
use quinn_udp::{RecvMeta, Transmit, UdpSocketState};
use rand::RngCore;
use retail_proto::api::{NetMap, Node, PathReason, PeerStatus};
use retail_proto::mesh;
use retail_proto::route::Ipv4Net;
use retail_proto::{Key, TUN_MTU, stun};
use tokio::io::Interest;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
#[cfg(not(target_os = "android"))]
use tun_rs::AsyncDevice as Tun;

use crate::roam::{Fault, Faults};

const KEEPALIVE_SECS: u16 = 25;
/// After this long without an authenticated packet we stop trusting the
/// learned endpoint and spray all candidates again. Longer than a keepalive
/// takes, or an idle path would look lost for a few seconds of every 25.
const ENDPOINT_STALE: Duration = Duration::from_secs(KEEPALIVE_SECS as u64 + 4);
/// The same for a plain WireGuard app, which has no other path to fall back
/// on and may be quiet while its phone sleeps: as long as a session lasts
const PLAIN_STALE: Duration = Duration::from_secs(180);
const DISCOVERY_INTERVAL: Duration = Duration::from_secs(20);
/// Discovery interval until STUN answers, so a public endpoint (what lets
/// peers go direct) is learned soon after UDP is unblocked.
const DISCOVERY_RETRY: Duration = Duration::from_secs(3);
/// While no session exists, the last handshake initiation is re-sent this often
/// (instead of WireGuard's 5 s retry) so NAT holes open within a fraction of a second.
const PUNCH_INTERVAL: Duration = Duration::from_millis(250);
/// boringtun starts a fresh initiation after REKEY_TIMEOUT, so the old one is not re-sent past it
const PUNCH_WINDOW: Duration = Duration::from_secs(5);
/// How long a new path gets to work over UDP alone before the relay joins the
/// race. Short enough to connect within a couple of seconds when UDP is
/// blocked, long enough that a working direct path normally wins outright.
const RELAY_DELAY: Duration = Duration::from_millis(1000);
/// While relayed, how often a keepalive is sent to the direct candidates. One
/// that gets through moves both sides back to the direct path.
const PROBE_INTERVAL: Duration = Duration::from_secs(3);
/// Of the handshakes that probe a lost direct path, each one this many goes
/// by the relay. The peer keeps its last 8 sessions, and each handshake makes
/// one there even if the answer never arrives: without this, the session that
/// the relayed traffic uses is gone after 8 (up to 35 s of silence, measured).
/// It goes there alone at first: the peer answers only the first copy, the way
/// that one came, so one sent directly too would win the race and be lost.
const PROOF_BY_RELAY: u32 = 4;
/// A peer stays on the relay through idle periods (keepalives every 25 s
/// through the relay keep it fresh) instead of flapping back to searching.
const RELAY_STALE: Duration = Duration::from_secs(60);
/// Once the relay has carried a peer, a new search includes it at once
/// instead of giving the direct path its head start again.
const RELAY_REMEMBER: Duration = Duration::from_secs(300);
/// While data is being sent, a direct path that has carried nothing back
/// for this long is treated as lost and traffic fails over. Safe because the
/// receiving side answers data with a keepalive at least every
/// `ACTIVE_KEEPALIVE` (WireGuard's own passive keepalive is 10 s).
const DIRECT_SUSPECT: Duration = Duration::from_secs(3);
/// While receiving data and sending nothing back, send a keepalive this often
const ACTIVE_KEEPALIVE: Duration = Duration::from_secs(1);
/// A peer that keeps sending data through the relay this long after our
/// direct path came up cannot hear us directly (one-way UDP failure).
const RELAY_DATA_GRACE: Duration = Duration::from_secs(2);
/// A datagram passed on by another device (`relay_for_others`): to that
/// device `[VIA_TO][destination's key][WireGuard datagram]`, and from it
/// `[VIA_FROM][source's key][WireGuard datagram]`. WireGuard's first byte is
/// 1 to 4 and STUN's 0 or 1, so these cannot be mistaken for either.
const VIA_TO: u8 = 0xF1;
const VIA_FROM: u8 = 0xF2;
const VIA_HEADER: usize = 33;
/// What a relaying device passes on for each device at most
const VIA_MBIT: u32 = 200;
/// Relaying devices tried at once
const VIA_TRY: usize = 2;
/// While relayed, how often each relaying device gets a keepalive, so both
/// ends keep a fresh direct path to it
const VIA_KEEP: Duration = Duration::from_secs(10);
/// While relayed by the server, how often a keepalive tries the relaying devices
const VIA_PROBE: Duration = Duration::from_secs(2);
/// Large relay frames waiting for the control connection, at most about 1 MB
const RELAY_OUT_QUEUE: usize = 16;
/// Small ones, which go first (`relay::SMALL_FRAME`)
const RELAY_OUT_SMALL: usize = 64;
/// A relay frame and when it was queued
type Queued = (Instant, Vec<u8>);

/// Relay frames for the control connection, in two lanes so small ones go first
struct RelayIn {
    small: mpsc::Sender<Queued>,
    bulk: mpsc::Sender<Queued>,
}

pub struct RelayOut {
    small: mpsc::Receiver<Queued>,
    bulk: mpsc::Receiver<Queued>,
}

impl RelayIn {
    fn lane(&self, frame: &[u8]) -> &mpsc::Sender<Queued> {
        if frame.len() <= retail_proto::relay::SMALL_FRAME {
            &self.small
        } else {
            &self.bulk
        }
    }
}

impl RelayOut {
    /// The next frame, small ones first; those that waited too long are dropped
    pub async fn recv(&mut self) -> Option<Vec<u8>> {
        loop {
            let (at, frame) = tokio::select! {
                biased;
                Some(f) = self.small.recv() => f,
                Some(f) = self.bulk.recv() => f,
                else => return None,
            };
            if at.elapsed() <= retail_proto::relay::MAX_WAIT {
                return Some(frame);
            }
        }
    }

    pub fn try_recv(&mut self) -> Option<Vec<u8>> {
        loop {
            let (at, frame) = self
                .small
                .try_recv()
                .or_else(|_| self.bulk.try_recv())
                .ok()?;
            if at.elapsed() <= retail_proto::relay::MAX_WAIT {
                return Some(frame);
            }
        }
    }
}
/// Large frames mean fewer messages, flushes and wakeups per byte: measured
/// against 16 KB, relayed throughput rose about 60% and CPU per byte fell a
/// third. Kept under the protocol's 64 KiB frame limit.
const RELAY_FRAME_BYTES: usize = 60 * 1024;
/// Fits a relay frame of `relay::SMALL_FRAME` with its header
const SMALL_DATAGRAM: usize = retail_proto::relay::SMALL_FRAME - 64;
/// Most time udp-send waits for relay queue room per job. Short waits pace
/// bulk relay traffic without loss. Past this budget relay frames are dropped,
/// so a stalled relay delays direct traffic to other peers by at most this
/// much per job.
const RELAY_JOB_WAIT: Duration = Duration::from_millis(2);
/// Most time udp-send waits per job for a full network card queue
const QUEUE_WAIT: Duration = Duration::from_millis(5);
const MAX_PACKET: usize = 65536;
/// Handshakes to a silent peer after sleep or a new network, one per
/// `roam::LOOK`: Wi-Fi can take some seconds to carry packets again
const GREET_TRIES: u32 = 5;
/// Handshake initiations per second that get a Diffie-Hellman without proof
/// of their source address; past it senders must first echo a cookie
const HANDSHAKE_RATE_LIMIT: u64 = 100;
/// Initiations per second, with a burst, one address may have answered once
/// it holds a cookie (as kernel WireGuard): a replayed one costs a Diffie-Hellman
const HANDSHAKES_PER_SOURCE: f32 = 20.0;
const HANDSHAKE_BURST: f32 = 5.0;
/// boringtun derives session indices as `peer_index << 8 | n`, so peer indices are 24-bit
const INDEX_MASK: u32 = 0x00FF_FFFF;
const SOCKET_BUFFER: usize = 8 << 20;
/// Slots per TUN read: tun-rs needs more than 65535/MTU to split a full TSO
/// super-packet
const TUN_READ: usize = 64;
/// Packets per transmit job, up to two super-packets
const TUN_BATCH: usize = 2 * TUN_READ;
/// Packets per receive batch: about two GRO trains of 64 KB
const RX_BATCH: usize = 128;
/// A batch grows past `RX_BATCH` for a train of small datagrams (TCP
/// acknowledgements can fill 64 KB with hundreds), up to this many
const RX_BATCH_MAX: usize = 1024;
/// Jobs in flight per crypto worker and direction. With 2 the stages starve
/// each other and throughput drops ~30-45% (docs/DESIGN.md §12), so only the
/// smallest memory limits go below 4.
const PIPELINE_DEPTH: usize = 4;
/// recvmmsg slots per call when each slot holds a GRO train of up to 64 KB
const RX_SLOTS_GRO: usize = 8;
/// Memory the daemon needs besides data-plane buffers, on top of what it
/// uses when the data plane starts: control connection, TLS, relay frames.
const MEMORY_OVERHEAD: u64 = 1536 * 1024;
/// How often a process above its memory limit returns freed memory to the OS
const MEMORY_CHECK: Duration = Duration::from_secs(10);
const RX_SLOTS: usize = 32;
const MAX_CRYPTO_WORKERS: usize = 4;
/// Measured +13-16% throughput (docs/DESIGN.md §12) on Linux with TUN offload,
/// UDP GRO (jobs of ~40 packets) and at least 4 cores. Elsewhere jobs can be
/// single packets and a per-packet handoff costs more than it saves, so the
/// default there is 1.
const DEFAULT_CRYPTO_WORKERS: usize = 2;
const ENCRYPT_STAGES: [&str; MAX_CRYPTO_WORKERS] = ["encrypt", "encrypt1", "encrypt2", "encrypt3"];
const DECRYPT_STAGES: [&str; MAX_CRYPTO_WORKERS] = ["decrypt", "decrypt1", "decrypt2", "decrypt3"];
/// Per-packet buffer: MTU plus room for the virtio header and WireGuard overhead
const PKT_BUF: usize = 1536;
const MAX_GSO_BYTES: usize = 64000;
/// Bytes in front of each IP packet handed to tun-rs (the virtio-net header on Linux)
#[cfg(target_os = "linux")]
const TUN_OFFSET: usize = tun_rs::VIRTIO_NET_HDR_LEN;
#[cfg(target_os = "linux")]
const _: () = assert!(TUN_OFFSET == crate::gro::VNET_HDR_LEN);
#[cfg(not(target_os = "linux"))]
const TUN_OFFSET: usize = 0;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Src {
    Udp(SocketAddr),
    /// Through the control server's relay
    Relay,
    /// Through another device (its key and address)
    Via(Key, SocketAddr),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Route {
    /// A UDP endpoint authenticated recently
    Direct(SocketAddr),
    /// Only the relay has carried authenticated packets recently
    Relay,
    /// Relayed by another device at this address (from `Engine::route_of`)
    Via(SocketAddr),
    /// Nothing works yet: try every candidate, and the relay too once the
    /// direct attempt has had `RELAY_DELAY` to succeed.
    Search { relay: bool },
}

fn is_handshake_init(p: &[u8]) -> bool {
    p.len() == 148 && p[..4] == [1, 0, 0, 0]
}

/// Receiver session index of a transport-data message
fn data_receiver_index(p: &[u8]) -> Option<u32> {
    if p.len() >= 32 && p[..4] == [4, 0, 0, 0] {
        Some(u32::from_le_bytes([p[4], p[5], p[6], p[7]]))
    } else {
        None
    }
}

/// What terminals need to know about a device
#[derive(Debug, Clone, PartialEq)]
pub struct SshPeer {
    pub key: Key,
    pub ip: Ipv4Addr,
    /// The first part of its name in the network
    pub name: String,
    /// What it calls itself, which the apps show
    pub hostname: String,
    pub own: bool,
    /// We are one of the administrator's own, and it is not
    pub guest: bool,
    /// It may ask us for a terminal, and we it
    pub may_ask: bool,
    pub takes: bool,
}

impl SshPeer {
    /// `we_own`: this device is one of the administrator's own
    fn new(key: Key, info: &PeerInfo, we_own: bool) -> Self {
        SshPeer {
            key,
            ip: info.ip,
            name: network_name(&info.dns_name),
            hostname: info.hostname.clone(),
            own: info.own,
            guest: we_own && !info.own,
            may_ask: info.ssh,
            takes: info.takes_ssh,
        }
    }
}

/// The first part of a name in the network: only what the server makes names
/// of itself. Remembered names are compared with it, and it is part of
/// commands the user is shown.
pub fn network_name(dns_name: &str) -> String {
    let name = dns_name.split('.').next().unwrap_or_default();
    let name: String = (name.chars())
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(63)
        .collect();
    match name.trim_matches('-') {
        "" => "device".into(),
        name => name.to_ascii_lowercase(),
    }
}

struct PeerInfo {
    hostname: String,
    dns_name: String,
    ip: Ipv4Addr,
    online: bool,
    /// The peer offers to route internet traffic
    exit_node: bool,
    /// Groups: we take no files from it, and it none from us
    no_files: bool,
    refuses_files: bool,
    /// One of the administrator's own devices, as this one is
    own: bool,
    /// Groups: it may ask us for a terminal, and we it
    ssh: bool,
    takes_ssh: bool,
    candidates: Vec<SocketAddr>,
    endpoint: Option<SocketAddr>,
    /// Last authenticated packet over UDP (from `endpoint`)
    last_rx: Option<Instant>,
    /// Last authenticated packet through the relay
    relay_rx: Option<Instant>,
    /// Since when no path has worked (starts the relay race)
    searching_since: Option<Instant>,
    last_probe: Option<Instant>,
    /// Last handshake initiation we produced, kept for fast re-sends while punching
    last_init: Option<(Vec<u8>, Instant)>,
    /// Data byte counters as last seen by the timer loop, and when they moved
    tx_seen: u64,
    rx_seen: u64,
    tx_at: Option<Instant>,
    rx_at: Option<Instant>,
    keepalive_at: Option<Instant>,
    /// When the timer loop last looked at the counters
    looked: Option<Instant>,
    /// Since when we have been sending without hearing anything (at most one
    /// tick too early)
    unanswered: Option<Instant>,
    direct_since: Option<Instant>,
    /// Last data (not keepalives) from the peer over UDP and over the relay
    udp_data_at: Option<Instant>,
    relay_data_at: Option<Instant>,
    /// Set when the direct path was lost while sending. Receiving over UDP
    /// then only proves the peer reaches us, so direct is trusted again only
    /// after a handshake answered over UDP.
    needs_proof: bool,
    /// Handshakes sent for that
    proofs: u32,
    ping: crate::ping::Log,
    /// Its local networks, for waking it (see `lan`)
    lan: Vec<retail_proto::api::LanPort>,
    /// It passes on traffic between other devices
    relay: bool,
    /// The device that last passed on an authenticated packet from it: key,
    /// address, when
    via: Option<(Key, SocketAddr, Instant)>,
    /// Last keepalive sent while it relays for us
    via_kept: Option<Instant>,
    /// Last keepalive sent to it through the relaying devices
    via_probe: Option<Instant>,
    /// See `Peer::plain`
    plain: bool,
}

/// What to send to a relayed peer's direct addresses
enum Probe {
    Keepalive,
    /// To prove both directions
    Handshake,
    /// One by the relay alone (see `PROOF_BY_RELAY`)
    Renewal,
}

#[derive(PartialEq)]
enum Liveness {
    Fine,
    /// Data arrives and nothing goes back: send a keepalive so the sender
    /// can tell the path works.
    Keepalive,
    /// The direct path went quiet while we were sending: fail over
    Lost,
}

impl PeerInfo {
    fn fresh(&self) -> bool {
        let stale = if self.plain {
            PLAIN_STALE
        } else {
            ENDPOINT_STALE
        };
        self.last_rx.is_some_and(|t| t.elapsed() < stale)
    }

    fn relay_fresh(&self) -> bool {
        self.relay_rx.is_some_and(|t| t.elapsed() < RELAY_STALE)
    }

    /// The direct endpoint, if it works in both directions as far as we can tell
    fn direct_ok(&self) -> Option<SocketAddr> {
        if self.needs_proof || !self.fresh() {
            return None;
        }
        if self.one_way() {
            return None;
        }
        self.endpoint
    }

    /// Peer data still arriving over the relay, well after our direct path came
    /// up and more recently than over UDP, means it cannot hear us directly
    fn one_way(&self) -> bool {
        matches!((self.relay_data_at, self.direct_since), (Some(relay), Some(since))
            if relay > since + RELAY_DATA_GRACE && self.udp_data_at.is_none_or(|udp| relay > udp))
    }

    /// `here_public`: this device knows a public address of its own
    fn path_reason(&self, here_public: bool, mesh: Ipv4Net) -> PathReason {
        if let Some(ep) = self.direct_ok() {
            return if public_ip(ep.ip(), mesh) {
                PathReason::Internet
            } else {
                PathReason::Lan
            };
        }
        if !self.online {
            PathReason::PeerOffline
        } else if self.needs_proof {
            PathReason::DirectLost
        } else if self.fresh() && self.one_way() {
            PathReason::OneWay
        } else if !self.uses_relay() {
            PathReason::Connecting
        } else if !here_public {
            PathReason::UdpBlockedHere
        } else if !self.candidates.iter().any(|a| public_ip(a.ip(), mesh)) {
            PathReason::PeerNoAddress
        } else {
            PathReason::PunchFailed
        }
    }

    fn uses_relay(&self) -> bool {
        self.direct_ok().is_none() && (self.relay_fresh() || self.needs_proof)
    }

    /// Another device relays it, and has recently
    fn via_fresh(&self) -> Option<(Key, SocketAddr)> {
        self.via
            .filter(|v| v.2.elapsed() < RELAY_STALE)
            .map(|(k, a, _)| (k, a))
    }

    /// The last handshake that probed a lost direct path went by the relay.
    /// `server`: the server's relay can be used.
    fn renewing(&self, server: bool) -> bool {
        self.proofs.is_multiple_of(PROOF_BY_RELAY) && (server || self.via_fresh().is_some())
    }

    /// The direct path does not work: it is used again only after a
    /// handshake answered over UDP
    fn distrust(&mut self) {
        self.last_rx = None;
        self.unanswered = None;
        self.needs_proof = true;
        self.proofs = 0;
    }

    /// Online and reached through a relay, or about to be
    fn wants_relay(&self) -> bool {
        self.online
            && (self.uses_relay()
                || self
                    .searching_since
                    .is_some_and(|s| s.elapsed() >= RELAY_DELAY))
    }
}

pub struct Peer {
    key: Key,
    index: u32,
    tunn: Mutex<Tunn>,
    info: Mutex<PeerInfo>,
    /// This peer is our selected exit node: packets from it may carry any
    /// internet (non-mesh) source address.
    is_exit: AtomicBool,
    /// What we take from it (access rules)
    filter: Arc<crate::filter::Filter>,
    /// The user has not let it in (`trust`): nothing passes
    held: AtomicBool,
    /// Networks we reach through it (subnet routes we accepted)
    routes: RwLock<Arc<[Ipv4Net]>>,
    /// What this device passes on from it for others
    passed_on: crate::shaper::Limiter,
    /// Bytes of streams to and from it, counted while `Engine::smooth` is on
    live: AtomicU64,
    /// A plain WireGuard app whose only tunnel is to this device. Nothing of
    /// retail's own reaches it: no relay, no pings. This device passes on
    /// what it and the others say to each other.
    plain: bool,
    /// For a plain one: what it takes from each of the others, by address
    takes: RwLock<HashMap<Ipv4Addr, Arc<crate::filter::Filter>>>,
    /// Addresses of the plain ones that this peer passes on for
    behind: RwLock<Arc<[Ipv4Addr]>>,
}

impl Peer {
    /// A panic while it was held must not take the rest of retaild along: at
    /// worst this tunnel shakes hands again
    fn tunn(&self) -> MutexGuard<'_, Tunn> {
        self.tunn.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A plain WireGuard app reached through another device
struct Behind {
    key: Key,
    hostname: String,
    dns_name: String,
    ip: Ipv4Addr,
    online: bool,
    /// The device passing its traffic on
    hub: Arc<Peer>,
    /// What we take from it (access rules)
    filter: Arc<crate::filter::Filter>,
    held: bool,
}

/// What becomes of a packet from a peer
#[derive(PartialEq)]
enum Fate {
    /// For this device, or for it to forward
    Ours,
    /// Went on to another device
    PassedOn,
    Dropped,
}

/// The IPv4 packet at the front of a buffer, as long as it says it is
fn ip_packet(b: &[u8]) -> &[u8] {
    let len = b
        .get(2..4)
        .map_or(0, |l| usize::from(u16::from_be_bytes([l[0], l[1]])));
    b.get(..len).unwrap_or_default()
}

/// Source and destination of an IPv4 packet
fn addresses(p: &[u8]) -> Option<(Ipv4Addr, Ipv4Addr)> {
    let a: [u8; 8] = p.get(12..20)?.try_into().ok()?;
    Some((
        Ipv4Addr::new(a[0], a[1], a[2], a[3]),
        Ipv4Addr::new(a[4], a[5], a[6], a[7]),
    ))
}

impl Peer {
    fn route(&self) -> Route {
        let mut info = self.info.lock().unwrap();
        if let Some(ep) = info.direct_ok() {
            return Route::Direct(ep);
        }
        if info.uses_relay() {
            return Route::Relay;
        }
        let since = *info.searching_since.get_or_insert_with(Instant::now);
        let relay_known = info.relay_rx.is_some_and(|t| t.elapsed() < RELAY_REMEMBER);
        Route::Search {
            relay: !self.plain && (relay_known || since.elapsed() >= RELAY_DELAY),
        }
    }

    /// `tx` and `rx` are the session's data byte counters
    fn check_liveness(&self, tx: u64, rx: u64) -> Liveness {
        if self.plain {
            return Liveness::Fine; // WireGuard's own timers do
        }
        let mut info = self.info.lock().unwrap();
        let now = Instant::now();
        let looked = info.looked.replace(now);
        if tx != info.tx_seen {
            info.tx_seen = tx;
            info.tx_at = Some(now);
            // What was heard since the last look may be the answer already
            let heard = match info.direct_ok() {
                Some(_) => info.last_rx,
                None => info.via.map(|(_, _, at)| at),
            };
            let silent = heard.is_none_or(|t| looked.is_some_and(|l| t < l));
            if silent && info.unanswered.is_none() {
                info.unanswered = looked;
            }
        }
        if rx != info.rx_seen {
            info.rx_seen = rx;
            info.rx_at = Some(now);
        }
        let recent =
            |t: Option<Instant>| t.is_some_and(|t| now.duration_since(t) < ACTIVE_KEEPALIVE);
        let silent = info
            .unanswered
            .is_some_and(|t| now.duration_since(t) >= DIRECT_SUSPECT);
        if silent && recent(info.tx_at) {
            if info.direct_ok().is_some() {
                tracing::info!(peer = %info.hostname, "direct path lost; failing over to the relay");
                // Go straight to the relay since the peer was reachable a moment ago
                info.distrust();
                return Liveness::Lost;
            }
            if info.via.take().is_some() {
                tracing::info!(peer = %info.hostname, "relay through another device lost");
                info.unanswered = None;
                return Liveness::Lost;
            }
        }
        if recent(info.rx_at) && !recent(info.tx_at) && !recent(info.keepalive_at) {
            info.keepalive_at = Some(now);
            return Liveness::Keepalive;
        }
        Liveness::Fine
    }

    fn candidates(&self) -> Vec<SocketAddr> {
        let info = self.info.lock().unwrap();
        let mut v = info.candidates.clone();
        if let Some(ep) = info.endpoint
            && !v.contains(&ep)
        {
            v.push(ep);
        }
        // On an IPv6-only network IPv4 peers are reached through NAT64
        if let Some(prefix) = crate::happy::nat64_cached() {
            let synthesized: Vec<SocketAddr> = v
                .iter()
                .filter_map(|a| crate::happy::synthesize(prefix, *a))
                .collect();
            for a in synthesized {
                if !v.contains(&a) {
                    v.push(a);
                }
            }
        }
        v
    }

    fn is_fresh(&self) -> bool {
        self.info.lock().unwrap().direct_ok().is_some()
    }

    /// Records an authenticated packet, `data` meaning it carried an IP packet.
    /// A UDP source becomes the direct endpoint and takes over from the relay
    /// at once. Returns true when this brings a direct path up.
    #[must_use]
    fn mark_rx(&self, src: Src, data: bool) -> bool {
        let mut info = self.info.lock().unwrap();
        let now = Instant::now();
        let mut up = false;
        match src {
            Src::Udp(addr) => {
                if data {
                    info.udp_data_at = Some(now);
                }
                if info.needs_proof {
                    // See `confirm_direct`. Where it is now, which may be an
                    // address only its packets tell, is where to ask.
                    info.endpoint = Some(addr);
                    return false;
                }
                info.unanswered = None;
                let stale = !info.fresh();
                if info.endpoint != Some(addr) || stale {
                    tracing::info!(peer = %info.hostname, src = %addr, "direct path up");
                    info.endpoint = Some(addr);
                    info.direct_since = Some(now);
                    up = true;
                }
                info.last_rx = Some(now);
            }
            Src::Relay => {
                if data {
                    info.relay_data_at = Some(now);
                }
                if !info.relay_fresh() && !info.fresh() {
                    tracing::info!(peer = %info.hostname, "relay path up");
                }
                info.relay_rx = Some(now);
            }
            // Counts as the relay, which `Engine::route_of` then sends through it
            Src::Via(key, addr) => {
                if data {
                    info.relay_data_at = Some(now);
                }
                if info.via_fresh().is_none() && !info.fresh() {
                    tracing::info!(peer = %info.hostname, via = %addr, "relay path up through another device");
                }
                info.relay_rx = Some(now);
                info.via = Some((key, addr, now));
                // Otherwise this would hide a dead direct path
                if info.direct_ok().is_none() {
                    info.unanswered = None;
                }
            }
        }
        info.searching_since = None;
        up
    }

    /// Called when a handshake we started over UDP was answered over UDP from
    /// `addr`, which proves the direct path both ways.
    fn confirm_direct(&self, addr: SocketAddr) {
        let mut info = self.info.lock().unwrap();
        let now = Instant::now();
        if info.needs_proof {
            tracing::info!(peer = %info.hostname, src = %addr, "direct path confirmed both ways");
        }
        info.needs_proof = false;
        info.unanswered = None;
        info.endpoint = Some(addr);
        info.last_rx = Some(now);
        info.direct_since = Some(now);
        info.searching_since = None;
    }

    /// While the peer is reached through the relay, says whether a direct
    /// probe is due (and notes that one is being sent), and which. `server`:
    /// see `PeerInfo::renewing`.
    fn probe_due(&self, server: bool) -> Option<Probe> {
        let mut info = self.info.lock().unwrap();
        if !info.uses_relay()
            || info
                .last_probe
                .is_some_and(|t| t.elapsed() < PROBE_INTERVAL)
        {
            return None;
        }
        info.last_probe = Some(Instant::now());
        if !info.needs_proof {
            return Some(Probe::Keepalive);
        }
        info.proofs += 1;
        Some(if info.renewing(server) {
            Probe::Renewal
        } else {
            Probe::Handshake
        })
    }

    /// The handshake that last probed a lost direct path, to be sent there
    /// once more while there is data to send. It may have been lost itself,
    /// and a peer that has seen it ignores the copy. One that went by the relay
    /// gets time to arrive there first.
    fn proof_again(&self, server: bool) -> Option<(Vec<u8>, SocketAddr)> {
        let info = self.info.lock().unwrap();
        let recent = |t: Option<Instant>, d| t.is_some_and(|t| t.elapsed() < d);
        if !info.needs_proof || !recent(info.tx_at, ACTIVE_KEEPALIVE) {
            return None;
        }
        let (init, at) = info.last_init.as_ref()?;
        if info.renewing(server) && at.elapsed() < RELAY_DELAY {
            return None;
        }
        (at.elapsed() < PROBE_INTERVAL).then_some((init.clone(), info.endpoint?))
    }

    /// Where the peer was before its direct path was lost
    fn lost_endpoint(&self) -> Option<SocketAddr> {
        let info = self.info.lock().unwrap();
        info.endpoint.filter(|_| info.needs_proof)
    }

    fn ip(&self) -> Ipv4Addr {
        self.info.lock().unwrap().ip
    }

    fn held(&self) -> bool {
        self.held.load(Ordering::Relaxed)
    }

    fn routes(&self) -> Arc<[Ipv4Net]> {
        self.routes.read().unwrap().clone()
    }

    fn behind(&self) -> Arc<[Ipv4Addr]> {
        self.behind.read().unwrap().clone()
    }

    /// The access rules of a plain one, for each of the others
    fn set_takes(
        &self,
        takes: &[retail_proto::api::Takes],
        filter: impl Fn(Ipv4Addr) -> Arc<crate::filter::Filter>,
    ) {
        let each = (takes.iter()).flat_map(|t| t.ips.iter().map(move |ip| (*ip, &t.accept)));
        let takes = each.map(|(ip, accept)| {
            let filter = filter(ip);
            filter.set(accept);
            (ip, filter)
        });
        *self.takes.write().unwrap() = takes.collect();
    }

    fn allowed_src<'a>(
        &self,
        mesh: Ipv4Net,
        routes: &'a [Ipv4Net],
        foreign: &'a [Ipv4Net],
        behind: &'a [Ipv4Addr],
    ) -> crate::crypto::AllowedSrc<'a> {
        crate::crypto::AllowedSrc {
            ip: self.ip(),
            mesh,
            internet: self.is_exit.load(Ordering::Relaxed),
            routes,
            foreign,
            behind,
        }
    }
}

#[derive(Default)]
struct PeerTable {
    by_key: HashMap<Key, Arc<Peer>>,
    by_ip: HashMap<Ipv4Addr, Arc<Peer>>,
    by_index: HashMap<u32, Arc<Peer>>,
    /// Plain WireGuard apps reached through one of the peers
    behind: HashMap<Ipv4Addr, Arc<Behind>>,
    /// Selected exit node if it is in the netmap. Gets every packet for an
    /// address outside the mesh.
    exit: Option<Arc<Peer>>,
    /// Routed networks and their routers, longest prefix first
    routes: Vec<(Ipv4Net, Arc<Peer>)>,
    /// The same networks, which the exit node may not send from
    routed: Option<Arc<[Ipv4Net]>>,
}

impl PeerTable {
    fn routed(&self, dst: Ipv4Addr) -> Option<&Arc<Peer>> {
        self.routes
            .iter()
            .find(|(r, _)| r.contains(dst))
            .map(|(_, p)| p)
    }

    fn select_exit(&mut self, key: Option<Key>) {
        // One not let in carries nothing, and nothing goes around it either
        let exit = |p: &Arc<Peer>| Some(p.key) == key && !p.held();
        for p in self.by_key.values() {
            p.is_exit.store(exit(p), Ordering::Relaxed);
        }
        self.exit = self.by_key.values().find(|p| exit(p)).cloned();
    }
}

pub struct EngineConfig {
    pub private_key: StaticSecret,
    pub ip: Ipv4Addr,
    pub prefix_len: u8,
    pub listen_port: u16,
    pub tun_name: Option<String>,
    /// Memory budget in MiB. `None` sizes buffers for throughput.
    pub memory_limit_mb: Option<u32>,
}

/// Data-plane buffer sizing: crypto workers per direction, jobs in flight
/// per worker, receive slots per recvmmsg call.
#[derive(Clone, Copy, Debug, PartialEq)]
struct BufferPlan {
    workers: usize,
    depth: usize,
    rx_slots: usize,
}

impl BufferPlan {
    /// Receive buffers besides the slots. Where each holds one datagram (no
    /// GRO), a job can still take everything one receive returned.
    fn spare(self, slot_len: usize) -> usize {
        let per_job = if slot_len > PKT_BUF { 1 } else { self.rx_slots };
        self.workers * (self.depth + 1) * per_job
    }

    /// Bytes of buffers this plan allocates (`slot_len`: bytes per receive slot)
    fn bytes(self, slot_len: usize) -> u64 {
        let tx_job = TUN_BATCH * PKT_BUF + TUN_BATCH * (TUN_MTU as usize + crate::crypto::OVERHEAD);
        let rx_batch = RX_BATCH * PKT_BUF;
        let jobs = self.workers * self.depth;
        let spare = self.spare(slot_len);
        (jobs * (tx_job + rx_batch) + (spare + self.rx_slots) * slot_len) as u64
    }
}

/// Plans from fastest to leanest
const PLANS: [BufferPlan; 5] = [
    BufferPlan {
        workers: 4,
        depth: PIPELINE_DEPTH,
        rx_slots: RX_SLOTS_GRO,
    },
    BufferPlan {
        workers: 2,
        depth: PIPELINE_DEPTH,
        rx_slots: RX_SLOTS_GRO,
    },
    BufferPlan {
        workers: 1,
        depth: PIPELINE_DEPTH,
        rx_slots: RX_SLOTS_GRO,
    },
    BufferPlan {
        workers: 1,
        depth: PIPELINE_DEPTH,
        rx_slots: 4,
    },
    BufferPlan {
        workers: 1,
        depth: 2,
        rx_slots: 2,
    },
];

/// Without a limit returns the measured default, otherwise
/// the fastest plan whose buffers fit the budget left after `base` bytes.
fn buffer_plan(limit_mb: Option<u32>, batched: bool, slot_len: usize, base: u64) -> BufferPlan {
    let workers = crypto_workers(batched);
    let slots = if slot_len > PKT_BUF {
        RX_SLOTS_GRO
    } else {
        RX_SLOTS
    };
    let Some(limit) = limit_mb else {
        return BufferPlan {
            workers,
            depth: PIPELINE_DEPTH,
            rx_slots: slots,
        };
    };
    let budget = (u64::from(limit) << 20).saturating_sub(base + MEMORY_OVERHEAD);
    // More workers than the machine and the environment allow never help
    let max_workers =
        if std::env::var_os("RETAIL_CRYPTO_THREADS").is_some() || (batched && cores() >= 4) {
            workers.max(if batched {
                MAX_CRYPTO_WORKERS.min(cores() / 2).max(1)
            } else {
                1
            })
        } else {
            1
        };
    let fits = PLANS
        .iter()
        .map(|p| BufferPlan {
            rx_slots: if slots == RX_SLOTS {
                RX_SLOTS
            } else {
                p.rx_slots
            },
            ..*p
        })
        .filter(|p| p.workers <= max_workers)
        .find(|p| p.bytes(slot_len) <= budget);
    match fits {
        Some(p) => p,
        None => {
            let p = PLANS[PLANS.len() - 1];
            tracing::warn!(
                limit_mb = limit,
                "memory limit is below what the data plane needs; using the smallest buffers"
            );
            BufferPlan {
                rx_slots: if slots == RX_SLOTS {
                    RX_SLOTS
                } else {
                    p.rx_slots
                },
                ..p
            }
        }
    }
}

fn cores() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

#[derive(Default)]
struct Stats {
    tun_reads: AtomicU64,
    tun_read_pkts: AtomicU64,
    udp_sends: AtomicU64,
    udp_send_segs: AtomicU64,
    udp_recvs: AtomicU64,
    udp_recv_dgrams: AtomicU64,
    tun_writes: AtomicU64,
    tun_write_pkts: AtomicU64,
    /// Nanoseconds each stage spent working (busy) or blocked on the next stage (wait)
    busy_tun_read: AtomicU64,
    wait_tun_read: AtomicU64,
    busy_udp_send: AtomicU64,
    busy_udp_recv: AtomicU64,
    wait_udp_recv: AtomicU64,
    busy_tun_write: AtomicU64,
    crypto_tx: AtomicU64,
    crypto_rx: AtomicU64,
}

impl Stats {
    fn add(counter: &AtomicU64, n: usize) {
        counter.fetch_add(n as u64, Ordering::Relaxed);
    }

    fn time(counter: &AtomicU64, since: Instant) {
        counter.fetch_add(since.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    fn take_stages(&self, window: Duration) -> String {
        let pct =
            |c: &AtomicU64| c.swap(0, Ordering::Relaxed) as f64 / window.as_nanos() as f64 * 100.0;
        format!(
            "tun-read busy {:.0}% wait-next {:.0}% | udp-send busy {:.0}% | udp-recv busy {:.0}% wait-next {:.0}% | tun-write busy {:.0}% | crypto tx {:.0}% rx {:.0}%",
            pct(&self.busy_tun_read),
            pct(&self.wait_tun_read),
            pct(&self.busy_udp_send),
            pct(&self.busy_udp_recv),
            pct(&self.wait_udp_recv),
            pct(&self.busy_tun_write),
            pct(&self.crypto_tx),
            pct(&self.crypto_rx),
        )
    }

    fn take_line(&self) -> Option<String> {
        let t = |c: &AtomicU64| c.swap(0, Ordering::Relaxed);
        let (tr, trp, us, uss, ur, urd, tw, twp) = (
            t(&self.tun_reads),
            t(&self.tun_read_pkts),
            t(&self.udp_sends),
            t(&self.udp_send_segs),
            t(&self.udp_recvs),
            t(&self.udp_recv_dgrams),
            t(&self.tun_writes),
            t(&self.tun_write_pkts),
        );
        if trp + urd == 0 {
            return None;
        }
        let avg = |n: u64, d: u64| if d == 0 { 0.0 } else { n as f64 / d as f64 };
        Some(format!(
            "tun read {trp} pkts/{tr} calls ({:.1}), udp send {uss} segs/{us} calls ({:.1}), \
             udp recv {urd} dgrams/{ur} calls ({:.1}), tun write {twp} pkts/{tw} writes ({:.1})",
            avg(trp, tr),
            avg(uss, us),
            avg(urd, ur),
            avg(twp, tw)
        ))
    }
}

pub struct Engine {
    stats: Stats,
    /// Whether every TUN read/write carries a virtio-net header (Linux offload)
    vnet_hdr: bool,
    private: StaticSecret,
    public: PublicKey,
    self_ip: Ipv4Addr,
    mesh: Ipv4Net,
    dns_ip: Ipv4Addr,
    listen_port: u16,
    udp: UdpSocket,
    udp_state: UdpSocketState,
    tun: Tun,
    _tun_guard: crate::happy::TunGuard,
    peers: RwLock<PeerTable>,
    filters: crate::filter::Filters,
    next_index: AtomicU32,
    pub control_connected: AtomicBool,
    stun_servers: Mutex<Vec<String>>,
    stun_pending: Mutex<HashMap<stun::TransactionId, Instant>>,
    /// Public endpoints learned via STUN: [IPv4, IPv6]
    stun_public: Mutex<[Option<(SocketAddr, Instant)>; 2]>,
    /// The UDP socket is IPv6 with IPv4 mapped in (both families usable)
    dual_stack: bool,
    endpoints: watch::Sender<Vec<SocketAddr>>,
    relay_out: RelayIn,
    relay_out_rx: Mutex<Option<RelayOut>>,
    /// User's choice, kept even while the peer is absent from the netmap
    exit_pref: Mutex<Option<Key>>,
    advertise_exit: watch::Sender<bool>,
    /// Passes on traffic between other devices (`relay_for_others`)
    relay_others: watch::Sender<bool>,
    /// What this device sends over its line: the tunnel's datagrams, and the
    /// internet traffic it forwards as an exit node
    pub upload: crate::shaper::Limiter,
    /// Streams go before the rest of it
    smooth: crate::smooth::Smooth,
    smooth_changed: tokio::sync::Notify,
    /// The system takes marks on datagrams that should go first
    #[cfg(target_os = "macos")]
    marks: bool,
    /// When this device last woke one on its network for a peer
    last_wake: Mutex<Option<Instant>>,
    /// Said once: the tunnel's own datagrams came back out of the TUN device
    looped_warned: AtomicBool,
    /// Networks this device offers to route
    advertise_routes: watch::Sender<Vec<Ipv4Net>>,
    /// Networks the server approved for this device, as last told
    granted_routes: RwLock<Vec<Ipv4Net>>,
    /// Networks this device routes: approved and still offered here
    own_routes: RwLock<Arc<[Ipv4Net]>>,
    /// What the system's routes and forwarding should follow
    route_state: watch::Sender<RouteState>,
    /// This device's key: when it expires, and whether it has
    key_state: Mutex<(Option<i64>, bool)>,
    /// Where this device may manage the network
    manage: Mutex<Option<std::net::SocketAddrV4>>,
    /// Where the server says it is reachable now
    server_addrs: watch::Sender<Vec<String>>,
    /// The HTTPS URLs that forward to it, once a server (1.0.1 on) says
    server_fronts: watch::Sender<Option<Vec<String>>>,
    /// Tells the control loop to reconnect so its socket picks up new routes
    pub control_reset: tokio::sync::Notify,
    /// Tells it to find out now whether the connection still works
    pub control_check: tokio::sync::Notify,
    memory_limit_mb: Option<u32>,
    extra_endpoints: Mutex<Vec<SocketAddr>>,
    /// Starts a discovery round now (new STUN servers, new control address)
    stun_now: tokio::sync::Notify,
    /// The control server address that answered. STUN goes there unless the
    /// netmap names STUN servers, since of an invite's several addresses only
    /// this one is known to be reachable.
    control_addr: Mutex<Option<SocketAddr>>,
    /// How the control connection reaches the server, while connected
    control_via: Mutex<Option<String>>,
    /// Why the last try to reach the server failed, until one works, and
    /// since when tries have failed
    control_problem: Mutex<Option<(retail_proto::api::ConnectionProblem, Instant)>>,
    /// Checks handshake initiations' mac1 before the expensive part and,
    /// under load, makes senders prove their address with a cookie
    mac1: boringtun::noise::rate_limiter::RateLimiter,
    /// Per address: tokens left and when they were counted
    handshake_sources: Mutex<HandshakeSources>,
    /// MagicDNS names of this device and its peers
    names: RwLock<crate::magicdns::Names>,
    self_dns_name: Mutex<String>,
    /// This is one of the administrator's own devices, as the server says.
    /// `None` until it has said.
    self_own: Mutex<Option<bool>>,
    /// Whom the user of this device lets in
    trust: std::sync::OnceLock<Arc<crate::trust::Trust>>,
    /// What the server said last, to look at it again
    last_netmap: Mutex<Option<NetMap>>,
    applying: Mutex<()>,
    /// Counts the tables of devices, after each is in use
    pub table_changed: watch::Sender<u64>,
    /// Queries to the MagicDNS address, for `dns_loop`
    dns_queries: mpsc::Sender<Vec<u8>>,
    dns_queries_rx: Mutex<Option<mpsc::Receiver<Vec<u8>>>>,
    /// The server asks this device to be its helper node
    helper_role: watch::Sender<bool>,
    /// Our helper code while we are one, for the control connection to send
    helper_code: watch::Sender<Option<String>>,
    /// Forwarding for the mesh through our own network stack, where the
    /// system has no NAT (`forward`)
    forward: RwLock<Option<Arc<crate::forward::Forward>>>,
    /// For the stages that read, until they start
    reactors: Mutex<Option<Reactors>>,
}

impl Engine {
    pub async fn new(cfg: EngineConfig) -> Result<Self> {
        let mesh = Ipv4Net::new(cfg.ip, cfg.prefix_len).context("invalid mesh prefix length")?;
        mesh::validate(mesh).map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            mesh::is_device_ip(mesh, cfg.ip),
            "{} is reserved on {mesh}",
            cfg.ip
        );
        Self::validate_mesh_network(mesh)?;
        Self::open(cfg)
    }

    fn open(cfg: EngineConfig) -> Result<Self> {
        let own = Reactors::new()?;
        let tun = {
            let _in = own.as_ref().map(|r| r.tun.enter());
            Self::open_tun(&cfg)?
        };
        Self::with_tun(cfg, tun, own)
    }

    #[cfg(target_os = "android")]
    fn open_tun(cfg: &EngineConfig) -> Result<Tun> {
        let mesh = Ipv4Net::new(cfg.ip, cfg.prefix_len).context("invalid mesh prefix length")?;
        Tun::open(cfg.ip, mesh, TUN_MTU).context("opening the tunnel")
    }

    #[cfg(not(target_os = "android"))]
    fn open_tun(cfg: &EngineConfig) -> Result<Tun> {
        let mut builder = tun_rs::DeviceBuilder::new()
            .ipv4(cfg.ip, cfg.prefix_len, None)
            .mtu(TUN_MTU);
        if let Some(name) = &cfg.tun_name {
            builder = builder.name(name.clone());
        }
        #[cfg(target_os = "linux")]
        {
            builder = builder.offload(true);
        }
        // The same adapter each time: with a random one, Windows identifies a
        // new network on every connect and keeps a profile for each
        #[cfg(windows)]
        {
            builder = builder.device_guid(0x9b4f3c1e_5d2a_4e8b_a6f0_72657461696d);
        }
        let tun = builder.build_async().context(
            "creating TUN device (needs Administrator/root; on Windows wintun.dll must sit next to retaild.exe)",
        )?;
        #[cfg(target_os = "linux")]
        {
            if let Err(e) = tun.set_tx_queue_len(1000) {
                tracing::debug!("setting TUN txqueuelen: {e}");
            }
            tracing::info!(tso = tun.tcp_gso(), uso = tun.udp_gso(), "TUN offload");
        }
        #[cfg(target_os = "macos")]
        let_packets_wait(&tun);
        Ok(tun)
    }

    fn with_tun(cfg: EngineConfig, tun: Tun, own: Option<Reactors>) -> Result<Self> {
        let mesh = Ipv4Net::new(cfg.ip, cfg.prefix_len).context("invalid mesh prefix length")?;
        let (std_udp, dual_stack) = match bind_udp(cfg.listen_port) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(
                    "udp/{} unavailable ({e}); using a random port",
                    cfg.listen_port
                );
                bind_udp(0)?
            }
        };
        let udp = {
            let _in = own.as_ref().map(|r| r.udp.enter());
            UdpSocket::from_std(std_udp)?
        };
        let udp_state = UdpSocketState::new((&udp).into()).context("configuring UDP socket")?;
        set_socket_buffers(&udp);
        #[cfg(target_os = "macos")]
        if crate::apple_udp::works(dual_stack) {
            // SAFETY: just tried on this system
            unsafe { udp_state.set_apple_fast_path() };
        }
        let listen_port = udp.local_addr()?.port();
        tracing::info!(
            ip = %cfg.ip,
            port = listen_port,
            dual_stack,
            gso_segments = udp_state.max_gso_segments(),
            gro_segments = udp_state.gro_segments(),
            "data plane up"
        );

        let public = PublicKey::from(&cfg.private_key);
        let (small, small_rx) = mpsc::channel(RELAY_OUT_SMALL);
        let (bulk, bulk_rx) = mpsc::channel(RELAY_OUT_QUEUE);
        let (relay_out, relay_out_rx) = (
            RelayIn { small, bulk },
            RelayOut {
                small: small_rx,
                bulk: bulk_rx,
            },
        );
        let (dns_queries, dns_queries_rx) = mpsc::channel(64);
        #[cfg(target_os = "linux")]
        let vnet_hdr = tun.tcp_gso();
        #[cfg(not(target_os = "linux"))]
        let vnet_hdr = false;
        // Android says neither, and may give the next device another name: the
        // address tells it apart there
        #[cfg(target_os = "android")]
        let (name, index) = (String::new(), None);
        #[cfg(not(target_os = "android"))]
        let (name, index) = (
            tun.name().unwrap_or_default(),
            tun.if_index().ok().filter(|index| *index != 0),
        );
        let tun_guard = crate::happy::TunGuard::activate(mesh, cfg.ip, name, index);
        Ok(Engine {
            stats: Stats::default(),
            vnet_hdr,
            private: cfg.private_key,
            public,
            self_ip: cfg.ip,
            mesh,
            dns_ip: mesh::dns_ip(mesh),
            listen_port,
            udp,
            udp_state,
            tun,
            _tun_guard: tun_guard,
            peers: RwLock::default(),
            filters: Default::default(),
            next_index: AtomicU32::new(1),
            control_connected: AtomicBool::new(false),
            stun_servers: Mutex::default(),
            stun_pending: Mutex::default(),
            stun_public: Mutex::default(),
            dual_stack,
            endpoints: watch::channel(Vec::new()).0,
            relay_out,
            relay_out_rx: Mutex::new(Some(relay_out_rx)),
            exit_pref: Mutex::new(None),
            advertise_exit: watch::channel(false).0,
            relay_others: watch::channel(false).0,
            upload: Default::default(),
            smooth: Default::default(),
            smooth_changed: Default::default(),
            #[cfg(target_os = "macos")]
            marks: crate::apple_udp::marks_work(dual_stack),
            last_wake: Mutex::new(None),
            looped_warned: AtomicBool::new(false),
            advertise_routes: watch::channel(Vec::new()).0,
            own_routes: RwLock::new(Arc::from(Vec::new())),
            granted_routes: RwLock::new(Vec::new()),
            route_state: watch::channel(RouteState::default()).0,
            key_state: Mutex::default(),
            manage: Mutex::default(),
            server_addrs: watch::channel(Vec::new()).0,
            server_fronts: watch::channel(None).0,
            control_reset: tokio::sync::Notify::new(),
            control_check: tokio::sync::Notify::new(),
            memory_limit_mb: cfg.memory_limit_mb,
            extra_endpoints: Mutex::default(),
            stun_now: tokio::sync::Notify::new(),
            control_addr: Mutex::default(),
            control_via: Mutex::default(),
            control_problem: Mutex::default(),
            names: RwLock::default(),
            mac1: boringtun::noise::rate_limiter::RateLimiter::new(&public, HANDSHAKE_RATE_LIMIT),
            handshake_sources: Mutex::default(),
            self_dns_name: Mutex::default(),
            self_own: Mutex::default(),
            trust: Default::default(),
            last_netmap: Mutex::default(),
            applying: Mutex::default(),
            table_changed: watch::Sender::new(0),
            dns_queries,
            dns_queries_rx: Mutex::new(Some(dns_queries_rx)),
            helper_role: watch::channel(false).0,
            helper_code: watch::channel(None).0,
            forward: RwLock::default(),
            reactors: Mutex::new(own),
        })
    }

    /// Forwards for the mesh through our own network stack, or stops
    pub fn set_userspace_forwarding(self: &Arc<Self>, on: bool) -> Result<()> {
        let mut forward = self.forward.write().unwrap();
        if on == forward.is_some() {
            return Ok(());
        }
        *forward = if on {
            Some(Arc::new(
                crate::forward::Forward::start(self, self.self_ip)
                    .context("forwarding through this device's network stack")?,
            ))
        } else {
            None
        };
        Ok(())
    }

    /// Sends one IP packet to the peer it is addressed to
    pub fn send_ip(&self, packet: &[u8]) {
        let Some(dst) = packet
            .get(16..20)
            .and_then(|d| <[u8; 4]>::try_from(d).ok())
            .map(Ipv4Addr::from)
        else {
            return;
        };
        let peer = self.peers.read().unwrap().by_ip.get(&dst).cloned();
        if let Some(peer) = peer {
            self.send_packet(&peer, packet);
        }
    }

    /// Sends one IP packet through a peer's tunnel
    fn send_packet(&self, peer: &Peer, packet: &[u8]) {
        if peer.held() {
            return;
        }
        let mut out = vec![0u8; (packet.len() + 32).max(148)];
        let n = {
            let mut tunn = peer.tunn();
            let n = tunn.encapsulate(packet, &mut out).len_if_network();
            if n.is_some() {
                tunn.note_sent(packet.len(), true);
            }
            n
        };
        if let Some(n) = n {
            self.send_to_peer(peer, &out[..n]);
        }
    }

    /// What becomes of a decrypted packet, by its addresses and the access
    /// rules. Its source is one the peer may send from.
    fn admit(&self, peer: &Peer, packet: &[u8], here: &crate::filter::Here) -> Fate {
        let Some((src, dst)) = addresses(packet) else {
            return Fate::Dropped;
        };
        if peer.held() {
            return Fate::Dropped;
        }
        // The usual case first
        if dst != self.self_ip
            && self.mesh.contains(dst)
            && src == peer.ip()
            && self.pass_plain(peer, src, dst, packet)
        {
            return Fate::PassedOn;
        }
        // From a plain WireGuard app through this peer: under its own rules
        let ours = if src != peer.ip() && self.mesh.contains(src) {
            let from = self.peers.read().unwrap().behind.get(&src).cloned();
            from.is_some_and(|b| !b.held && b.filter.inbound(packet, here))
        } else {
            peer.filter.inbound(packet, here)
        };
        if ours { Fate::Ours } else { Fate::Dropped }
    }

    /// Between a plain WireGuard app connected here and another device: sends
    /// the packet on, if the rules let it. What a device with retail takes is
    /// its own to check; a plain one cannot, so this device does.
    fn pass_plain(&self, from: &Peer, src: Ipv4Addr, dst: Ipv4Addr, packet: &[u8]) -> bool {
        let Some(to) = self.peers.read().unwrap().by_ip.get(&dst).cloned() else {
            return false;
        };
        if !(from.plain || to.plain) || from.key == to.key || to.held() {
            return false;
        }
        if from.plain {
            // Devices the rules keep apart are not in there
            let Some(back) = from.takes.read().unwrap().get(&dst).cloned() else {
                return false;
            };
            back.outbound(packet);
        }
        if to.plain {
            let rules = to.takes.read().unwrap().get(&src).cloned();
            if !rules.is_some_and(|r| r.passes(packet)) {
                return false;
            }
        }
        if self.may_leave(packet) {
            self.send_packet(&to, packet);
        }
        true
    }

    /// The plain WireGuard apps heard lately, by key, for the server on this
    /// device: they do not connect to it themselves
    pub fn plain_online(&self) -> Vec<Key> {
        let peers = self.peers.read().unwrap();
        peers
            .by_key
            .values()
            .filter(|p| p.plain && p.is_fresh())
            .map(|p| p.key)
            .collect()
    }

    /// Hands one IP packet to the system, as if it came from the mesh
    pub async fn write_ip(&self, packet: &[u8]) {
        if self.vnet_hdr {
            let mut buf = vec![0u8; TUN_OFFSET];
            buf.extend_from_slice(packet);
            self.tun_send(&buf).await;
        } else {
            self.tun_send(packet).await;
        }
    }

    /// Name and interface index of the TUN device (index 0 where unknown)
    pub fn tun_device(&self) -> (String, u32) {
        #[cfg(target_os = "android")]
        let name = "tun".to_string();
        #[cfg(not(target_os = "android"))]
        let name = self.tun.name().unwrap_or_default();
        #[cfg(target_os = "windows")]
        let index = self.tun.if_index().unwrap_or(0);
        #[cfg(not(target_os = "windows"))]
        let index = 0;
        (name, index)
    }

    pub fn peer_ips(&self) -> Vec<Ipv4Addr> {
        let peers = self.peers.read().unwrap();
        peers
            .by_ip
            .keys()
            .chain(peers.behind.keys())
            .copied()
            .collect()
    }

    pub fn self_ip(&self) -> Ipv4Addr {
        self.self_ip
    }

    pub fn mesh_cidr(&self) -> Ipv4Net {
        self.mesh
    }

    /// Refuse to replace a directly connected network with a tunnel route.
    pub fn validate_mesh_network(mesh: Ipv4Net) -> Result<()> {
        if mesh != mesh::DEFAULT_CIDR
            && let Some(local) = crate::host::local_networks()
                .into_iter()
                .find(|net| net.overlaps(&mesh))
        {
            anyhow::bail!("VPN address range {mesh} overlaps this device's network {local}");
        }
        Ok(())
    }

    pub fn set_exit_node(&self, key: Option<Key>) {
        let mut peers = self.peers.write().unwrap();
        *self.exit_pref.lock().unwrap() = key;
        peers.select_exit(key);
    }

    /// Whether the peer at `ip` may offer us files, as the network's groups
    /// have it
    pub fn takes_files_from(&self, ip: Ipv4Addr) -> bool {
        let table = self.peers.read().unwrap();
        table
            .by_ip
            .get(&ip)
            .is_some_and(|p| !p.held() && !p.info.lock().unwrap().no_files)
    }

    /// The device with this key, if it is in the network at `ip` now. By key,
    /// since the server may give an address to another device at any time.
    pub fn ssh_peer(&self, key: &Key, ip: Ipv4Addr) -> Option<SshPeer> {
        let we_own = self.self_own() == Some(true);
        let table = self.peers.read().unwrap();
        let p = (table.by_key.get(key)).filter(|p| !p.plain && !p.held())?;
        let info = p.info.lock().unwrap();
        (info.ip == ip).then(|| SshPeer::new(p.key, &info, we_own))
    }

    /// One to ask for a terminal, by its key, or by its name in the network
    /// or address. Those are unique, unless the server is not to be trusted.
    pub fn find_ssh_peer(&self, name: &str) -> anyhow::Result<SshPeer> {
        let we_own = self.self_own() == Some(true);
        let table = self.peers.read().unwrap();
        let mut found = Vec::new();
        for p in (table.by_key.values()).filter(|p| !p.plain && !p.held()) {
            let info = p.info.lock().unwrap();
            let peer = SshPeer::new(p.key, &info, we_own);
            if p.key.to_base64() == name {
                return Ok(peer);
            }
            if peer.name.eq_ignore_ascii_case(name)
                || info.dns_name.eq_ignore_ascii_case(name)
                || info.ip.to_string() == name
            {
                found.push(peer);
            }
        }
        drop(table);
        match found.len() {
            0 => {}
            1 => return Ok(found.remove(0)),
            n => anyhow::bail!("{n} devices are named {name}; give its key instead"),
        }
        // A host name that is not the name in the network: says so if several have it
        let (key, ..) = self.find_peer(name)?;
        let table = self.peers.read().unwrap();
        let p = table.by_key.get(&key).context("the device just left")?;
        anyhow::ensure!(!p.held(), "{name} is not allowed on this device yet");
        let info = p.info.lock().unwrap();
        Ok(SshPeer::new(p.key, &info, we_own))
    }

    #[cfg(all(test, target_os = "macos"))]
    pub fn lets_in(&self, key: &Key) -> bool {
        let table = self.peers.read().unwrap();
        table.by_key.get(key).is_some_and(|p| !p.held())
    }

    /// A secret only this device and `peer` can compute, for `label`. `None`
    /// for a key that gives everyone the same.
    pub fn secret_with(&self, peer: &Key, label: &str) -> Option<[u8; 32]> {
        let shared = self.private.diffie_hellman(&PublicKey::from(peer.0));
        if !shared.was_contributory() {
            return None;
        }
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, shared.as_bytes());
        let tag = ring::hmac::sign(&key, label.as_bytes());
        tag.as_ref().try_into().ok()
    }

    pub fn self_own(&self) -> Option<bool> {
        *self.self_own.lock().unwrap()
    }

    /// Whether the peer at `ip` and this device are both the administrator's
    /// own, which only the server says
    pub fn is_own(&self, ip: Ipv4Addr) -> bool {
        let table = self.peers.read().unwrap();
        table
            .by_ip
            .get(&ip)
            .is_some_and(|p| p.info.lock().unwrap().own)
    }

    /// Finds a peer by mesh IP, node key (base64) or hostname. Hostnames are
    /// chosen by each device and need not be unique, so a name several
    /// devices share is refused rather than picking one of them.
    pub fn find_peer(&self, name: &str) -> anyhow::Result<(Key, String, bool)> {
        let peers = self.peers.read().unwrap();
        let mut by_name = Vec::new();
        let mut plain = peers.behind.values().any(|b| {
            b.ip.to_string() == name
                || b.key.to_base64() == name
                || b.hostname.eq_ignore_ascii_case(name)
        });
        for p in peers.by_key.values() {
            let info = p.info.lock().unwrap();
            if p.plain {
                plain |= info.ip.to_string() == name
                    || p.key.to_base64() == name
                    || info.hostname.eq_ignore_ascii_case(name);
                continue;
            }
            let found = (p.key, info.hostname.clone(), info.exit_node);
            if info.ip.to_string() == name || p.key.to_base64() == name {
                return Ok(found);
            }
            if info.hostname.eq_ignore_ascii_case(name) {
                by_name.push(found);
            }
        }
        match by_name.len() {
            0 if plain => {
                anyhow::bail!("{name} connects with the WireGuard app, which cannot do this")
            }
            0 => anyhow::bail!("no device named {name}"),
            1 => Ok(by_name.remove(0)),
            n => anyhow::bail!("{n} devices are named {name}; give its mesh IP or key instead"),
        }
    }

    pub fn set_advertise_exit(&self, on: bool) {
        self.advertise_exit.send_replace(on);
    }

    pub fn subscribe_advertise_exit(&self) -> watch::Receiver<bool> {
        self.advertise_exit.subscribe()
    }

    pub fn set_relay_others(&self, on: bool) {
        self.relay_others
            .send_if_modified(|v| std::mem::replace(v, on) != on);
    }

    pub fn subscribe_relay_others(&self) -> watch::Receiver<bool> {
        self.relay_others.subscribe()
    }

    pub fn set_advertise_routes(&self, routes: Vec<Ipv4Net>) {
        self.advertise_routes
            .send_if_modified(|r| std::mem::replace(r, routes.clone()) != routes);
        // A network withdrawn here stops being routed at once, server or not
        let own = self.own_routes_now();
        *self.own_routes.write().unwrap() = own.clone();
        self.route_state.send_if_modified(|s| {
            let changed = s.own[..] != own[..];
            s.own = own.to_vec();
            changed
        });
    }

    /// The networks this device routes for the mesh: those the server
    /// approved that this device's owner also offers. The server is not
    /// trusted to add networks the owner did not offer.
    fn own_routes_now(&self) -> Arc<[Ipv4Net]> {
        let offered = self.advertise_routes.borrow();
        let granted = self.granted_routes.read().unwrap();
        granted
            .iter()
            .filter(|r| r.check_route_for(self.mesh).is_ok() && offered.contains(r))
            .copied()
            .collect()
    }

    pub fn subscribe_advertise_routes(&self) -> watch::Receiver<Vec<Ipv4Net>> {
        self.advertise_routes.subscribe()
    }

    pub fn subscribe_routes(&self) -> watch::Receiver<RouteState> {
        self.route_state.subscribe()
    }

    pub fn subscribe_server_addrs(&self) -> watch::Receiver<Vec<String>> {
        self.server_addrs.subscribe()
    }

    pub fn subscribe_server_fronts(&self) -> watch::Receiver<Option<Vec<String>>> {
        self.server_fronts.subscribe()
    }

    /// When this device's key expires, and whether it has
    pub fn key_state(&self) -> (Option<i64>, bool) {
        *self.key_state.lock().unwrap()
    }

    /// Where this device may manage the network, while it may
    pub fn manage(&self) -> Option<std::net::SocketAddrV4> {
        *self.manage.lock().unwrap()
    }

    /// What this device takes from the mesh
    fn here<'a>(&self, routes: &'a [Ipv4Net]) -> crate::filter::Here<'a> {
        crate::filter::Here {
            ip: self.self_ip,
            mesh: self.mesh,
            exit: *self.advertise_exit.borrow(),
            routes,
        }
    }

    /// Re-applies the exit-node socket bypass, needed on Windows/macOS where it
    /// pins the socket to the current interface.
    pub fn refresh_bypass(&self) {
        if let Err(e) = crate::exit::bypass(socket2::SockRef::from(&self.udp), false) {
            tracing::warn!("re-pinning the UDP socket to the physical interface: {e}");
        }
    }

    pub fn subscribe_endpoints(&self) -> watch::Receiver<Vec<SocketAddr>> {
        self.endpoints.subscribe()
    }

    pub fn current_endpoints(&self) -> Vec<SocketAddr> {
        self.endpoints.borrow().clone()
    }

    /// The user decided about a device: the network is looked at again
    pub fn judge_again(&self) {
        let last = self.last_netmap.lock().unwrap().clone();
        if let Some(nm) = last {
            self.apply_netmap(nm);
        }
    }

    /// Who decides which devices are let in. Before the first netmap; without
    /// one, as in tests, the server does.
    pub fn set_trust(&self, trust: Arc<crate::trust::Trust>) {
        let _ = self.trust.set(trust);
    }

    pub fn apply_netmap(&self, nm: NetMap) {
        // One after the other, or an older verdict could stay
        let _one = self.applying.lock().unwrap_or_else(PoisonError::into_inner);
        if self.trust.get().is_some() {
            *self.last_netmap.lock().unwrap() = Some(nm.clone());
        }
        let own_key = Key(self.public.to_bytes());
        if nm.self_node.ip != self.self_ip {
            tracing::warn!(
                "control server reports IP {} but the tunnel uses {}; run `retail up` again",
                nm.self_node.ip,
                self.self_ip
            );
        }
        let stun_changed = {
            let mut cur = self.stun_servers.lock().unwrap();
            let changed = *cur != nm.stun_servers;
            *cur = nm.stun_servers.clone();
            changed
        };
        if stun_changed {
            self.stun_now.notify_one();
        }

        let valid_peers = || {
            nm.peers.iter().filter(|n| {
                n.node_key != own_key && n.ip != self.self_ip && mesh::is_device_ip(self.mesh, n.ip)
            })
        };
        let trust = self.trust.get();
        let judged = trust.map(|t| t.judge(&own_key, &nm, valid_peers().collect()));
        // What this device's user lets the server say about a device
        let verdict = |k: &Key| match &judged {
            Some(j) => j.devices.get(k).cloned().unwrap_or_default(),
            None => crate::trust::Verdict::free(),
        };
        let let_in = |n: &&Node| !verdict(&n.node_key).held;
        let names = crate::magicdns::Names::new(
            std::iter::once((nm.self_node.dns_name.as_str(), self.self_ip)).chain(
                valid_peers()
                    .filter(let_in)
                    .map(|n| (n.dns_name.as_str(), n.ip)),
            ),
        );
        *self.names.write().unwrap() = names;
        *self.self_dns_name.lock().unwrap() = nm.self_node.dns_name.clone();
        *self.self_own.lock().unwrap() = Some(nm.self_node.own);
        let helper = nm.helper && judged.as_ref().is_none_or(|j| j.helper);
        self.helper_role
            .send_if_modified(|h| std::mem::replace(h, helper) != helper);
        {
            let mut k = self.key_state.lock().unwrap();
            if nm.expired && !k.1 {
                tracing::warn!(
                    "this device's key expired; the server's administrator can renew it"
                );
            }
            *k = (nm.expires_at, nm.expired);
        }
        // Only another device of the mesh: anything else is not reached
        // through the tunnel
        *self.manage.lock().unwrap() =
            (nm.manage).filter(|at| valid_peers().filter(let_in).any(|n| n.ip == *at.ip()));
        let addrs: Vec<String> = nm
            .server_addrs
            .iter()
            .take(16)
            .filter(|a| a.len() < 300)
            .cloned()
            .collect();
        if !addrs.is_empty() {
            self.server_addrs
                .send_if_modified(|cur| std::mem::replace(cur, addrs.clone()) != addrs);
        }
        if let Some(fronts) = &nm.server_fronts {
            let fronts: Vec<String> = fronts
                .iter()
                .filter(|f| f.starts_with("https://") && f.len() < 300)
                .take(8)
                .cloned()
                .collect();
            self.server_fronts
                .send_if_modified(|cur| cur.replace(fronts.clone()).as_ref() != Some(&fronts));
        }
        *self.granted_routes.write().unwrap() = nm.self_node.routes.clone();
        let own_routes = self.own_routes_now();
        *self.own_routes.write().unwrap() = own_routes.clone();
        // Networks this device is on itself stay off the tunnel, or it would
        // lose its own LAN
        let local = crate::host::local_networks();
        let accepted: Vec<(Ipv4Net, Key)> = valid_peers()
            .flat_map(|n| n.routes.iter().map(move |r| (*r, n.node_key)))
            .filter(|(r, k)| {
                let v = verdict(k);
                !v.held
                    && v.routes.is_none_or(|routes| routes.contains(r))
                    && r.check_route_for(self.mesh).is_ok()
                    && !local.iter().any(|l| l.overlaps(r))
                    && !own_routes.iter().any(|o| o.overlaps(r))
            })
            .collect();

        let mut kick = Vec::new();
        let mut table = {
            let old = self.peers.read().unwrap();
            let mut table = PeerTable::default();
            let behind_other = |n: &&Node| n.via.is_some_and(|k| k != own_key);
            for node in valid_peers().filter(|n| !behind_other(n)) {
                // An endpoint inside a routed network would send the tunnel through itself
                let routed = |e: &SocketAddr| match e.ip() {
                    IpAddr::V4(v4) => accepted.iter().any(|(r, _)| r.contains(v4)),
                    IpAddr::V6(_) => false,
                };
                let candidates: Vec<SocketAddr> = node
                    .endpoints
                    .iter()
                    .copied()
                    .map(canonical)
                    .filter(|e| match e.ip() {
                        IpAddr::V4(ip) => !self.mesh.contains(ip),
                        ip => self.dual_stack && usable_ip(ip, self.mesh),
                    })
                    .filter(|e| !routed(e))
                    .collect();
                let routes: Arc<[Ipv4Net]> = accepted
                    .iter()
                    .filter(|(_, k)| *k == node.node_key)
                    .map(|(r, _)| *r)
                    .collect();
                let plain = node.via.is_some();
                let held = verdict(&node.node_key).held;
                let peer = match old.by_key.get(&node.node_key) {
                    // At another address it starts anew: the filter is the address's
                    Some(p) if p.plain == plain && p.ip() == node.ip => {
                        let mut info = p.info.lock().unwrap();
                        let changed =
                            info.candidates != candidates || (node.online && !info.online);
                        if node.online && !info.online && info.direct_ok().is_none() {
                            info.ping.forget();
                        }
                        info.hostname = display_safe(&node.hostname);
                        info.dns_name = display_safe(&node.dns_name);
                        info.online = node.online;
                        info.exit_node = node.exit_node;
                        info.no_files = node.no_files;
                        info.refuses_files = node.refuses_files;
                        info.own = node.own;
                        info.ssh = node.ssh;
                        info.takes_ssh = node.takes_ssh;
                        info.candidates = candidates;
                        info.lan = node.lan.clone();
                        info.relay = node.relay;
                        drop(info);
                        p.held.store(held, Ordering::Relaxed);
                        p.filter.set(&node.accept);
                        p.filter.set_exit(!node.no_exit);
                        *p.routes.write().unwrap() = routes.clone();
                        if changed && !plain {
                            kick.push(p.clone());
                        }
                        p.clone()
                    }
                    _ => {
                        let p = Arc::new(self.new_peer(node, candidates));
                        p.held.store(held, Ordering::Relaxed);
                        *p.routes.write().unwrap() = routes.clone();
                        tracing::info!(peer = %node.hostname, ip = %node.ip, "peer added");
                        // A phone connects by itself, from wherever it is
                        if !plain {
                            kick.push(p.clone());
                        }
                        p
                    }
                };
                if plain {
                    peer.set_takes(&node.takes, |from| self.filters.get(from, node.ip));
                }
                table.by_ip.insert(node.ip, peer.clone());
                table.by_index.insert(peer.index, peer.clone());
                table.by_key.insert(node.node_key, peer);
            }
            for node in valid_peers().filter(behind_other) {
                let Some(hub) = node.via.and_then(|k| table.by_key.get(&k)) else {
                    continue;
                };
                let filter = self.filters.get(node.ip, self.self_ip);
                filter.set(&node.accept);
                filter.set_exit(!node.no_exit);
                let behind = Behind {
                    key: node.node_key,
                    hostname: display_safe(&node.hostname),
                    dns_name: display_safe(&node.dns_name),
                    ip: node.ip,
                    online: node.online,
                    hub: hub.clone(),
                    filter,
                    held: verdict(&node.node_key).held || hub.held(),
                };
                table.behind.insert(node.ip, Arc::new(behind));
            }
            for p in table.by_key.values() {
                *p.behind.write().unwrap() = table
                    .behind
                    .values()
                    .filter(|b| b.hub.key == p.key)
                    .map(|b| b.ip)
                    .collect();
            }
            for (key, p) in &old.by_key {
                if !table.by_key.contains_key(key) {
                    tracing::info!(peer = %p.info.lock().unwrap().hostname, "peer removed");
                }
            }
            table.routes = accepted
                .iter()
                .filter_map(|(r, k)| Some((*r, table.by_key.get(k)?.clone())))
                .collect();
            table
                .routes
                .sort_by_key(|(r, _)| std::cmp::Reverse(r.prefix_len()));
            table.routed = Some(table.routes.iter().map(|(r, _)| *r).collect());
            table
        };
        {
            let mut peers = self.peers.write().unwrap();
            // Use the current choice when publishing a new netmap, even if
            // the user changed it while the table was being built.
            table.select_exit(*self.exit_pref.lock().unwrap());
            *peers = table;
        }
        // Whoever holds something open for a device looks at it again
        self.table_changed.send_modify(|n| *n += 1);
        let state = RouteState {
            own: own_routes.to_vec(),
            accepted: accepted.iter().map(|(r, _)| *r).collect(),
        };
        self.route_state
            .send_if_modified(|s| std::mem::replace(s, state.clone()) != state);

        // Both sides handshake at once on seeing a new or moved peer, which punches the NAT holes
        let mut out = [0u8; 256];
        for p in kick {
            if p.is_fresh() {
                continue;
            }
            let result = p.tunn().encapsulate(&[], &mut out).len_if_network();
            match result {
                Some(n) => self.send_to_peer(&p, &out[..n]),
                // A handshake is already in flight, so re-send it to the new candidates
                None => self.resend_init(&p),
            }
        }
    }

    fn new_peer(&self, node: &Node, candidates: Vec<SocketAddr>) -> Peer {
        let index = self.next_index.fetch_add(1, Ordering::Relaxed) & INDEX_MASK;
        let plain = node.via.is_some();
        let tunn = Tunn::new(
            self.private.clone(),
            PublicKey::from(node.node_key.0),
            None,
            // A phone keeps its way here open itself, and sleeps otherwise
            (!plain).then_some(KEEPALIVE_SECS),
            index,
            None,
        );
        let filter = self.filters.get(node.ip, self.self_ip);
        filter.set(&node.accept);
        filter.set_exit(!node.no_exit);
        Peer {
            key: node.node_key,
            index,
            tunn: Mutex::new(tunn),
            is_exit: AtomicBool::new(false),
            filter,
            // Until who made it has looked
            held: AtomicBool::new(true),
            routes: RwLock::new(Arc::from(Vec::new())),
            info: Mutex::new(PeerInfo {
                hostname: display_safe(&node.hostname),
                dns_name: display_safe(&node.dns_name),
                ip: node.ip,
                online: node.online,
                exit_node: node.exit_node,
                no_files: node.no_files,
                refuses_files: node.refuses_files,
                own: node.own,
                ssh: node.ssh,
                takes_ssh: node.takes_ssh,
                candidates,
                endpoint: None,
                last_rx: None,
                relay_rx: None,
                searching_since: None,
                last_probe: None,
                last_init: None,
                tx_seen: 0,
                rx_seen: 0,
                tx_at: None,
                rx_at: None,
                keepalive_at: None,
                looked: None,
                unanswered: None,
                direct_since: None,
                udp_data_at: None,
                relay_data_at: None,
                needs_proof: false,
                proofs: 0,
                ping: Default::default(),
                lan: node.lan.clone(),
                relay: node.relay,
                via: None,
                via_kept: None,
                via_probe: None,
                plain,
            }),
            passed_on: {
                let l = crate::shaper::Limiter::default();
                l.set_mbit(Some(VIA_MBIT));
                l
            },
            live: AtomicU64::new(0),
            plain,
            takes: RwLock::default(),
            behind: RwLock::new(Arc::from(Vec::new())),
        }
    }

    /// Non-batched send of a handshake, keepalive or (while no path works)
    /// data packet. Goes to the direct endpoint once it works, otherwise to
    /// every candidate plus the relay when it carries the peer or the direct
    /// attempt has had its head start.
    fn send_to_peer(&self, peer: &Peer, data: &[u8]) {
        if is_handshake_init(data) {
            peer.info.lock().unwrap().last_init = Some((data.to_vec(), Instant::now()));
        }
        self.send_routed(peer, data);
    }

    fn send_routed(&self, peer: &Peer, data: &[u8]) {
        let (relay, via) = match self.route_of(peer) {
            Route::Direct(ep) => {
                self.send_now(data, ep);
                return;
            }
            // A handshake also takes the server's relay, in case the device left
            Route::Via(addr) => {
                self.send_via(addr, &peer.key, data);
                (is_handshake_init(data), false)
            }
            // Control packets keep probing the direct candidates while relayed,
            // and the devices that relay for others too
            Route::Relay => (true, true),
            Route::Search { relay } => (relay, relay),
        };
        for dst in peer.candidates() {
            self.send_now(data, dst);
        }
        if relay {
            self.relay_send(&peer.key, std::iter::once(data));
        }
        if via {
            for addr in self.relaying_devices(peer) {
                self.send_via(addr, &peer.key, data);
            }
        }
    }

    /// By the relay that carries the peer, and not to its direct addresses
    fn send_relayed(&self, peer: &Peer, data: &[u8]) {
        self.relay_send(&peer.key, std::iter::once(data));
        match self.route_of(peer) {
            Route::Via(addr) => self.send_via(addr, &peer.key, data),
            _ => {
                for addr in self.relaying_devices(peer) {
                    self.send_via(addr, &peer.key, data);
                }
            }
        }
    }

    /// `Peer::route`, through another device when one relays it
    fn route_of(&self, peer: &Peer) -> Route {
        match peer.route() {
            Route::Relay => peer
                .info
                .lock()
                .unwrap()
                .via_fresh()
                .map_or(Route::Relay, |(_, addr)| Route::Via(addr)),
            r => r,
        }
    }

    /// Addresses of online devices that relay for others and that we reach
    /// directly, other than `peer`
    fn relaying_devices(&self, peer: &Peer) -> Vec<SocketAddr> {
        let peers = self.peers.read().unwrap();
        peers
            .by_key
            .values()
            .filter(|p| p.key != peer.key && !p.held())
            .filter_map(|p| {
                let info = p.info.lock().unwrap();
                if info.relay && info.online {
                    info.direct_ok()
                } else {
                    None
                }
            })
            .take(VIA_TRY)
            .collect()
    }

    fn via_datagram(head: u8, key: &Key, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(VIA_HEADER + data.len());
        out.push(head);
        out.extend_from_slice(&key.0);
        out.extend_from_slice(data);
        out
    }

    /// To the peer with key `to`, through the device at `addr`
    fn send_via(&self, addr: SocketAddr, to: &Key, data: &[u8]) {
        self.send_now(&Self::via_datagram(VIA_TO, to, data), addr);
    }

    /// On a device that relays for others: a datagram from one peer, passed
    /// on to another. Only from a peer at its fresh direct address, only to
    /// one with a fresh direct path, within `VIA_MBIT`; anything else is
    /// dropped, so this is no open reflector.
    fn pass_on(&self, d: &[u8], from: SocketAddr) {
        if !*self.relay_others.borrow() || d.len() <= VIA_HEADER {
            return;
        }
        let Ok(to) = <[u8; 32]>::try_from(&d[1..VIA_HEADER]) else {
            return;
        };
        let (src, dst) = {
            let peers = self.peers.read().unwrap();
            let Some(dst) = peers.by_key.get(&Key(to)).cloned() else {
                return;
            };
            let src = peers.by_key.values().find(|p| {
                let info = p.info.lock().unwrap();
                info.endpoint == Some(from) && info.fresh() && !p.held() && !dst.held()
            });
            let Some(src) = src.cloned() else { return };
            (src, dst)
        };
        if src.key == dst.key {
            return;
        }
        let Some(to_addr) = dst.info.lock().unwrap().direct_ok() else {
            return;
        };
        // Passed on traffic leaves over this device's line too
        if !src.passed_on.allow(d.len(), false) || !self.upload.allow(d.len(), false) {
            return;
        }
        retail_control::passed_on::add(d.len());
        self.send_now(
            &Self::via_datagram(VIA_FROM, &src.key, &d[VIA_HEADER..]),
            to_addr,
        );
    }

    /// A datagram another device passed on to us. It must come from a
    /// device that relays, at its known address; WireGuard then proves who
    /// sent the datagram inside.
    fn passed_on_to_us(&self, d: &[u8], from: SocketAddr, b: &mut RxBatch) {
        let relay = self.peers.read().unwrap().by_key.values().find_map(|p| {
            let info = p.info.lock().unwrap();
            (info.relay && info.endpoint == Some(from)).then_some(p.key)
        });
        if let Some(relay) = relay {
            self.receive_run(std::iter::once(&d[VIA_HEADER..]), Src::Via(relay, from), b);
        }
    }

    /// Drops the datagrams if the control connection is down or backed up.
    /// Never waits, because it is used outside udp-send.
    fn relay_send<'a>(&self, key: &Key, datagrams: impl Iterator<Item = &'a [u8]>) {
        if !self.control_connected.load(Ordering::Relaxed) {
            return;
        }
        let Some(frame) = Self::relay_frame(key, datagrams) else {
            return;
        };
        let _ = self
            .relay_out
            .lane(&frame)
            .try_send((Instant::now(), frame));
    }

    /// Like [`Self::relay_send`], but waits for room until `deadline` (udp-send only)
    async fn relay_send_paced<'a>(
        &self,
        key: &Key,
        datagrams: impl Iterator<Item = &'a [u8]>,
        deadline: Instant,
    ) {
        if !self.control_connected.load(Ordering::Relaxed) {
            return;
        }
        let Some(frame) = Self::relay_frame(key, datagrams) else {
            return;
        };
        let lane = self.relay_out.lane(&frame);
        if let Err(mpsc::error::TrySendError::Full(item)) = lane.try_send((Instant::now(), frame)) {
            // Dropped once over this job's budget
            let _ = tokio::time::timeout_at(deadline.into(), lane.send(item)).await;
        }
    }

    fn relay_frame<'a>(
        key: &Key,
        mut datagrams: impl Iterator<Item = &'a [u8]>,
    ) -> Option<Vec<u8>> {
        let first = datagrams.next()?;
        // All but the last datagram of a group have the first one's length
        let n = 1 + datagrams.size_hint().0;
        let mut frame = Vec::with_capacity(32 + (2 + first.len()) * n);
        retail_proto::relay::begin(key, &mut frame);
        for d in std::iter::once(first).chain(datagrams) {
            if !retail_proto::relay::push(&mut frame, d) {
                break; // Unreachable since callers send at most MAX_GSO_BYTES
            }
        }
        Some(frame)
    }

    /// Taken once by the control loop
    pub fn take_relay_out(&self) -> Option<RelayOut> {
        self.relay_out_rx.lock().unwrap().take()
    }

    /// Writes decrypted packets straight to the TUN device, outside the UDP
    /// pipeline and its ordering.
    pub async fn receive_relay(&self, frame: &[u8], rx: &mut RelayRx) {
        let Some((from, datagrams)) = retail_proto::relay::parse(frame) else {
            return;
        };
        if !self.peers.read().unwrap().by_key.contains_key(&from) {
            return;
        }
        // Decrypted in batches and merged for the TUN device, as on the UDP path
        let datagrams: Vec<&[u8]> = datagrams.collect();
        for chunk in datagrams.chunks(RX_BATCH) {
            rx.batch.len = 0;
            self.receive_run(chunk.iter().copied(), Src::Relay, &mut rx.batch);
            let len = rx.batch.len;
            if len > 0 {
                Stats::add(&self.stats.tun_write_pkts, len);
                self.write_tun(&mut rx.batch.bufs[..len], &mut rx.gro).await;
            }
        }
    }

    fn note_rx(&self, peer: &Peer, src: Src, data: bool) {
        if peer.mark_rx(src, data)
            && let Src::Udp(addr) = src
        {
            self.answer_direct(peer, addr);
        }
    }

    /// Called when a direct path just came up, typically from a probe while
    /// relayed. An immediate keepalive back lets the other side switch now
    /// instead of at its next keepalive.
    fn answer_direct(&self, peer: &Peer, addr: SocketAddr) {
        let mut out = [0u8; 64];
        let n = {
            let mut tunn = peer.tunn();
            if tunn.current_send_session().is_none() {
                return;
            }
            tunn.encapsulate(&[], &mut out).len_if_network()
        };
        if let Some(n) = n {
            self.send_now(&out[..n], addr);
        }
    }

    fn reply(&self, peer: &Peer, data: &[u8], src: Src) {
        match src {
            Src::Udp(addr) => self.send_now(data, addr),
            Src::Relay => self.relay_send(&peer.key, std::iter::once(data)),
            Src::Via(_, addr) => self.send_via(addr, &peer.key, data),
        }
    }

    /// IPv4 destinations become IPv4-mapped IPv6 addresses on a dual-stack socket
    fn wire(&self, addr: SocketAddr) -> SocketAddr {
        match addr {
            SocketAddr::V4(v4) if self.dual_stack => {
                SocketAddr::new(IpAddr::V6(v4.ip().to_ipv6_mapped()), v4.port())
            }
            _ => addr,
        }
    }

    fn send_now(&self, data: &[u8], dst: SocketAddr) {
        if let Err(e) = self.udp.try_send_to(data, self.wire(dst)) {
            tracing::trace!(%dst, "udp send failed: {e}");
        }
    }

    /// Re-sends the pending handshake initiation, if it is still current
    fn resend_init(&self, peer: &Peer) {
        let init = {
            let info = peer.info.lock().unwrap();
            match &info.last_init {
                Some((pkt, at)) if at.elapsed() < PUNCH_WINDOW && info.online => pkt.clone(),
                _ => return,
            }
        };
        self.send_routed(peer, &init);
    }

    /// The load gate for handshake initiations, before any Diffie-Hellman. A
    /// replayed or forged initiation passes mac1, so past the limit a sender
    /// gets a cookie reply and must come back with it (WireGuard's mac2);
    /// over the relay, which has no address to bind a cookie to, it is dropped.
    fn handshake_allowed(&self, dgram: &[u8], src: Src) -> bool {
        if dgram.len() != 148 || dgram[..4] != [1, 0, 0, 0] {
            return true;
        }
        self.mac1.reset_count();
        let addr = match src {
            Src::Udp(addr) => Some(addr),
            Src::Relay | Src::Via(..) => None,
        };
        let mut cookie = [0u8; 64];
        match self
            .mac1
            .verify_packet(addr.map(|a| a.ip()), dgram, &mut cookie)
        {
            // Only a cookie proves the address, so only then is it worth a bucket
            Ok(_) => addr.is_none_or(|a| !self.mac1.is_loaded() || self.source_allowed(a.ip())),
            Err(TunnResult::WriteToNetwork(reply)) => {
                if let Some(addr) = addr {
                    self.send_now(reply, addr);
                }
                false
            }
            Err(_) => false,
        }
    }

    /// Networks other peers route, for the exit node only
    fn foreign_to(&self, peer: &Peer) -> Option<Arc<[Ipv4Net]>> {
        if !peer.is_exit.load(Ordering::Relaxed) {
            return None;
        }
        self.peers.read().unwrap().routed.clone()
    }

    fn source_allowed(&self, ip: std::net::IpAddr) -> bool {
        charge_source(
            &mut self.handshake_sources.lock().unwrap(),
            ip,
            Instant::now(),
        )
    }

    fn lookup_incoming(&self, pkt: &[u8]) -> Option<Arc<Peer>> {
        let peers = self.peers.read().unwrap();
        match Tunn::parse_incoming_packet(pkt).ok()? {
            Packet::HandshakeInit(h) => {
                // Only senders who know our public key get a Diffie-Hellman out of us
                if !self.mac1.verify_mac1(pkt) {
                    return None;
                }
                let half = parse_handshake_anon(&self.private, &self.public, &h).ok()?;
                peers.by_key.get(&Key(half.peer_static_public)).cloned()
            }
            Packet::HandshakeResponse(p) => peers.by_index.get(&(p.receiver_idx >> 8)).cloned(),
            Packet::PacketCookieReply(p) => peers.by_index.get(&(p.receiver_idx >> 8)).cloned(),
            Packet::PacketData(p) => peers.by_index.get(&(p.receiver_idx >> 8)).cloned(),
        }
    }

    /// The data-plane stages, each run on its own thread:
    ///
    /// ```text
    ///   tun-read --+-- encrypt[0..K] --+-- udp-send
    ///   udp-recv --+-- decrypt[0..K] --+-- tun-write
    /// ```
    ///
    /// Work is dealt to the K crypto workers round-robin and collected in the
    /// same cyclic order. As every channel is FIFO, packets leave in arrival
    /// order without a reorder buffer. Buffers circulate through free lists, so
    /// the hot path does not allocate and a stage waits only when every buffer
    /// is in flight.
    pub fn data_plane_tasks(self: &Arc<Self>) -> Vec<Stage> {
        let gro = self.udp_state.gro_segments().max(1);
        let slot_len = (gro * 1500).clamp(PKT_BUF, MAX_PACKET);
        let base = crate::memory::current().unwrap_or(6 << 20);
        let plan = buffer_plan(
            self.memory_limit_mb,
            self.vnet_hdr && gro > 1,
            slot_len,
            base,
        );
        tracing::info!(
            limit_mb = ?self.memory_limit_mb,
            workers = plan.workers,
            depth = plan.depth,
            rx_slots = plan.rx_slots,
            buffers_kib = plan.bytes(slot_len) / 1024,
            base_kib = base / 1024,
            "data-plane buffers"
        );
        let (k, depth) = (plan.workers, plan.depth);
        let mut tasks: Vec<(&'static str, StageTask)> = Vec::new();

        let (job_free_tx, job_free_rx) = mpsc::channel::<TxJob>(k * depth);
        for _ in 0..k * depth {
            job_free_tx
                .try_send(TxJob::new())
                .expect("room for every job");
        }
        let (mut to_encrypt, mut from_encrypt) = (Vec::new(), Vec::new());
        for stage in ENCRYPT_STAGES.iter().take(k) {
            let (in_tx, in_rx) = mpsc::channel::<TxJob>(depth);
            let (out_tx, out_rx) = mpsc::channel::<TxJob>(depth);
            to_encrypt.push(in_tx);
            from_encrypt.push(out_rx);
            tasks.push((*stage, Box::pin(self.clone().encrypt_loop(in_rx, out_tx))));
        }
        tasks.push((
            "tun-read",
            Box::pin(self.clone().tun_loop(job_free_rx, to_encrypt)),
        ));
        tasks.push((
            "udp-send",
            Box::pin(self.clone().udp_send_loop(from_encrypt, job_free_tx)),
        ));

        let slots = plan.rx_slots;
        // Enough spare receive buffers to keep every decrypt worker busy
        let spare_n = plan.spare(slot_len);
        let (spare_tx, spare_rx) = mpsc::channel::<Vec<u8>>(spare_n);
        for _ in 0..spare_n {
            spare_tx
                .try_send(vec![0u8; slot_len])
                .expect("room for every spare slot");
        }
        let (mut to_decrypt, mut from_decrypt) = (Vec::new(), Vec::new());
        for stage in DECRYPT_STAGES.iter().take(k) {
            let (train_tx, train_rx) = mpsc::channel::<Vec<Train>>(depth);
            let (full, free) = pipeline(depth, RxBatch::new);
            to_decrypt.push(train_tx);
            from_decrypt.push((full.1, free.0));
            tasks.push((
                *stage,
                Box::pin(
                    self.clone()
                        .decrypt_loop(train_rx, spare_tx.clone(), full.0, free.1),
                ),
            ));
        }
        tasks.push((
            "udp-recv",
            Box::pin(
                self.clone()
                    .udp_loop(to_decrypt, spare_rx, spare_n, slots, slot_len),
            ),
        ));
        tasks.push((
            "tun-write",
            Box::pin(self.clone().tun_write_loop(from_decrypt)),
        ));
        let (mut tun, mut udp) = match self.reactors.lock().unwrap().take() {
            Some(own) => (Some(own.tun), Some(own.udp)),
            None => (None, None),
        };
        let stage = |(name, task): (&'static str, StageTask)| Stage {
            name,
            task,
            reactor: match name {
                "tun-read" => tun.take(),
                "udp-recv" => udp.take(),
                _ => None,
            },
        };
        tasks.into_iter().map(stage).collect()
    }

    async fn tun_loop(
        self: Arc<Self>,
        mut free: mpsc::Receiver<TxJob>,
        workers: Vec<mpsc::Sender<TxJob>>,
    ) -> Result<()> {
        #[cfg(target_os = "linux")]
        let mut original = vec![0u8; TUN_OFFSET + MAX_PACKET];
        let mut turn = 0usize;
        let mut held = crate::smooth::Held::default();
        loop {
            let mut job = free.recv().await.context("udp-send stage stopped")?;
            // Reading stops without a loss when a packet that waits is due
            #[cfg(target_os = "linux")]
            let n = {
                let first = tokio::select! {
                    biased;
                    n = self.tun.recv_multiple(
                        &mut original,
                        &mut job.bufs[..TUN_READ],
                        &mut job.sizes[..TUN_READ],
                        0,
                    ) => Some(n.context("reading TUN device")?),
                    () = held.ready(&self.smooth) => None,
                };
                let mut n = first.unwrap_or(0);
                // Under load more super-packets are already waiting: take them
                // into the same job, which halves the hand-offs between stages
                while first.is_some() && n + TUN_READ <= TUN_BATCH {
                    let (bufs, sizes) = (
                        &mut job.bufs[n..n + TUN_READ],
                        &mut job.sizes[n..n + TUN_READ],
                    );
                    match self.tun.try_recv_multiple(&mut original, bufs, sizes, 0) {
                        Ok(m) => {
                            Stats::add(&self.stats.tun_reads, 1);
                            n += m;
                        }
                        Err(_) => break,
                    }
                }
                n
            };
            #[cfg(not(target_os = "linux"))]
            let n = {
                let first = tokio::select! {
                    biased;
                    len = self.tun.recv(&mut job.bufs[0]) => {
                        Some(len.context("reading TUN device")?)
                    }
                    () = held.ready(&self.smooth) => None,
                };
                let mut n = 0;
                if let Some(len) = first {
                    job.sizes[0] = len;
                    n = 1;
                }
                // Packets already waiting go along, so a burst costs one
                // hand-off per stage and leaves in batches
                while (1..TUN_BATCH).contains(&n) {
                    match self.tun.try_recv(&mut job.bufs[n]) {
                        Ok(len) => job.sizes[n] = len,
                        Err(_) => break,
                    }
                    n += 1;
                }
                n
            };
            if let Some(f) = self.forward.read().unwrap().as_ref() {
                for j in 0..n {
                    f.outbound(&mut job.bufs[j][..job.sizes[j]]);
                }
            }
            job.n = if self.upload.on() || self.smooth.on() || !held.is_empty() {
                self.police(&mut job, n, &mut held)
            } else {
                n
            };
            Stats::add(&self.stats.tun_reads, 1);
            Stats::add(&self.stats.tun_read_pkts, n);
            let t0 = Instant::now();
            self.plan_runs(&mut job);
            Stats::time(&self.stats.busy_tun_read, t0);
            let worker = &workers[turn % workers.len()];
            turn = turn.wrapping_add(1);
            worker
                .send(job)
                .await
                .map_err(|_| anyhow::anyhow!("encrypt stage stopped"))?;
        }
    }

    /// Whether a packet may leave over this device's line now
    fn may_leave(&self, packet: &[u8]) -> bool {
        self.smooth.allow(packet, self.mesh) && self.upload.allow_packet(packet)
    }

    /// Keeps the packets that may leave now at the front, and adds those whose
    /// turn it is of the ones that wait
    fn police(&self, job: &mut TxJob, n: usize, held: &mut crate::smooth::Held) -> usize {
        let mut kept = 0;
        for j in 0..n {
            let p = &job.bufs[j][..job.sizes[j]];
            if !self.upload.allow_packet(p)
                || held.takes(&self.smooth, p, self.mesh)
                || !self.smooth.allow(p, self.mesh)
            {
                continue;
            }
            job.bufs.swap(j, kept);
            job.sizes[kept] = job.sizes[j];
            kept += 1;
        }
        let now = Instant::now();
        while kept < TUN_BATCH
            && let Some(p) = held.next(&self.smooth, now)
        {
            job.bufs[kept][..p.len()].copy_from_slice(&p);
            job.sizes[kept] = p.len();
            kept += 1;
        }
        kept
    }

    /// Splits a TUN read into runs of consecutive packets for the same peer
    /// (a TSO super-packet is always one run) and, where a session exists,
    /// reserves the run's send counters and records it as sent.
    fn plan_runs(&self, job: &mut TxJob) {
        job.runs.clear();
        let (bufs, sizes, n) = (&job.bufs, &job.sizes, job.n);
        let ipv4 = |j: usize| sizes[j] >= 20 && bufs[j][0] >> 4 == 4;
        let looped =
            |j: usize| own_tunnel_datagram(&bufs[j][..sizes[j]], self.self_ip, self.listen_port);
        let mut i = 0;
        while i < n {
            if !ipv4(i) {
                i += 1; // IPv4 only
                continue;
            }
            // The tunnel's own datagrams, routed into the tunnel because the
            // socket's bypass did not hold: carrying them would hand the peer
            // our mesh address as a direct endpoint, which loops
            if looped(i) {
                if !self.looped_warned.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        "the tunnel's own packets are routed into the tunnel (the exit-node bypass of its socket did not hold); dropping them, so peers are reached through the relay"
                    );
                }
                i += 1;
                continue;
            }
            let dst_ip: [u8; 4] = bufs[i][16..20].try_into().unwrap();
            let mut end = i + 1;
            while end < n && ipv4(end) && bufs[end][16..20] == dst_ip && !looped(end) {
                end += 1;
            }
            let range = i..end;
            i = end;
            let dst = Ipv4Addr::from(dst_ip);
            let mut behind = None;
            let peer = {
                let peers = self.peers.read().unwrap();
                match peers.by_ip.get(&dst) {
                    Some(p) => Some(p.clone()),
                    // Unknown mesh addresses never go to the exit node
                    None if !self.mesh.contains(dst) => {
                        peers.routed(dst).or(peers.exit.as_ref()).cloned()
                    }
                    None => {
                        behind = peers.behind.get(&dst).cloned();
                        behind.as_ref().map(|b| b.hub.clone())
                    }
                }
            };
            let Some(peer) = peer else {
                if dst == self.dns_ip {
                    for j in range {
                        let _ = self.dns_queries.try_send(bufs[j][..sizes[j]].to_vec());
                    }
                }
                continue;
            };
            if peer.held() || behind.as_ref().is_some_and(|b| b.held) {
                continue;
            }
            let filter = behind.as_ref().map_or(&peer.filter, |b| &b.filter);
            for j in range.clone() {
                // What others send through this device is no flow of its own
                let src = Ipv4Addr::from(<[u8; 4]>::try_from(&bufs[j][12..16]).unwrap());
                if src == self.self_ip || crate::host::is_own(src) {
                    filter.outbound(&bufs[j][..sizes[j]]);
                }
            }
            if self.smooth.on() {
                let live = range.clone().map(|j| &bufs[j][..sizes[j]]);
                self.note_live(&peer, live);
            }
            let session = {
                let mut tunn = peer.tunn();
                tunn.current_send_session().map(|s| {
                    let first = s.reserve_counters(range.len() as u64);
                    tunn.note_sent(range.clone().map(|j| sizes[j]).sum(), true);
                    (s, first)
                })
            };
            job.runs.push(TxRun {
                range,
                peer,
                session,
            });
        }
    }

    async fn encrypt_loop(
        self: Arc<Self>,
        mut jobs: mpsc::Receiver<TxJob>,
        done: mpsc::Sender<TxJob>,
    ) -> Result<()> {
        let mut lens: Vec<usize> = Vec::with_capacity(TUN_BATCH);
        while let Some(mut job) = jobs.recv().await {
            let c0 = Instant::now();
            job.out.clear();
            job.sends.clear();
            let mut runs = std::mem::take(&mut job.runs);
            for run in &runs {
                let start = job.out.len();
                lens.clear();
                match &run.session {
                    Some((session, first)) => {
                        let packets: Vec<&[u8]> = run
                            .range
                            .clone()
                            .map(|j| &job.bufs[j][..job.sizes[j]])
                            .collect();
                        crate::crypto::encrypt_batch(session, *first, &packets, &mut job.out);
                        lens.extend(packets.iter().map(|p| p.len() + crate::crypto::OVERHEAD));
                    }
                    None => {
                        // Without a session Tunn queues the packets and starts a handshake
                        let mut tunn = run.peer.tunn();
                        for j in run.range.clone() {
                            let at = job.out.len();
                            job.out.resize(at + (job.sizes[j] + 32).max(148), 0);
                            match tunn.encapsulate(&job.bufs[j][..job.sizes[j]], &mut job.out[at..])
                            {
                                TunnResult::WriteToNetwork(b) => {
                                    let len = b.len();
                                    job.out.truncate(at + len);
                                    lens.push(len);
                                }
                                TunnResult::Err(e) => {
                                    tracing::trace!("encapsulate: {e:?}");
                                    job.out.truncate(at);
                                }
                                _ => job.out.truncate(at),
                            }
                        }
                    }
                }
                let mut at = start;
                let route = if run.session.is_some() {
                    self.route_of(&run.peer)
                } else {
                    Route::Search { relay: false }
                };
                let dst = match route {
                    Route::Direct(dst) => Some(Dest::Udp(dst)),
                    // Without the server, the way that was lost is the only
                    // one there may be, and it may work again already
                    Route::Relay if !self.control_connected.load(Ordering::Relaxed) => {
                        Some(run.peer.lost_endpoint().map_or(Dest::Relay, Dest::Udp))
                    }
                    Route::Relay => Some(Dest::Relay),
                    Route::Via(addr) => Some(Dest::Via(addr)),
                    Route::Search { .. } => None,
                };
                match dst {
                    // One relay frame per GSO group when relayed
                    Some(dst) => {
                        let max = self.max_segments();
                        // With a session, `lens` are of the run's packets
                        let goes_first = |i: usize| {
                            let j = run.range.start + i;
                            self.goes_first(&job.bufs[j][..job.sizes[j]])
                        };
                        for (part, first) in alike(lens.len(), goes_first) {
                            let lens = &lens[part];
                            for (i, count) in gso_groups(lens, max, MAX_GSO_BYTES) {
                                let total: usize = lens[i..i + count].iter().sum();
                                let send = TxSend {
                                    peer: run.peer.clone(),
                                    dst,
                                    start: at,
                                    seg: lens[i],
                                    count,
                                    total,
                                    first,
                                };
                                job.sends.push(send);
                                at += total;
                            }
                        }
                    }
                    // Handshakes or an undiscovered path, so each datagram tries every route
                    None => {
                        for &len in &lens {
                            let send = TxSend {
                                peer: run.peer.clone(),
                                dst: Dest::Search,
                                start: at,
                                seg: len,
                                count: 1,
                                total: len,
                                first: false,
                            };
                            job.sends.push(send);
                            at += len;
                        }
                    }
                }
            }
            runs.clear();
            job.runs = runs;
            Stats::time(&self.stats.crypto_tx, c0);
            if done.send(job).await.is_err() {
                anyhow::bail!("udp-send stage stopped");
            }
        }
        anyhow::bail!("tun-read stage stopped")
    }

    /// Collects jobs from the encrypt workers in the order they were dealt
    async fn udp_send_loop(
        self: Arc<Self>,
        mut workers: Vec<mpsc::Receiver<TxJob>>,
        free: mpsc::Sender<TxJob>,
    ) -> Result<()> {
        let k = workers.len();
        let mut turn = 0usize;
        loop {
            let Some(mut job) = workers[turn % k].recv().await else {
                break;
            };
            turn = turn.wrapping_add(1);
            let t0 = Instant::now();
            let relay_deadline = t0 + RELAY_JOB_WAIT;
            for send in &job.sends {
                let contents = &job.out[send.start..send.start + send.total];
                match send.dst {
                    Dest::Udp(dst) => {
                        let r = self
                            .send_group(
                                self.wire(dst),
                                contents,
                                send.seg,
                                send.first,
                                t0 + QUEUE_WAIT,
                            )
                            .await;
                        if let Err(e) = r {
                            tracing::trace!(%dst, segments = send.count, "udp send failed: {e}");
                        }
                        Stats::add(&self.stats.udp_sends, 1);
                        Stats::add(&self.stats.udp_send_segs, send.count);
                    }
                    Dest::Relay => {
                        // Small datagrams (a game's packets, a ping) travel one to a
                        // frame, and so in the small lane, ahead of any download; a
                        // train's short last one too
                        let seg = send.seg.max(1);
                        let tail = if send.count > 1 {
                            contents.len() % seg
                        } else {
                            0
                        };
                        let (bulk, tail) = contents.split_at(contents.len() - tail);
                        let per_frame = if seg <= SMALL_DATAGRAM {
                            seg
                        } else {
                            (RELAY_FRAME_BYTES / seg).max(1) * seg
                        };
                        for part in bulk.chunks(per_frame) {
                            self.relay_send_paced(&send.peer.key, part.chunks(seg), relay_deadline)
                                .await;
                        }
                        if !tail.is_empty() {
                            self.relay_send_paced(
                                &send.peer.key,
                                std::iter::once(tail),
                                relay_deadline,
                            )
                            .await;
                        }
                    }
                    Dest::Via(addr) => {
                        let to = self.wire(addr);
                        for seg in contents.chunks(send.seg.max(1)) {
                            let d = Self::via_datagram(VIA_TO, &send.peer.key, seg);
                            let r = self
                                .udp
                                .async_io(Interest::WRITABLE, || self.udp.try_send_to(&d, to))
                                .await;
                            if let Err(e) = r {
                                tracing::trace!(%addr, "udp send failed: {e}");
                            }
                        }
                    }
                    Dest::Search => self.send_to_peer(&send.peer, contents),
                }
            }
            job.sends.clear();
            Stats::time(&self.stats.busy_udp_send, t0);
            if free.send(job).await.is_err() {
                anyhow::bail!("tun-read stage stopped");
            }
        }
        anyhow::bail!("encrypt stage stopped")
    }

    /// Datagrams per send call
    fn max_segments(&self) -> usize {
        // Windows' own segmentation (USO) is left to the network driver, some
        // of which lose such datagrams without an error
        if cfg!(windows) {
            1
        } else {
            self.udp_state.max_gso_segments()
        }
    }

    /// Sends `data` as datagrams of `seg` bytes. Waits for socket space, and
    /// until `deadline` for the network card's queue: dropping there would
    /// make every sender in the tunnel slow down.
    async fn send_group(
        &self,
        to: SocketAddr,
        data: &[u8],
        seg: usize,
        first: bool,
        deadline: Instant,
    ) -> std::io::Result<()> {
        let mut rest = data;
        loop {
            let r = self
                .udp
                .async_io(Interest::WRITABLE, || {
                    self.try_send_group(to, &mut rest, seg, first)
                })
                .await;
            match r {
                Err(e) if queue_full(&e) && Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                r => return r,
            }
        }
    }

    /// Takes what was sent off the front of `rest`
    fn try_send_group(
        &self,
        to: SocketAddr,
        rest: &mut &[u8],
        seg: usize,
        #[cfg_attr(not(target_os = "macos"), allow(unused_variables))] first: bool,
    ) -> std::io::Result<()> {
        #[cfg(target_os = "macos")]
        if self.udp_state.is_apple_fast_path_enabled() {
            use std::os::fd::AsRawFd;
            while !rest.is_empty() {
                let n = crate::apple_udp::send(self.udp.as_raw_fd(), to, rest, seg, first)?;
                *rest = &rest[(n * seg).min(rest.len())..];
            }
            return Ok(());
        }
        let transmit = Transmit {
            destination: to,
            ecn: None,
            contents: rest,
            segment_size: (rest.len() > seg).then_some(seg),
            src_ip: None,
        };
        self.udp_state.try_send((&self.udp).into(), &transmit)
    }

    /// Deals each GRO train, buffer and all, to the decrypt workers. Filled
    /// slots are swapped for spare ones, so receiving waits only when every
    /// spare slot is in flight.
    async fn udp_loop(
        self: Arc<Self>,
        workers: Vec<mpsc::Sender<Vec<Train>>>,
        mut spare: mpsc::Receiver<Vec<u8>>,
        spare_n: usize,
        slots: usize,
        slot_len: usize,
    ) -> Result<()> {
        let mut rx: Vec<Vec<u8>> = (0..slots).map(|_| vec![0u8; slot_len]).collect();
        let mut meta = vec![RecvMeta::default(); slots];
        let mut turn = 0usize;
        let mut faults = Faults::default();
        loop {
            let r = self
                .udp
                .async_io(Interest::READABLE, || {
                    let mut iov: Vec<IoSliceMut<'_>> =
                        rx.iter_mut().map(|b| IoSliceMut::new(b)).collect();
                    self.udp_state.recv((&self.udp).into(), &mut iov, &mut meta)
                })
                .await;
            let n = match r {
                Ok(n) => {
                    faults.clear();
                    n
                }
                // Windows surfaces ICMP port-unreachable as WSAECONNRESET on the next recv
                Err(e) => {
                    tracing::trace!("udp recv: {e}");
                    match faults.add(&e, Instant::now()) {
                        Fault::Retry => {}
                        Fault::Wait(time) => tokio::time::sleep(time).await,
                        Fault::GiveUp => return Err(e).context("receiving from the UDP socket"),
                    }
                    continue;
                }
            };
            Stats::add(&self.stats.udp_recvs, 1);
            let t0 = Instant::now();
            // Trains from one receive go to a worker together, up to a batch of
            // datagrams, so a burst costs one hand-off instead of one per train.
            // A job holds fewer buffers than there are spares, or waiting for
            // the next spare could wait on itself.
            let max_trains = spare_n.saturating_sub(1).max(1);
            let mut job: Vec<Train> = Vec::with_capacity(n);
            let mut dgrams = 0;
            for (m, slot) in meta.iter().zip(rx.iter_mut()).take(n) {
                let stride = if m.stride == 0 {
                    m.len.max(1)
                } else {
                    m.stride
                };
                let count = m.len.div_ceil(stride);
                Stats::add(&self.stats.udp_recv_dgrams, count);
                if !job.is_empty() && (dgrams + count > RX_BATCH || job.len() >= max_trains) {
                    let worker = &workers[turn % workers.len()];
                    turn = turn.wrapping_add(1);
                    worker
                        .send(std::mem::take(&mut job))
                        .await
                        .map_err(|_| anyhow::anyhow!("decrypt stage stopped"))?;
                    dgrams = 0;
                }
                let w = Instant::now();
                let fresh = spare.recv().await.context("decrypt stage stopped")?;
                Stats::time(&self.stats.wait_udp_recv, w);
                let buf = std::mem::replace(slot, fresh);
                job.push(Train {
                    buf,
                    len: m.len,
                    stride,
                    src: canonical(m.addr),
                });
                dgrams += count;
            }
            if !job.is_empty() {
                let worker = &workers[turn % workers.len()];
                turn = turn.wrapping_add(1);
                worker
                    .send(job)
                    .await
                    .map_err(|_| anyhow::anyhow!("decrypt stage stopped"))?;
            }
            Stats::time(&self.stats.busy_udp_recv, t0);
        }
    }

    /// Emits exactly one batch per job of trains, possibly empty, so
    /// tun-write can collect them in the order they were dealt.
    async fn decrypt_loop(
        self: Arc<Self>,
        mut trains: mpsc::Receiver<Vec<Train>>,
        spare: mpsc::Sender<Vec<u8>>,
        full: mpsc::Sender<RxBatch>,
        mut free: mpsc::Receiver<RxBatch>,
    ) -> Result<()> {
        while let Some(job) = trains.recv().await {
            let mut batch = free.recv().await.context("tun-write stage stopped")?;
            let c0 = Instant::now();
            for train in &job {
                // A datagram from inside the mesh came through the tunnel
                // itself. Taking its source as a direct endpoint would send
                // our answers back into the tunnel, where they loop and die
                if matches!(train.src.ip(), IpAddr::V4(ip) if self.mesh.contains(ip)) {
                    tracing::trace!(src = %train.src, "dropping a tunnel datagram that came through the tunnel");
                    continue;
                }
                self.receive_run(
                    train.buf[..train.len].chunks(train.stride),
                    Src::Udp(train.src),
                    &mut batch,
                );
            }
            Stats::time(&self.stats.crypto_rx, c0);
            for train in job {
                if spare.send(train.buf).await.is_err() {
                    anyhow::bail!("udp-recv stage stopped");
                }
            }
            if full.send(batch).await.is_err() {
                anyhow::bail!("tun-write stage stopped");
            }
        }
        anyhow::bail!("udp-recv stage stopped")
    }

    /// Collects batches from the decrypt workers in dealing order
    async fn tun_write_loop(
        self: Arc<Self>,
        mut workers: Vec<(mpsc::Receiver<RxBatch>, mpsc::Sender<RxBatch>)>,
    ) -> Result<()> {
        let mut gro = crate::gro::Coalescer::new();
        let k = workers.len();
        let mut turn = 0usize;
        loop {
            let (full, free) = &mut workers[turn % k];
            turn = turn.wrapping_add(1);
            let Some(mut batch) = full.recv().await else {
                break;
            };
            let len = batch.len;
            if len > 0 {
                Stats::add(&self.stats.tun_write_pkts, len);
                let t0 = Instant::now();
                self.write_tun(&mut batch.bufs[..len], &mut gro).await;
                Stats::time(&self.stats.busy_tun_write, t0);
            }
            batch.len = 0;
            if free.send(batch).await.is_err() {
                anyhow::bail!("decrypt stage stopped (handing back a batch)");
            }
        }
        anyhow::bail!("decrypt stage stopped")
    }

    /// Decrypts runs of transport-data packets for the same session as a
    /// batch, with one peer lookup and two short `Tunn` locks. Anything else
    /// goes through [`Self::receive`].
    fn receive_run<'a>(&self, dgrams: impl Iterator<Item = &'a [u8]>, src: Src, b: &mut RxBatch) {
        let own_routes = self.own_routes.read().unwrap().clone();
        let here = self.here(&own_routes);
        let mut dgrams = dgrams.peekable();
        let mut run: Vec<&[u8]> = Vec::with_capacity(RX_BATCH);
        let mut results = Vec::with_capacity(RX_BATCH);
        while let Some(d) = dgrams.next() {
            if let Src::Udp(from) = src
                && d.len() > VIA_HEADER
                && matches!(d[0], VIA_TO | VIA_FROM)
            {
                if d[0] == VIA_TO {
                    self.pass_on(d, from);
                } else {
                    self.passed_on_to_us(d, from, b);
                }
                continue;
            }
            if b.len == b.bufs.len() {
                if b.len >= RX_BATCH_MAX {
                    return;
                }
                b.bufs.push(vec![0u8; PKT_BUF]);
            }
            let Some(r_idx) = data_receiver_index(d) else {
                if self.receive(d, src, &mut b.bufs[b.len]) {
                    b.len += 1;
                }
                continue;
            };
            let Some(peer) = self
                .peers
                .read()
                .unwrap()
                .by_index
                .get(&(r_idx >> 8))
                .cloned()
            else {
                continue;
            };
            let session = peer.tunn().session_for(r_idx);
            let Some(session) = session else {
                // Let Tunn reject an unknown or expired session
                if self.receive(d, src, &mut b.bufs[b.len]) {
                    b.len += 1;
                }
                continue;
            };
            run.clear();
            run.push(d);
            let room = (RX_BATCH_MAX - b.len).min(RX_BATCH);
            while run.len() < room {
                match dgrams.next_if(|n| data_receiver_index(n) == Some(r_idx)) {
                    Some(n) => run.push(n),
                    None => break,
                }
            }
            while b.bufs.len() < b.len + run.len() {
                b.bufs.push(vec![0u8; PKT_BUF]);
            }

            let (peer_routes, foreign) = (peer.routes(), self.foreign_to(&peer));
            let behind = peer.behind();
            let allowed = peer.allowed_src(
                self.mesh,
                &peer_routes,
                foreign.as_deref().unwrap_or_default(),
                &behind,
            );
            crate::crypto::decrypt_batch(
                &session,
                &run,
                &mut b.bufs[b.len..],
                TUN_OFFSET,
                allowed,
                &mut results,
            );

            // Keep delivered packets contiguous and in order
            let first = b.len;
            // `proves`: something besides the peer's own ping requests, which
            // it sends whatever it hears from us, so they show only that it
            // reaches us and must not keep a dead direct path alive
            let (mut bytes, mut authenticated, mut proves) = (0, false, false);
            for (i, r) in results.iter().enumerate() {
                match *r {
                    crate::crypto::Decrypted::Packet(len) => {
                        authenticated = true;
                        let pkt = &b.bufs[first + i][TUN_OFFSET..TUN_OFFSET + len];
                        proves |= !matches!(
                            crate::ping::parse(pkt),
                            Some(crate::ping::Msg::Request(_) | crate::ping::Msg::Wake(..))
                        );
                        if self.take_ping(&peer, pkt) {
                            continue;
                        }
                        match self.admit(&peer, pkt, &here) {
                            Fate::Ours => {}
                            Fate::PassedOn => {
                                bytes += len;
                                continue;
                            }
                            Fate::Dropped => continue,
                        }
                        b.bufs.swap(first + i, b.len);
                        b.len += 1;
                        bytes += len;
                        authenticated = true;
                    }
                    crate::crypto::Decrypted::Authenticated => {
                        authenticated = true;
                        proves = true;
                    }
                    crate::crypto::Decrypted::Rejected => {
                        tracing::trace!(?src, "transport packet rejected")
                    }
                }
            }
            if self.smooth.on() {
                let got = &b.bufs[first..b.len];
                self.note_live(&peer, got.iter().map(|p| ip_packet(&p[TUN_OFFSET..])));
            }
            if authenticated {
                peer.tunn().note_received(r_idx, bytes, bytes > 0);
            }
            if proves
                && peer.mark_rx(src, bytes > 0)
                && let Src::Udp(addr) = src
            {
                self.answer_direct(&peer, addr);
            }
        }
    }

    /// A ping or wake request (see `ping`) is handled here, not given to the system
    fn take_ping(&self, peer: &Peer, packet: &[u8]) -> bool {
        use crate::ping::Msg;
        let Some(msg) = crate::ping::parse(packet) else {
            return false;
        };
        // Only between daemons, never from a plain app through one
        if packet[12..16] != peer.ip().octets() {
            return true;
        }
        let for_me = packet[16..20] == self.self_ip.octets();
        match msg {
            Msg::Request(nonce) if for_me => {
                let ip = peer.info.lock().unwrap().ip;
                self.send_ping(peer, Msg::Reply(nonce), ip);
            }
            Msg::Reply(nonce) if nonce >= crate::smooth::NONCES => {
                self.smooth.answered(&peer.key, nonce, Instant::now());
            }
            Msg::Reply(nonce) => peer
                .info
                .lock()
                .unwrap()
                .ping
                .answered(nonce, Instant::now()),
            // Only from peers that may reach this device in full, onto one of its own networks
            Msg::Wake(mac, to) if for_me && !peer.held() && !peer.filter.restricted() => {
                let mut last = self.last_wake.lock().unwrap();
                if last.is_some_and(|t| t.elapsed() < Duration::from_millis(200)) {
                    return true;
                }
                *last = Some(Instant::now());
                drop(last);
                if crate::lan::ports().iter().any(|p| p.broadcast() == to) {
                    let from = peer.info.lock().unwrap().hostname.clone();
                    match crate::lan::send_magic(mac, to) {
                        Ok(()) => tracing::info!(%from, %to, "sent a Wake-on-LAN packet"),
                        Err(e) => tracing::warn!(%to, "Wake-on-LAN: {e}"),
                    }
                }
            }
            _ => {}
        }
        true
    }

    /// Streams go before what else this device sends (see `smooth`)
    pub fn set_smooth(&self, on: bool) {
        if self.smooth.on() != on {
            self.smooth.set(on);
            self.smooth_changed.notify_one();
        }
    }

    fn note_live<'a>(&self, peer: &Peer, packets: impl Iterator<Item = &'a [u8]>) {
        let live = packets.filter(|p| crate::smooth::live(p, self.mesh));
        let bytes: usize = live.map(<[u8]>::len).sum();
        peer.live.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    #[cfg(target_os = "macos")]
    fn goes_first(&self, packet: &[u8]) -> bool {
        self.marks && self.smooth.on() && crate::smooth::live(packet, self.mesh)
    }

    /// quinn-udp sets the field itself, and Windows takes no marks this way
    #[cfg(not(target_os = "macos"))]
    fn goes_first(&self, _: &[u8]) -> bool {
        false
    }

    /// Looks for streams, and for queues that they wait in
    pub async fn smooth_loop(self: Arc<Self>) -> Result<()> {
        let mut tick = tokio::time::interval(crate::smooth::TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            while !self.smooth.on() {
                self.smooth_changed.notified().await;
            }
            tick.tick().await;
            let peers: Vec<Arc<Peer>> = {
                let peers = self.peers.read().unwrap();
                let own = peers.by_key.values().filter(|p| !p.plain && !p.held());
                own.cloned().collect()
            };
            let live: Vec<(Key, u64)> = (peers.iter())
                .map(|p| (p.key, p.live.load(Ordering::Relaxed)))
                .collect();
            for (key, nonce) in self.smooth.tick(&live, Instant::now()) {
                if let Some(p) = peers.iter().find(|p| p.key == key) {
                    self.send_ping(p, crate::ping::Msg::Request(nonce), p.ip());
                }
            }
        }
    }

    fn send_ping(&self, peer: &Peer, msg: crate::ping::Msg, to: Ipv4Addr) {
        let packet = crate::ping::build(msg, self.self_ip, to);
        let mut out = [0u8; 160];
        let n = peer.tunn().encapsulate(&packet, &mut out).len_if_network();
        if let Some(n) = n {
            self.send_routed(peer, &out[..n]);
        }
    }

    /// Wakes a device: from this one if it is on the same local network, and
    /// through every online peer that is. Returns who sent the packet.
    pub fn wake(&self, name: &str) -> anyhow::Result<Vec<String>> {
        let (key, hostname, _) = self.find_peer(name)?;
        let peers: Vec<Arc<Peer>> = self
            .peers
            .read()
            .unwrap()
            .by_key
            .values()
            .cloned()
            .collect();
        let target = peers
            .iter()
            .find(|p| p.key == key)
            .map(|p| p.info.lock().unwrap().lan.clone())
            .unwrap_or_default();
        if target.is_empty() {
            anyhow::bail!(
                "{hostname} has not told the server its network card yet (it needs to run retail once while on)"
            );
        }
        let own = crate::lan::ports();
        let mut sent = Vec::new();
        for t in &target {
            if own.iter().any(|o| o.shares_network(t)) {
                crate::lan::send_magic(t.mac, t.broadcast())
                    .context("sending the Wake-on-LAN packet")?;
                sent.push("this device".to_string());
            }
            for p in peers.iter().filter(|p| p.key != key && !p.held()) {
                let (online, ip, name, near) = {
                    let i = p.info.lock().unwrap();
                    (
                        i.online,
                        i.ip,
                        i.hostname.clone(),
                        i.lan.iter().any(|l| l.shares_network(t)),
                    )
                };
                if online && near {
                    self.send_ping(p, crate::ping::Msg::Wake(t.mac, t.broadcast()), ip);
                    sent.push(name);
                }
            }
        }
        sent.sort();
        sent.dedup();
        if sent.is_empty() {
            anyhow::bail!("no device on {hostname}'s local network is online to wake it");
        }
        Ok(sent)
    }

    /// Handles one datagram. Returns true if `out` now holds an IP packet for
    /// the TUN device (at `TUN_OFFSET`, with `out.len()` marking its end).
    fn receive(&self, dgram: &[u8], src: Src, out: &mut Vec<u8>) -> bool {
        if matches!(src, Src::Udp(_)) && stun::is_stun(dgram) {
            self.handle_stun(dgram);
            return false;
        }
        if !self.handshake_allowed(dgram, src) {
            return false;
        }
        let Some(peer) = self.lookup_incoming(dgram) else {
            return false;
        };
        let response = dgram.len() == 92 && dgram[..4] == [2, 0, 0, 0];
        let need = (TUN_OFFSET + dgram.len()).max(PKT_BUF);
        if out.len() < need {
            out.resize(need, 0);
        }
        let mut tunn = peer.tunn();
        let base = out.as_ptr() as usize;
        let src_ip = match src {
            Src::Udp(addr) => Some(addr.ip()),
            Src::Relay | Src::Via(..) => None,
        };
        match tunn.decapsulate(src_ip, dgram, &mut out[TUN_OFFSET..]) {
            TunnResult::WriteToNetwork(b) => {
                // Replies and packets queued during the handshake go back the way it came
                self.reply(&peer, b, src);
                while let TunnResult::WriteToNetwork(b) =
                    tunn.decapsulate(None, &[], &mut out[TUN_OFFSET..])
                {
                    self.reply(&peer, b, src);
                }
                drop(tunn);
                match src {
                    // Responses return the way the initiation came, so a UDP
                    // response proves both directions
                    Src::Udp(addr) if response => peer.confirm_direct(addr),
                    _ => self.note_rx(&peer, src, false),
                }
                false
            }
            TunnResult::WriteToTunnelV4(b, inner_src) => {
                let (start, len) = (b.as_ptr() as usize - base, b.len());
                drop(tunn);
                let foreign = self.foreign_to(&peer);
                if !peer
                    .allowed_src(
                        self.mesh,
                        &peer.routes(),
                        foreign.as_deref().unwrap_or_default(),
                        &peer.behind(),
                    )
                    .permits(inner_src)
                {
                    tracing::debug!(%inner_src, "dropping packet with spoofed source");
                    return false;
                }
                self.note_rx(&peer, src, true);
                if self.take_ping(&peer, &out[start..start + len]) {
                    return false;
                }
                let own_routes = self.own_routes.read().unwrap().clone();
                let here = self.here(&own_routes);
                if self.admit(&peer, &out[start..start + len], &here) != Fate::Ours {
                    return false;
                }
                if start != TUN_OFFSET {
                    out.copy_within(start..start + len, TUN_OFFSET);
                }
                out.truncate(TUN_OFFSET + len);
                true
            }
            TunnResult::WriteToTunnelV6(..) => false,
            TunnResult::Done => {
                drop(tunn);
                match src {
                    Src::Udp(addr) if response => peer.confirm_direct(addr),
                    _ => self.note_rx(&peer, src, false),
                }
                false
            }
            TunnResult::Err(e) => {
                tracing::trace!(?src, "decapsulate: {e:?}");
                false
            }
        }
    }

    /// With a virtio-net header (Linux offload) runs of TCP segments are merged
    /// first, so a burst costs one write.
    async fn write_tun(&self, bufs: &mut [Vec<u8>], gro: &mut crate::gro::Coalescer) {
        let forward = self.forward.read().unwrap().clone();
        let own_routes = forward
            .as_ref()
            .map(|_| self.own_routes.read().unwrap().clone())
            .unwrap_or_else(|| Arc::from(Vec::new()));
        let here = self.here(&own_routes);
        // Our sockets would reach networks other peers route back through the
        // tunnel, as this device: one peer's grant is not another's
        let routed: Vec<Ipv4Net> = match forward {
            Some(_) => self
                .peers
                .read()
                .unwrap()
                .routes
                .iter()
                .map(|(r, _)| *r)
                .collect(),
            None => Vec::new(),
        };
        // As an exit node, what goes on to the internet leaves over the same line
        let police = (self.upload.on() || self.smooth.on()) && here.exit;
        let upload_ok = |b: &[u8]| {
            !police || b.len() < 20 || {
                let dst = Ipv4Addr::new(b[16], b[17], b[18], b[19]);
                self.mesh.contains(dst)
                    || here.routes.iter().any(|r| r.contains(dst))
                    || self.may_leave(b)
            }
        };
        // Forwarding without the system's NAT: our stack takes what is not for this device
        let keep = |b: &mut [u8]| {
            upload_ok(b)
                && match &forward {
                    Some(f) if b.len() >= 20 && b[16..20] != self.self_ip.octets() => {
                        let dst = Ipv4Addr::new(b[16], b[17], b[18], b[19]);
                        f.inbound(
                            b,
                            here.forwarded(dst) && !routed.iter().any(|r| r.contains(dst)),
                        )
                    }
                    Some(f) => f.inbound(b, false),
                    None => true,
                }
        };
        if !self.vnet_hdr {
            for b in bufs.iter_mut() {
                if keep(&mut b[TUN_OFFSET..]) {
                    self.tun_send(&b[TUN_OFFSET..]).await;
                }
            }
            return;
        }
        for b in bufs.iter_mut() {
            if !keep(&mut b[TUN_OFFSET..]) {
                continue;
            }
            if gro.try_append(&b[TUN_OFFSET..]) {
                continue;
            }
            if let Some(merged) = gro.finish() {
                self.tun_send(merged).await;
            }
            if !gro.start(&b[TUN_OFFSET..]) {
                // With vnet_hdr, TUN_OFFSET is exactly the virtio header length
                b[..TUN_OFFSET].fill(0);
                self.tun_send(b).await;
            }
        }
        if let Some(merged) = gro.finish() {
            self.tun_send(merged).await;
        }
    }

    /// Answers MagicDNS queries (see `magicdns`)
    pub async fn dns_loop(self: Arc<Self>) -> Result<()> {
        let Some(mut queries) = self.dns_queries_rx.lock().unwrap().take() else {
            return Ok(());
        };
        while let Some(q) = queries.recv().await {
            let Some(reply) =
                crate::magicdns::answer(&q, &self.names.read().unwrap(), self.mesh, self.dns_ip)
            else {
                continue;
            };
            if self.vnet_hdr {
                let mut buf = vec![0u8; TUN_OFFSET];
                buf.extend_from_slice(&reply);
                self.tun_send(&buf).await;
            } else {
                self.tun_send(&reply).await;
            }
        }
        Ok(())
    }

    pub fn subscribe_helper_role(&self) -> watch::Receiver<bool> {
        self.helper_role.subscribe()
    }

    pub fn set_helper_code(&self, code: Option<String>) {
        self.helper_code
            .send_if_modified(|c| std::mem::replace(c, code.clone()) != code);
    }

    pub fn subscribe_helper_code(&self) -> watch::Receiver<Option<String>> {
        self.helper_code.subscribe()
    }

    pub fn self_dns_name(&self) -> String {
        self.self_dns_name.lock().unwrap().clone()
    }

    async fn tun_send(&self, buf: &[u8]) {
        Stats::add(&self.stats.tun_writes, 1);
        if let Err(e) = self.tun.send(buf).await {
            tracing::debug!("TUN write: {e}");
        }
    }

    /// Drives WireGuard timers (retries, keepalives, rekeying) and fast
    /// handshake re-sends while a path is being punched.
    pub async fn timer_loop(self: Arc<Self>) -> Result<()> {
        let mut tick = tokio::time::interval(PUNCH_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut out = vec![0u8; MAX_PACKET];
        let mut last_stats = Instant::now();
        let mut last_memory_check = Instant::now();
        loop {
            tick.tick().await;
            if let Some(limit) = self.memory_limit_mb
                && last_memory_check.elapsed() >= MEMORY_CHECK
            {
                last_memory_check = Instant::now();
                if crate::memory::current().is_some_and(|now| now > u64::from(limit) << 20) {
                    crate::memory::trim();
                }
            }
            if last_stats.elapsed() >= Duration::from_secs(10) {
                last_stats = Instant::now();
                self.filters.expire();
                if let Some(line) = self.stats.take_line() {
                    tracing::debug!("batching: {line}");
                    tracing::debug!(
                        "stages: {}",
                        self.stats.take_stages(Duration::from_secs(10))
                    );
                } else {
                    self.stats.take_stages(Duration::from_secs(10));
                }
            }
            let peers: Vec<Arc<Peer>> = self
                .peers
                .read()
                .unwrap()
                .by_key
                .values()
                .cloned()
                .collect();
            let server = self.control_connected.load(Ordering::Relaxed);
            for p in peers {
                let (result, established, tx, rx) = {
                    let mut tunn = p.tunn();
                    let r = match tunn.update_timers(&mut out) {
                        TunnResult::WriteToNetwork(b) => Some(b.len()),
                        TunnResult::Err(WireGuardError::ConnectionExpired) => None,
                        TunnResult::Err(e) => {
                            tracing::trace!("timers: {e:?}");
                            None
                        }
                        _ => None,
                    };
                    let (_, tx, rx, _, _) = tunn.stats();
                    (
                        r,
                        tunn.time_since_last_handshake().is_some(),
                        tx as u64,
                        rx as u64,
                    )
                };
                if established && !p.plain {
                    let due = {
                        let mut info = p.info.lock().unwrap();
                        let ip = info.ip;
                        info.ping.due(tx + rx, Instant::now()).map(|n| (ip, n))
                    };
                    if let Some((ip, nonce)) = due {
                        self.send_ping(&p, crate::ping::Msg::Request(nonce), ip);
                    }
                }
                if established && p.check_liveness(tx, rx) != Liveness::Fine {
                    // Proof of life for a sender, or the first relayed packet after
                    // a direct path was lost. `out` may hold a handshake.
                    let mut out = [0u8; 256];
                    let n = p.tunn().encapsulate(&[], &mut out).len_if_network();
                    if let Some(n) = n {
                        self.send_to_peer(&p, &out[..n]);
                    }
                }
                if let Some(n) = result {
                    self.send_to_peer(&p, &out[..n]);
                } else if !established {
                    self.resend_init(&p);
                } else if let Some(probe) = p.probe_due(server) {
                    let n = {
                        let mut tunn = p.tunn();
                        match probe {
                            Probe::Keepalive => tunn.encapsulate(&[], &mut out),
                            _ => tunn.format_handshake_initiation(&mut out, true),
                        }
                        .len_if_network()
                    };
                    let Some(n) = n else { continue };
                    if !matches!(probe, Probe::Keepalive) {
                        let init = Some((out[..n].to_vec(), Instant::now()));
                        p.info.lock().unwrap().last_init = init;
                    }
                    if let Probe::Renewal = probe {
                        self.send_relayed(&p, &out[..n]);
                        continue;
                    }
                    for dst in p.candidates() {
                        self.send_now(&out[..n], dst);
                    }
                } else if let Some((init, dst)) = p.proof_again(server) {
                    self.send_now(&init, dst);
                }
            }
            self.keep_relaying_devices(&mut out);
        }
    }

    /// After sleep or a move to another network: finds the public address
    /// again, checks the control connection, and greets the peers from the
    /// new address, which is how they learn it
    pub async fn watch_network(self: Arc<Self>) -> Result<()> {
        use std::time::SystemTime;
        let addrs = || local_endpoints(self.listen_port, self.dual_stack, self.mesh);
        let mut watch = crate::roam::Watch::new(SystemTime::now(), addrs());
        let mut tick = tokio::time::interval(crate::roam::LOOK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Since when peers must have been heard, and tries left
        let mut greet: Option<(Instant, u32)> = None;
        loop {
            tick.tick().await;
            if let Some(change) = watch.look(SystemTime::now(), addrs()) {
                tracing::info!(
                    slept = change.slept,
                    address_gone = change.lost,
                    "the network may have changed; checking connections"
                );
                #[cfg(target_os = "macos")]
                if tokio::task::spawn_blocking(crate::exit::follow_uplink)
                    .await
                    .unwrap_or(false)
                {
                    self.refresh_bypass();
                    self.control_reset.notify_one();
                }
                if change.lost {
                    *self.stun_public.lock().unwrap() = Default::default();
                }
                self.publish_endpoints();
                self.stun_now.notify_one();
                self.control_check.notify_one();
                crate::roam::announce();
                greet = Some((Instant::now(), GREET_TRIES));
            }
            if let Some((since, left)) = greet {
                // UDP gets the first try to itself, or a faster relay would
                // answer and prove nothing about it
                self.greet_peers(since, left < GREET_TRIES);
                greet = (left > 1).then_some((since, left - 1));
            }
        }
    }

    /// A connection from `addr` is dead: this device has other addresses now
    pub fn lost_address(&self, addr: IpAddr) -> bool {
        let Ok(now) = if_addrs::get_if_addrs() else {
            return false;
        };
        !now.iter().any(|i| i.ip() == addr)
            && !local_endpoints(0, self.dual_stack, self.mesh).is_empty()
    }

    /// Sends every connected peer not heard since `since` a handshake, by all
    /// ways. Its answer proves the way it took, and gives a new session where
    /// the peer let the old one expire while this device slept.
    fn greet_peers(&self, since: Instant, relay: bool) {
        let peers: Vec<Arc<Peer>> = self
            .peers
            .read()
            .unwrap()
            .by_key
            .values()
            .cloned()
            .collect();
        let mut out = [0u8; 256];
        for p in peers {
            let candidates = {
                let mut info = p.info.lock().unwrap();
                let direct = info.direct_ok().is_some();
                let heard = info.last_rx.is_some_and(|t| t >= since)
                    || (!direct && info.relay_rx.is_some_and(|t| t >= since));
                if heard || !info.online {
                    continue;
                }
                if direct && relay && !p.plain {
                    // Greeted there already, without an answer. A plain
                    // WireGuard app has no other path.
                    info.distrust();
                }
                direct || info.needs_proof
            };
            let n = {
                let mut tunn = p.tunn();
                if tunn.time_since_last_handshake().is_none() {
                    continue; // The timers are connecting it already
                }
                tunn.format_handshake_initiation(&mut out, true)
                    .len_if_network()
            };
            let Some(n) = n else { continue };
            self.send_to_peer(&p, &out[..n]);
            if candidates {
                // The way that worked may be gone with the old network
                for dst in p.candidates() {
                    self.send_now(&out[..n], dst);
                }
            }
        }
    }

    /// While some peer is relayed, keeps (or makes) a direct path to each
    /// device that relays for others, since the packets it passes on are not
    /// its own and keep nothing fresh
    fn keep_relaying_devices(&self, out: &mut [u8]) {
        let peers: Vec<Arc<Peer>> = self
            .peers
            .read()
            .unwrap()
            .by_key
            .values()
            .cloned()
            .collect();
        if !peers.iter().any(|p| p.info.lock().unwrap().wants_relay()) {
            return;
        }
        // The server relays these: a keepalive through each relaying device
        // finds out whether one of them can, without waiting for a handshake
        for p in &peers {
            {
                let mut info = p.info.lock().unwrap();
                if !info.uses_relay()
                    || info.via_fresh().is_some()
                    || info.via_probe.is_some_and(|t| t.elapsed() < VIA_PROBE)
                {
                    continue;
                }
                info.via_probe = Some(Instant::now());
            }
            let n = {
                let mut tunn = p.tunn();
                if tunn.current_send_session().is_none() {
                    continue;
                }
                tunn.encapsulate(&[], out).len_if_network()
            };
            if let Some(n) = n {
                for addr in self.relaying_devices(p) {
                    self.send_via(addr, &p.key, &out[..n]);
                }
            }
        }
        for p in &peers {
            {
                let mut info = p.info.lock().unwrap();
                if !info.relay
                    || !info.online
                    || info.via_kept.is_some_and(|t| t.elapsed() < VIA_KEEP)
                {
                    continue;
                }
                info.via_kept = Some(Instant::now());
            }
            // A keepalive, or a handshake when there is no session
            let n = p.tunn().encapsulate(&[], out).len_if_network();
            if let Some(n) = n {
                self.send_to_peer(p, &out[..n]);
            }
        }
    }

    pub fn set_control_problem(&self, problem: Option<retail_proto::api::ConnectionProblem>) {
        let mut p = self.control_problem.lock().unwrap();
        let since = p.as_ref().map_or_else(Instant::now, |(_, at)| *at);
        *p = problem.map(|x| (x, since));
    }

    /// Once tries have failed for a few seconds: a way that fails while
    /// another is about to work says nothing to the user
    pub fn control_problem(&self) -> Option<retail_proto::api::ConnectionProblem> {
        let p = self.control_problem.lock().unwrap();
        p.as_ref()
            .filter(|(_, at)| at.elapsed() >= Duration::from_secs(3))
            .map(|(x, _)| x.clone())
    }

    pub fn set_control_via(&self, via: Option<String>) {
        *self.control_via.lock().unwrap() = via;
    }

    pub fn control_via(&self) -> Option<String> {
        self.control_via.lock().unwrap().clone()
    }

    pub fn set_control_addr(&self, addr: SocketAddr) {
        let addr = canonical(addr);
        let changed = self.control_addr.lock().unwrap().replace(addr) != Some(addr);
        if changed {
            self.stun_now.notify_one();
        }
    }

    /// Asks STUN servers for our public address from the tunnel's own socket
    pub async fn discovery_loop(self: Arc<Self>, default_stun: String) -> Result<()> {
        let mut tick = tokio::time::interval(DISCOVERY_RETRY);
        let mut last_round: Option<Instant> = None;
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                () = self.stun_now.notified() => last_round = None,
            }
            let answered = self.stun_public.lock().unwrap().iter().any(Option::is_some);
            if answered && last_round.is_some_and(|t| t.elapsed() < DISCOVERY_INTERVAL) {
                continue;
            }
            last_round = Some(Instant::now());
            self.stun_pending
                .lock()
                .unwrap()
                .retain(|_, t| t.elapsed() < Duration::from_secs(10));

            let mut servers = self.stun_servers.lock().unwrap().clone();
            if servers.is_empty() {
                let control = *self.control_addr.lock().unwrap();
                servers.push(match control {
                    Some(addr) => {
                        SocketAddr::new(addr.ip(), retail_proto::DEFAULT_STUN_PORT).to_string()
                    }
                    None => default_stun.clone(),
                });
            }
            for server in servers {
                match tokio::net::lookup_host(server.as_str()).await {
                    Ok(addrs) => {
                        // The public IPv4 and IPv6 endpoints are separate candidates
                        let addrs: Vec<SocketAddr> = addrs.map(canonical).collect();
                        let v4 = addrs
                            .iter()
                            .find(|a| matches!(a.ip(), IpAddr::V4(ip) if !self.mesh.contains(ip)));
                        let v6 = addrs
                            .iter()
                            .find(|a| a.is_ipv6())
                            .filter(|_| self.dual_stack);
                        let nat64 = crate::happy::nat64_cached()
                            .filter(|_| self.dual_stack && v6.is_none())
                            .and_then(|p| crate::happy::synthesize(p, *v4?));
                        for addr in v4.into_iter().chain(v6).chain(nat64.as_ref()) {
                            let mut tx = [0u8; 12];
                            rand::rngs::OsRng.fill_bytes(&mut tx);
                            self.stun_pending.lock().unwrap().insert(tx, Instant::now());
                            self.send_now(&stun::binding_request(&tx), *addr);
                        }
                    }
                    Err(e) => tracing::debug!(%server, "resolving STUN server: {e}"),
                }
            }
            self.publish_endpoints();
        }
    }

    fn handle_stun(&self, pkt: &[u8]) {
        let Some((tx, addr)) = stun::parse_binding_response(pkt) else {
            return;
        };
        if self.stun_pending.lock().unwrap().remove(&tx).is_none() {
            return;
        }
        let addr = canonical(addr);
        // A STUN server on this very device (hosting) answers with loopback
        if !usable_ip(addr.ip(), self.mesh) {
            return;
        }
        let family = usize::from(addr.is_ipv6());
        let mut public = self.stun_public.lock().unwrap();
        if let Some((cur, at)) = public[family]
            && at.elapsed() < DISCOVERY_INTERVAL * 2
            && stun_rank(addr, self.mesh) < stun_rank(cur, self.mesh)
        {
            return;
        }
        if public[family].is_none_or(|(cur, _)| cur != addr) {
            tracing::info!(%addr, "public endpoint discovered via STUN");
        }
        public[family] = Some((addr, Instant::now()));
        drop(public);
        self.publish_endpoints();
    }

    pub fn listen_port(&self) -> u16 {
        self.listen_port
    }

    /// Public endpoints known without STUN (the router's port mapping while
    /// hosting a network, or this device's own).
    pub fn set_extra_endpoints(&self, eps: Vec<SocketAddr>) {
        *self.extra_endpoints.lock().unwrap() = eps;
        self.publish_endpoints();
    }

    fn publish_endpoints(&self) {
        let mut eps = local_endpoints(self.listen_port, self.dual_stack, self.mesh);
        let extra = self.extra_endpoints.lock().unwrap().clone();
        for public in self
            .stun_public
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .map(|(addr, _)| addr)
            .chain(extra.iter())
            .rev()
        {
            if usable_ip(public.ip(), self.mesh) && !eps.contains(public) {
                eps.insert(0, *public);
            }
        }
        self.endpoints.send_if_modified(|cur| {
            if *cur != eps {
                *cur = eps;
                true
            } else {
                false
            }
        });
    }

    pub fn peer_status(&self) -> Vec<PeerStatus> {
        let peers: Vec<Arc<Peer>> = self
            .peers
            .read()
            .unwrap()
            .by_key
            .values()
            .cloned()
            .collect();
        let here_public = self.stun_public.lock().unwrap().iter().any(Option::is_some)
            || !self.extra_endpoints.lock().unwrap().is_empty();
        // Names first, so no other lock is taken while a peer's is held
        let names: HashMap<Key, String> = peers
            .iter()
            .map(|p| (p.key, p.info.lock().unwrap().hostname.clone()))
            .collect();
        let mut out: Vec<PeerStatus> = peers
            .iter()
            .map(|p| {
                let (handshake, tx, rx, _, _) = p.tunn().stats();
                let info = p.info.lock().unwrap();
                // The server cannot pass anything on to a device that is
                // offline; only another device still might
                let relayed = info.uses_relay() && (info.online || info.via_fresh().is_some());
                // Switched off: its last minute says nothing about now
                let (rtt_ms, rtt_history) = if info.online || relayed || info.direct_ok().is_some()
                {
                    info.ping.snapshot()
                } else {
                    (None, Vec::new())
                };
                let path = match (info.direct_ok(), relayed) {
                    (Some(ep), _) => Some(format!("direct {ep}")),
                    (None, true) => Some("relay".to_string()),
                    (None, false) => None,
                };
                let relay_via = match (info.direct_ok(), relayed, info.via_fresh()) {
                    (None, true, Some((key, _))) if key != p.key => names.get(&key).cloned(),
                    _ => None,
                };
                PeerStatus {
                    relay_via,
                    dns_name: info.dns_name.clone(),
                    restricted: p.filter.restricted(),
                    hostname: info.hostname.clone(),
                    ip: info.ip,
                    node_key: p.key,
                    online: info.online,
                    endpoint: info.direct_ok(),
                    path,
                    path_reason: Some(info.path_reason(here_public, self.mesh)),
                    candidates: info.candidates.clone(),
                    last_handshake_secs: handshake.map(|d| d.as_secs()),
                    exit_node: info.exit_node,
                    tx_bytes: tx as u64,
                    rx_bytes: rx as u64,
                    total_tx_bytes: None,
                    total_rx_bytes: None,
                    routes: p.routes().to_vec(),
                    rtt_ms,
                    rtt_history,
                    can_wake: !info.lan.is_empty(),
                    wireguard: p.plain,
                    refuses_files: info.refuses_files,
                    own: info.own,
                    takes_ssh: info.takes_ssh && !p.plain,
                    held: p.held(),
                }
            })
            .collect();
        let behind: Vec<Arc<Behind>> = self
            .peers
            .read()
            .unwrap()
            .behind
            .values()
            .cloned()
            .collect();
        out.extend(behind.iter().map(|b| PeerStatus {
            relay_via: b.online.then(|| names.get(&b.hub.key).cloned()).flatten(),
            dns_name: b.dns_name.clone(),
            restricted: b.filter.restricted(),
            hostname: b.hostname.clone(),
            ip: b.ip,
            node_key: b.key,
            online: b.online,
            endpoint: None,
            path: b.online.then(|| "relay".to_string()),
            path_reason: None,
            candidates: Vec::new(),
            last_handshake_secs: None,
            exit_node: false,
            tx_bytes: 0,
            rx_bytes: 0,
            total_tx_bytes: None,
            total_rx_bytes: None,
            routes: Vec::new(),
            rtt_ms: None,
            rtt_history: Vec::new(),
            can_wake: false,
            wireguard: true,
            refuses_files: true,
            own: false,
            takes_ssh: false,
            held: b.held,
        }));
        out.sort_by_key(|p| p.ip);
        out
    }
}

/// Names from the server end up in terminals (`retail status`) and the tray.
/// The server cleans the names it hands out, but this device does not depend
/// on that: control characters (terminal escape sequences) are dropped and
/// the length is bounded.
fn display_safe(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).take(253).collect()
}

/// Subnet routes as the system should see them
#[derive(Clone, Default, PartialEq, Debug)]
pub struct RouteState {
    /// Networks this device routes for the others (forwarding)
    pub own: Vec<Ipv4Net>,
    /// Networks reached through peers (routes into the tunnel)
    pub accepted: Vec<Ipv4Net>,
}

type StageTask = std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>;

/// A part of the data plane, for a thread of its own
pub struct Stage {
    pub name: &'static str,
    pub task: StageTask,
    /// What tells it of packets, if that is not the main runtime
    reactor: Option<Reactor>,
}

impl Stage {
    /// To be called on its thread, for what to run the task on
    pub fn prepare(&mut self) -> std::io::Result<tokio::runtime::Runtime> {
        #[cfg(target_os = "macos")]
        come_first();
        match self.reactor.take().and_then(|mut own| own.0.take()) {
            Some(own) => Ok(own),
            None => tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build(),
        }
    }
}

/// Watches the device a stage reads from, on that stage's thread. Otherwise
/// the main runtime does, and then every burst of packets waits for one of its
/// two threads, which have ordinary priority and other work to do.
struct Reactor(Option<tokio::runtime::Runtime>);

impl Reactor {
    fn new() -> std::io::Result<Self> {
        let mut own = tokio::runtime::Builder::new_current_thread();
        own.enable_all().build().map(|own| Reactor(Some(own)))
    }

    /// What is opened while this is held is watched by it
    fn enter(&self) -> Option<tokio::runtime::EnterGuard<'_>> {
        self.0.as_ref().map(|own| own.enter())
    }
}

impl Drop for Reactor {
    fn drop(&mut self) {
        // One that no stage has taken ends on a thread of the main runtime,
        // where it may not wait
        if let Some(own) = self.0.take() {
            own.shutdown_background();
        }
    }
}

struct Reactors {
    tun: Reactor,
    udp: Reactor,
}

impl Reactors {
    /// Only where that was measured to help
    fn new() -> Result<Option<Self>> {
        if !cfg!(target_os = "macos") {
            return Ok(None);
        }
        let own = || Reactor::new().context("starting the data plane");
        Ok(Some(Reactors {
            tun: own()?,
            udp: own()?,
        }))
    }
}

/// Packets take little time, and wait for none: on a computer that is busy
/// compiling, a thread of ordinary priority got its turn up to 40 ms late.
/// This is above the programs of the user and below the system's own.
#[cfg(target_os = "macos")]
fn come_first() {
    const PRIORITY: libc::c_int = 55;
    // SAFETY: an all-zero value is valid, and it is about this thread
    let e = unsafe {
        let mut p: libc::sched_param = std::mem::zeroed();
        p.sched_priority = PRIORITY;
        libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_RR, &p)
    };
    if e != 0 {
        tracing::debug!("raising a stage's priority: error {e}");
    }
}

/// A utun device hands over one packet and then waits until it was read before
/// it fetches the next, so there never is a second one to take along. This
/// many may wait instead, which is as many as one send takes.
#[cfg(target_os = "macos")]
fn let_packets_wait(tun: &Tun) {
    use std::os::fd::AsRawFd;
    // net/if_utun.h: "the number of packets that can be waiting to be read
    // from the control socket at a time"
    const UTUN_OPT_MAX_PENDING_PACKETS: libc::c_int = 16;
    let n = crate::apple_udp::BATCH as u32;
    // SAFETY: a plain option of an open socket, as large as said
    let e = unsafe {
        libc::setsockopt(
            tun.as_raw_fd(),
            libc::SYSPROTO_CONTROL,
            UTUN_OPT_MAX_PENDING_PACKETS,
            (&raw const n).cast(),
            size_of_val(&n) as libc::socklen_t,
        )
    };
    if e != 0 {
        let e = std::io::Error::last_os_error();
        tracing::debug!("letting packets wait in the TUN device: {e}");
    }
}

type Ends<T> = (mpsc::Sender<T>, mpsc::Receiver<T>);

/// A bounded "full" channel plus a "free" channel pre-filled with `depth` buffers
fn pipeline<T>(depth: usize, make: impl Fn() -> T) -> (Ends<T>, Ends<T>) {
    let full = mpsc::channel(depth);
    let free = mpsc::channel(depth);
    for _ in 0..depth {
        free.0
            .try_send(make())
            .expect("free list has room for every buffer");
    }
    (full, free)
}

/// One TUN read on its way through encrypt to udp-send
struct TxJob {
    bufs: Vec<Vec<u8>>,
    sizes: Vec<usize>,
    n: usize,
    /// Set by tun-read: packets grouped per peer, with reserved counters
    runs: Vec<TxRun>,
    /// Set by encrypt: the datagrams, back to back, and how to send them
    out: Vec<u8>,
    sends: Vec<TxSend>,
}

impl TxJob {
    fn new() -> Self {
        TxJob {
            bufs: (0..TUN_BATCH).map(|_| vec![0u8; PKT_BUF]).collect(),
            sizes: vec![0; TUN_BATCH],
            n: 0,
            runs: Vec::with_capacity(4),
            out: Vec::with_capacity(TUN_BATCH * (TUN_MTU as usize + crate::crypto::OVERHEAD)),
            sends: Vec::with_capacity(8),
        }
    }
}

/// Consecutive packets of a TUN read for one peer
struct TxRun {
    range: std::ops::Range<usize>,
    peer: Arc<Peer>,
    /// The session and the first of `range.len()` reserved send counters,
    /// `None` until a handshake has completed.
    session: Option<(Arc<boringtun::noise::Session>, u64)>,
}

#[derive(Clone, Copy)]
enum Dest {
    /// One GSO send
    Udp(SocketAddr),
    /// One relay frame
    Relay,
    /// One datagram per segment, through another device
    Via(SocketAddr),
    /// A single datagram along every route worth trying (`Engine::send_to_peer`)
    Search,
}

/// `count` datagrams of `seg` bytes (the last may be shorter) at
/// `out[start..start + total]`.
struct TxSend {
    peer: Arc<Peer>,
    dst: Dest,
    start: usize,
    seg: usize,
    count: usize,
    total: usize,
    /// Part of a stream: marked, where the system takes marks
    first: bool,
}

/// One received GRO train (datagrams of `stride` bytes from `src`), with the
/// buffer it was received into.
struct Train {
    buf: Vec<u8>,
    len: usize,
    stride: usize,
    src: SocketAddr,
}

struct RxBatch {
    bufs: Vec<Vec<u8>>,
    len: usize,
}

/// Buffers for relayed packets, kept by the control connection
pub struct RelayRx {
    batch: RxBatch,
    gro: crate::gro::Coalescer,
}

impl RelayRx {
    pub fn new() -> Self {
        RelayRx {
            batch: RxBatch::new(),
            gro: crate::gro::Coalescer::new(),
        }
    }
}

impl RxBatch {
    fn new() -> Self {
        RxBatch {
            bufs: (0..RX_BATCH).map(|_| vec![0u8; PKT_BUF]).collect(),
            len: 0,
        }
    }
}

/// The network card's queue has no room (macOS and Windows; Linux waits itself)
fn queue_full(e: &std::io::Error) -> bool {
    #[cfg(unix)]
    const NO_BUFFERS: i32 = libc::ENOBUFS;
    #[cfg(windows)]
    const NO_BUFFERS: i32 = windows_sys::Win32::Networking::WinSock::WSAENOBUFS;
    e.raw_os_error() == Some(NO_BUFFERS)
}

/// Splits datagram lengths into GSO groups: runs of equal-sized datagrams
/// where only the last may be shorter, at most `max_segments` and `max_bytes`
/// per group. Returns (first index, count) pairs.
fn gso_groups(lens: &[usize], max_segments: usize, max_bytes: usize) -> Vec<(usize, usize)> {
    let mut groups = Vec::new();
    let mut i = 0;
    while i < lens.len() {
        let seg = lens[i];
        let (mut count, mut bytes) = (1, seg);
        while i + count < lens.len() && count < max_segments.max(1) {
            let next = lens[i + count];
            if next > seg || bytes + next > max_bytes {
                break;
            }
            count += 1;
            bytes += next;
            if next < seg {
                break; // A short datagram ends the group
            }
        }
        groups.push((i, count));
        i += count;
    }
    groups
}

/// Splits `0..n` where the answer changes
fn alike(n: usize, is: impl Fn(usize) -> bool) -> Vec<(std::ops::Range<usize>, bool)> {
    let mut parts: Vec<(std::ops::Range<usize>, bool)> = Vec::with_capacity(1);
    for i in 0..n {
        let now = is(i);
        match parts.last_mut() {
            Some((part, last)) if *last == now => part.end = i + 1,
            _ => parts.push((i..i + 1, now)),
        }
    }
    parts
}

/// Crypto workers per direction, from `RETAIL_CRYPTO_THREADS` or the default
/// for this platform (`batched`: TUN offload and UDP GRO are both active).
fn crypto_workers(batched: bool) -> usize {
    std::env::var("RETAIL_CRYPTO_THREADS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or_else(|| {
            let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
            if batched && cores >= 4 {
                DEFAULT_CRYPTO_WORKERS
            } else {
                1
            }
        })
        .clamp(1, MAX_CRYPTO_WORKERS)
}

trait TunnResultExt {
    fn len_if_network(self) -> Option<usize>;
}

impl TunnResultExt for TunnResult<'_> {
    fn len_if_network(self) -> Option<usize> {
        match self {
            TunnResult::WriteToNetwork(b) => Some(b.len()),
            _ => None,
        }
    }
}

/// Raises the socket buffers so bursts are queued rather than dropped. As root
/// on Linux the `*FORCE` variants bypass `net.core.{r,w}mem_max`.
fn set_socket_buffers(udp: &UdpSocket) {
    let sock = socket2::SockRef::from(udp);
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let fd = udp.as_raw_fd();
        let size = SOCKET_BUFFER as libc::c_int;
        for opt in [libc::SO_RCVBUFFORCE, libc::SO_SNDBUFFORCE] {
            // SAFETY: valid fd and a correctly sized c_int option value
            unsafe {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    opt,
                    (&size as *const libc::c_int).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                );
            }
        }
    }
    if sock.recv_buffer_size().unwrap_or(0) < SOCKET_BUFFER {
        let _ = sock.set_recv_buffer_size(SOCKET_BUFFER);
    }
    if sock.send_buffer_size().unwrap_or(0) < SOCKET_BUFFER {
        let _ = sock.set_send_buffer_size(SOCKET_BUFFER);
    }
    tracing::debug!(
        rcvbuf = sock.recv_buffer_size().unwrap_or(0),
        sndbuf = sock.send_buffer_size().unwrap_or(0),
        "UDP socket buffers"
    );
}

/// An address worth offering to peers: not loopback, link-local, multicast
/// or unspecified, and not inside the mesh itself.
fn usable_ip(ip: IpAddr, mesh: Ipv4Net) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && !mesh.contains(ip)
        }
        // fe80::/10 needs a scope id and only works on one link
        IpAddr::V6(ip) => {
            !ip.is_loopback()
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && (ip.segments()[0] & 0xffc0) != 0xfe80
                && !is_tailscale_v6(ip)
        }
    }
}

/// Reachable from other networks: not private, shared (CGNAT), link-local or ULA
fn public_ip(ip: IpAddr, mesh: Ipv4Net) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            usable_ip(IpAddr::V4(ip), mesh) && !ip.is_private() && !mesh::DEFAULT_CIDR.contains(ip)
        }
        IpAddr::V6(ip) => usable_ip(IpAddr::V6(ip), mesh) && (ip.segments()[0] & 0xfe00) != 0xfc00,
    }
}

/// How much a STUN server's answer tells. A server on this network sees this
/// device's own address, or the router's when reached by its public address;
/// such answers must not take turns with a real public one.
fn stun_rank(addr: SocketAddr, mesh: Ipv4Net) -> u8 {
    match addr.ip() {
        ip if public_ip(ip, mesh) => 2,
        IpAddr::V4(ip) if crate::host::is_own(ip) => 0,
        _ => 1,
    }
}

/// Tailscale's IPv6 range (its IPv4 one is the default mesh's): only its own
/// members reach these, through a tunnel around ours
pub(crate) fn is_tailscale_v6(ip: std::net::Ipv6Addr) -> bool {
    ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0]
}

/// Whether an IP packet read from the TUN device is one of the tunnel's own
/// datagrams (WireGuard, STUN, probes): UDP from this device's mesh address
/// and the tunnel socket's port, which no other program can hold
fn own_tunnel_datagram(p: &[u8], self_ip: Ipv4Addr, port: u16) -> bool {
    if p.len() < 28 || p[0] >> 4 != 4 || p[9] != 17 || p[12..16] != self_ip.octets() {
        return false;
    }
    // Later fragments carry no ports
    if u16::from_be_bytes([p[6], p[7]]) & 0x1fff != 0 {
        return false;
    }
    let l4 = (p[0] & 0x0f) as usize * 4;
    l4 >= 20 && p.get(l4..l4 + 2) == Some(&port.to_be_bytes()[..])
}

/// IPv4 peers of a dual-stack socket show up as ::ffff:a.b.c.d
fn canonical(addr: SocketAddr) -> SocketAddr {
    SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

/// IPv6 with IPv4 mapped in where the system allows it, so both families race
/// as candidates, plain IPv4 otherwise.
fn bind_udp(port: u16) -> std::io::Result<(std::net::UdpSocket, bool)> {
    use socket2::{Domain, Protocol, Socket, Type};
    // macOS lets our dual-stack socket share a port an IPv4 socket already
    // holds, as Windows does; an IPv4 bind of our own finds the holder
    if cfg!(target_os = "macos") && port != 0 {
        drop(std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port))?);
    }
    let dual = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP)).and_then(|s| {
        s.set_only_v6(false)?;
        exclusive(&s)?;
        s.bind(&SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, port)).into())?;
        Ok(s)
    });
    let (sock, is_dual) = match dual {
        Ok(s) => (s, true),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => return Err(e),
        Err(e) => {
            tracing::info!("IPv6 unavailable ({e}); using IPv4 only");
            let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
            exclusive(&s)?;
            s.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())?;
            (s, false)
        }
    };
    if let Err(e) = crate::exit::bypass(socket2::SockRef::from(&sock), false) {
        tracing::debug!("marking the UDP socket: {e}");
    }
    sock.set_nonblocking(true)?;
    Ok((sock.into(), is_dual))
}

/// On Windows another program binding the same port with SO_REUSEADDR (Tailscale
/// on 41641) takes over its datagrams without an error: no STUN answer and no
/// peer reaches us, so everything goes through the relay. Exclusive use makes
/// whoever comes second fail instead.
#[cfg(windows)]
fn exclusive(s: &socket2::Socket) -> std::io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{SO_EXCLUSIVEADDRUSE, SOL_SOCKET, setsockopt};
    let on: i32 = 1;
    // SAFETY: a valid socket and an i32 option
    if unsafe {
        setsockopt(
            s.as_raw_socket() as usize,
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            (&raw const on).cast(),
            4,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn exclusive(_: &socket2::Socket) -> std::io::Result<()> {
    Ok(())
}

fn local_endpoints(port: u16, ipv6: bool, mesh: Ipv4Net) -> Vec<SocketAddr> {
    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    let tun = crate::happy::active_tun();
    let mut eps: Vec<SocketAddr> = ifaces
        .into_iter()
        .filter(|i| !tun.as_ref().is_some_and(|tun| tun.is_interface(i)))
        .map(|i| i.ip())
        .filter(|ip| {
            #[cfg(target_os = "macos")]
            if *ip == IpAddr::V6(crate::exit::MACOS_EXIT_IPV6_ADDR) {
                return false;
            }
            usable_ip(*ip, mesh) && (ip.is_ipv4() || ipv6)
        })
        .map(|ip| SocketAddr::new(ip, port))
        .collect();
    eps.sort();
    eps.dedup();
    eps
}

const MAX_HANDSHAKE_SOURCES: usize = 4096;
/// Token buckets by source, and when idle ones were last dropped
type HandshakeSources = (HashMap<std::net::IpAddr, (f32, Instant)>, Option<Instant>);

/// Per IPv4 address or IPv6 /64. Idle buckets are full again within a second,
/// so dropping them loses nothing; with the table still full, new sources
/// pass on the cookie alone.
fn charge_source(
    (sources, swept): &mut HandshakeSources,
    ip: std::net::IpAddr,
    now: Instant,
) -> bool {
    let key = match ip {
        std::net::IpAddr::V6(v6) => {
            std::net::IpAddr::V6((u128::from(v6) & !((1u128 << 64) - 1)).into())
        }
        v4 => v4,
    };
    if let Some(bucket) = sources.get_mut(&key) {
        return take_token(bucket, now);
    }
    if sources.len() >= MAX_HANDSHAKE_SOURCES
        && swept.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(1))
    {
        sources.retain(|_, (_, at)| now.duration_since(*at) < Duration::from_secs(1));
        *swept = Some(now);
    }
    if sources.len() >= MAX_HANDSHAKE_SOURCES {
        return true;
    }
    take_token(sources.entry(key).or_insert((HANDSHAKE_BURST, now)), now)
}

/// A token bucket of `HANDSHAKES_PER_SOURCE` with room for `HANDSHAKE_BURST`
fn take_token((tokens, at): &mut (f32, Instant), now: Instant) -> bool {
    *tokens = (*tokens + now.duration_since(*at).as_secs_f32() * HANDSHAKES_PER_SOURCE)
        .min(HANDSHAKE_BURST);
    *at = now;
    if *tokens < 1.0 {
        return false;
    }
    *tokens -= 1.0;
    true
}

#[cfg(all(test, target_os = "macos"))]
#[path = "engine_sim.rs"]
pub mod sim;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_source_gets_a_few_handshakes_at_once() {
        let t0 = Instant::now();
        let mut bucket = (HANDSHAKE_BURST, t0);
        assert_eq!(
            (0..100).filter(|_| take_token(&mut bucket, t0)).count(),
            HANDSHAKE_BURST as usize
        );
        assert!(take_token(&mut bucket, t0 + Duration::from_millis(60)));
        assert!(!take_token(&mut bucket, t0 + Duration::from_millis(60)));
    }

    #[test]
    fn handshake_sources_are_per_v6_prefix_and_bounded() {
        let t0 = Instant::now();
        let mut table = Default::default();
        let burst = HANDSHAKE_BURST as usize;
        let a: std::net::IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let b: std::net::IpAddr = "2001:db8:1:2:ffff::9".parse().unwrap();
        assert_eq!(
            (0..burst)
                .filter(|_| charge_source(&mut table, a, t0))
                .count(),
            burst
        );
        assert!(!charge_source(&mut table, b, t0));
        assert!(charge_source(
            &mut table,
            "2001:db8:1:3::1".parse().unwrap(),
            t0
        ));
        for i in 0..MAX_HANDSHAKE_SOURCES as u32 {
            charge_source(
                &mut table,
                std::net::Ipv4Addr::from(0x0a00_0000 + i).into(),
                t0,
            );
        }
        assert_eq!(table.0.len(), MAX_HANDSHAKE_SOURCES);
        assert!(!charge_source(&mut table, b, t0));
        let later = t0 + Duration::from_secs(2);
        assert!(charge_source(
            &mut table,
            "198.51.100.7".parse().unwrap(),
            later
        ));
        assert!(table.0.len() < 10);
    }

    /// Windows and macOS let an IPv4 socket (Tailscale's) and our dual-stack
    /// one share a port: neither may happen, and a port held first
    /// makes us move to another
    #[test]
    fn udp_port_is_ours_alone() {
        use socket2::{Domain, Protocol, Socket, Type};
        let v4 = |port: u16| {
            let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
            s.set_reuse_address(true).unwrap();
            s.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())
                .map(|()| s)
        };
        let (ours, _) = bind_udp(0).unwrap();
        let port = ours.local_addr().unwrap().port();
        assert!(v4(port).is_err());
        drop(ours);
        let theirs = v4(0).unwrap();
        let port = theirs.local_addr().unwrap().as_socket().unwrap().port();
        assert_eq!(
            bind_udp(port).unwrap_err().kind(),
            std::io::ErrorKind::AddrInUse
        );
    }

    #[test]
    fn own_datagrams_are_told_from_other_traffic() {
        let me = Ipv4Addr::new(100, 64, 0, 3);
        let packet = |src: Ipv4Addr, proto: u8, sport: u16, frag: u16| {
            let mut p = vec![0u8; 60];
            p[0] = 0x45;
            p[6..8].copy_from_slice(&frag.to_be_bytes());
            p[9] = proto;
            p[12..16].copy_from_slice(&src.octets());
            p[16..20].copy_from_slice(&[203, 0, 113, 9]);
            p[20..22].copy_from_slice(&sport.to_be_bytes());
            p[22..24].copy_from_slice(&41641u16.to_be_bytes());
            p
        };
        // WireGuard or STUN from our socket, sent into the tunnel by the system
        assert!(own_tunnel_datagram(&packet(me, 17, 57633, 0), me, 57633));
        // Another program's UDP, TCP from the same port number, a forwarded
        // peer's packet, a later fragment, a runt
        assert!(!own_tunnel_datagram(&packet(me, 17, 50000, 0), me, 57633));
        assert!(!own_tunnel_datagram(&packet(me, 6, 57633, 0), me, 57633));
        let other = Ipv4Addr::new(100, 64, 0, 9);
        assert!(!own_tunnel_datagram(
            &packet(other, 17, 57633, 0),
            me,
            57633
        ));
        assert!(!own_tunnel_datagram(&packet(me, 17, 57633, 185), me, 57633));
        assert!(!own_tunnel_datagram(
            &packet(me, 17, 57633, 0)[..24],
            me,
            57633
        ));
    }

    #[test]
    fn address_helpers() {
        let mapped: SocketAddr = "[::ffff:198.51.100.2]:41641".parse().unwrap();
        assert_eq!(canonical(mapped), "198.51.100.2:41641".parse().unwrap());
        let mesh = "10.23.42.0/24".parse().unwrap();
        assert!(usable_ip("2001:db8::10".parse().unwrap(), mesh));
        assert!(usable_ip("fd00::1".parse().unwrap(), mesh));
        assert!(!usable_ip(
            "fd7a:115c:a1e0::3635:c97f".parse().unwrap(),
            mesh
        ));
        let rank = |a: &str| stun_rank(a.parse().unwrap(), mesh);
        assert!(rank("198.51.100.2:9") > rank("192.168.77.1:9"));
        assert!(
            rank("192.168.77.1:9") > rank("127.0.0.1:9"),
            "our own address"
        );
        assert!(!usable_ip("fe80::1".parse().unwrap(), mesh));
        assert!(!usable_ip("::1".parse().unwrap(), mesh));
        assert!(
            !usable_ip("10.23.42.3".parse().unwrap(), mesh),
            "mesh addresses are not candidates"
        );
        assert!(usable_ip("192.168.1.10".parse().unwrap(), mesh));
        let shared = "100.64.0.3".parse().unwrap();
        assert!(usable_ip(shared, mesh));
        assert!(!public_ip(shared, mesh));
    }

    #[test]
    fn gso_grouping() {
        // A short tail closes the group
        assert_eq!(
            gso_groups(&[100, 100, 100, 60, 100], 64, 64000),
            vec![(0, 4), (4, 1)]
        );
        assert_eq!(gso_groups(&[10; 5], 2, 64000), vec![(0, 2), (2, 2), (4, 1)]);
        assert_eq!(gso_groups(&[100; 4], 64, 250), vec![(0, 2), (2, 2)]);
        // A larger datagram starts a new group
        assert_eq!(gso_groups(&[60, 100], 64, 64000), vec![(0, 1), (1, 1)]);
        assert!(gso_groups(&[], 64, 64000).is_empty());
    }

    #[test]
    fn memory_limit_picks_the_fastest_plan_that_fits() {
        let gro_slot = 64 * 1024;
        let base = 6 << 20;
        let sizes: Vec<u64> = PLANS.iter().map(|p| p.bytes(gro_slot)).collect();
        assert!(sizes.windows(2).all(|w| w[0] > w[1]), "{sizes:?}");
        let roomy = buffer_plan(Some(64), true, gro_slot, base);
        let tight = buffer_plan(Some(9), true, gro_slot, base);
        assert!(tight.bytes(gro_slot) < roomy.bytes(gro_slot));
        assert!(base + MEMORY_OVERHEAD + tight.bytes(gro_slot) <= 9 << 20);
        // An impossible limit still yields the smallest working plan
        assert_eq!(
            buffer_plan(Some(1), true, gro_slot, base),
            PLANS[PLANS.len() - 1]
        );
    }

    #[test]
    fn handshake_init_detection() {
        let mut p = vec![0u8; 148];
        p[0] = 1;
        assert!(is_handshake_init(&p));
        p[0] = 4;
        assert!(!is_handshake_init(&p));
        assert!(!is_handshake_init(&[1, 0, 0, 0]));
    }
}
