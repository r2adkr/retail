//! What comes in from the mesh, on the receiving side.
//!
//! First by destination: this device takes packets for itself, for the
//! networks it routes (subnet routes), and for the internet while it is an
//! exit node, and nothing else, so a peer cannot use it to reach other
//! networks it happens to be connected to.
//!
//! Then access rules. The netmap says what this device takes from each peer
//! (`Accept`). For a restricted peer, packets that start something are let
//! in only to the allowed ports; replies to what this device sent first always
//! come in, tracked here per flow. Who sent first is noted while a peer has
//! full access, too: when that is taken away, what it had open ends. Routed
//! networks are reached only by peers with full access to the router, since
//! port rules name devices, not the hosts behind them. The internet is
//! reached through an exit node by peers whose groups allow it, whatever the
//! port rules say.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use retail_proto::acl::{Accept, PortRule};
use retail_proto::route::Ipv4Net;

/// This device, as the destination check sees it
pub struct Here<'a> {
    pub ip: Ipv4Addr,
    pub mesh: Ipv4Net,
    /// Offers itself as an exit node
    pub exit: bool,
    /// Networks it routes for the others
    pub routes: &'a [Ipv4Net],
}

#[derive(PartialEq, Debug)]
enum Dest {
    Own,
    Subnet,
    Internet,
}

impl Here<'_> {
    fn classify(&self, dst: Ipv4Addr) -> Option<Dest> {
        if dst == self.ip {
            return Some(Dest::Own);
        }
        if self.mesh.contains(dst) {
            return None;
        }
        if self.routes.iter().any(|r| r.contains(dst)) {
            return Some(Dest::Subnet);
        }
        if dst.is_multicast() || dst.is_broadcast() {
            return Some(Dest::Own);
        }
        // Loopback is reachable only from this device itself, never through the tunnel
        if dst.is_loopback() || dst.is_unspecified() || dst.octets()[0] == 0 {
            return None;
        }
        // Its LAN or public address is this device too
        let own = crate::host::is_own(dst);
        if self.exit && is_internet(dst) && !own {
            return Some(Dest::Internet);
        }
        own.then_some(Dest::Own)
    }

    /// For the internet or a network this device routes: what forwarding is for
    pub fn forwarded(&self, dst: Ipv4Addr) -> bool {
        matches!(self.classify(dst), Some(Dest::Subnet | Dest::Internet))
            // Whatever a route says: never what only a machine or its link
            // answers, which our own sockets would reach
            && Ipv4Net::new(dst, 32).is_some_and(|n| n.check_route_for(self.mesh).is_ok())
    }
}

/// A flow is forgotten after this long without packets either way
const FLOW_IDLE: Duration = Duration::from_secs(600);
/// An open TCP connection may well say nothing for hours
const TCP_IDLE: Duration = Duration::from_secs(24 * 3600);
/// Bounds the table per peer
const MAX_FLOWS: usize = 16 * 1024;
/// Systems give the side that connects a port from here up
const CONNECTING: u16 = 32768;

const ICMP: u8 = 1;
const TCP: u8 = 6;
const UDP: u8 = 17;

const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const ACK: u8 = 0x10;

/// (protocol, peer's address and port, our port); ICMP echo uses its id for
/// both ports. Our address is not in it: what was sent to another one of this
/// device, or to all, is answered from the mesh address.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct FlowKey(u8, Ipv4Addr, u16, u16);

impl FlowKey {
    fn received(h: &Header) -> Self {
        FlowKey(h.proto, h.src, h.sport, h.dport)
    }

    fn sent(h: &Header) -> Self {
        FlowKey(h.proto, h.dst, h.dport, h.sport)
    }

    /// All of it but the protocol
    fn tag(&self) -> u64 {
        u64::from(u32::from(self.1)) << 32 | u64::from(self.2) << 16 | u64::from(self.3)
    }
}

/// Who started a flow
#[derive(Clone, Copy, PartialEq, Debug)]
enum By {
    Us,
    Peer,
}

struct Flow {
    by: By,
    /// The last packet either way
    at: Instant,
    state: State,
}

/// How far a TCP connection is
#[derive(PartialEq)]
enum State {
    /// Nobody has answered yet
    Opening,
    Open,
    Closing,
}

/// How long a flow of this protocol is kept without packets
fn idle(proto: u8) -> Duration {
    if proto == TCP { TCP_IDLE } else { FLOW_IDLE }
}

impl Flow {
    fn alive(&self, key: &FlowKey, now: Instant) -> bool {
        let open = self.state == State::Open;
        let idle = if open { idle(key.0) } else { FLOW_IDLE };
        now.saturating_duration_since(self.at) < idle
    }

    fn seen(&mut self, from: By, flags: u8, now: Instant) {
        self.at = now;
        if flags & (SYN | ACK) == SYN {
            (self.by, self.state) = (from, State::Opening);
        } else if from == By::Us && flags & SYN != 0 {
            // Who answers one that opens did not open it. Its own packet may
            // have come in pieces that do not say so.
            self.by = By::Peer;
        } else if flags & (FIN | RST) != 0 {
            self.state = State::Closing;
        } else if self.state == State::Opening && from != self.by {
            self.state = State::Open;
        }
    }
}

#[derive(Default)]
struct Flows {
    map: HashMap<FlowKey, Flow>,
    /// Protocol and port of the services here whose flows, started by the
    /// peer, are no longer in the table but may go on, and since when: what
    /// those services send is no flow of ours
    dropped: HashMap<(u8, u16), Instant>,
}

/// The filters between the devices whose packets come by here. They outlast a
/// peer's stay in the netmap, so that one that comes back with less access
/// than it had does not find its connections taken for ours. A connection
/// belongs to an address, which a device may come back to with a new key.
pub struct Filters {
    /// Flows from before are not known (the daemon restarted)
    since: Instant,
    /// By sender and receiver
    all: Mutex<HashMap<(Ipv4Addr, Ipv4Addr), Arc<Filter>>>,
}

impl Default for Filters {
    fn default() -> Self {
        Filters {
            since: now(),
            all: Mutex::default(),
        }
    }
}

impl Filters {
    pub fn get(&self, from: Ipv4Addr, to: Ipv4Addr) -> Arc<Filter> {
        let mut all = self.all.lock().unwrap();
        let filter = all.entry((from, to));
        filter
            .or_insert_with(|| Arc::new(Filter::new(self.since)))
            .clone()
    }

    /// Drops idle flows, and filters that nobody uses and that know of none
    pub fn expire(&self) {
        self.all.lock().unwrap().retain(|_, f| {
            f.expire();
            let flows = f.flows.lock().unwrap();
            Arc::strong_count(f) > 1 || !flows.map.is_empty() || !flows.dropped.is_empty()
        });
    }
}

#[cfg(not(test))]
fn now() -> Instant {
    Instant::now()
}

pub struct Filter {
    restricted: AtomicBool,
    /// This device is no exit node for the peer
    no_exit: AtomicBool,
    ports: RwLock<Vec<PortRule>>,
    /// Kept while the peer is not restricted, too: once it is, only what this
    /// device started goes on
    flows: Mutex<Flows>,
    /// The flow noted last in each direction, as most packets are of the
    /// same: ICMP, TCP and UDP
    last: [[AtomicU64; 3]; 2],
    /// Flows from before are not known
    since: Instant,
}

/// The parts of an IPv4 packet the filter looks at
struct Header {
    proto: u8,
    src: Ipv4Addr,
    dst: Ipv4Addr,
    sport: u16,
    dport: u16,
    /// ICMP type, for telling echo requests from replies and errors
    icmp_type: u8,
    tcp_flags: u8,
    /// A fragment after the first: no ports to look at
    later_fragment: bool,
}

fn parse(p: &[u8]) -> Option<Header> {
    if p.len() < 20 || p[0] >> 4 != 4 {
        return None;
    }
    let ihl = (p[0] & 0x0f) as usize * 4;
    let proto = p[9];
    let src = Ipv4Addr::new(p[12], p[13], p[14], p[15]);
    let dst = Ipv4Addr::new(p[16], p[17], p[18], p[19]);
    let frag_offset = u16::from_be_bytes([p[6], p[7]]) & 0x1fff;
    let mut h = Header {
        proto,
        src,
        dst,
        sport: 0,
        dport: 0,
        icmp_type: 0,
        tcp_flags: 0,
        later_fragment: frag_offset != 0,
    };
    if h.later_fragment {
        return Some(h);
    }
    let l4 = p.get(ihl..)?;
    match proto {
        TCP | UDP if l4.len() >= 4 => {
            h.sport = u16::from_be_bytes([l4[0], l4[1]]);
            h.dport = u16::from_be_bytes([l4[2], l4[3]]);
            if proto == TCP {
                h.tcp_flags = l4.get(13).copied().unwrap_or(0);
            }
        }
        ICMP if l4.len() >= 8 => {
            h.icmp_type = l4[0];
            let id = u16::from_be_bytes([l4[4], l4[5]]);
            (h.sport, h.dport) = (id, id);
        }
        TCP | UDP | ICMP => return None,
        _ => {}
    }
    Some(h)
}

impl Filter {
    fn new(since: Instant) -> Self {
        Filter {
            restricted: AtomicBool::new(false),
            no_exit: AtomicBool::new(false),
            ports: RwLock::default(),
            flows: Mutex::default(),
            last: Default::default(),
            since,
        }
    }

    pub fn set(&self, accept: &Accept) {
        match accept {
            Accept::All => self.restricted.store(false, Ordering::Relaxed),
            Accept::Ports { ports } => {
                *self.ports.write().unwrap() = ports.clone();
                self.restricted.store(true, Ordering::Relaxed);
            }
        }
    }

    pub fn set_exit(&self, allowed: bool) {
        self.no_exit.store(!allowed, Ordering::Relaxed);
    }

    pub fn restricted(&self) -> bool {
        self.restricted.load(Ordering::Relaxed)
    }

    /// Notes a packet we send to the peer, so its replies come in
    pub fn outbound(&self, p: &[u8]) {
        if let Some(h) = parse(p) {
            self.note(By::Us, &h);
        }
    }

    /// Remembers who started the flow of a packet that goes out or came in
    fn note(&self, from: By, h: &Header) {
        let marks = h.tcp_flags & (SYN | FIN | RST) != 0;
        let proto = match h.proto {
            _ if h.later_fragment => return,
            ICMP if h.icmp_type == 8 && from == By::Us => 0,
            // Our side of a connection says often enough that it is alive
            TCP if marks || from == By::Us => 1,
            UDP => 2,
            _ => return,
        };
        let key = match from {
            By::Us => FlowKey::sent(h),
            By::Peer => FlowKey::received(h),
        };
        let last = &self.last[from as usize][proto];
        if !marks && last.load(Ordering::Relaxed) == key.tag() {
            return;
        }
        let now = now();
        let mut flows = self.flows.lock().unwrap();
        // A TCP connection stays whose it is, however long it was quiet
        let known = (flows.map.get_mut(&key)).filter(|f| key.0 == TCP || f.alive(&key, now));
        if let Some(f) = known {
            f.seen(from, h.tcp_flags, now);
        } else {
            let mut f = Flow {
                by: match from {
                    By::Us => self.started(&key, &flows, now),
                    By::Peer => By::Peer,
                },
                at: now,
                state: State::Open,
            };
            f.seen(from, h.tcp_flags, now);
            if flows.map.len() >= MAX_FLOWS && !flows.map.contains_key(&key) {
                flows.make_room(now);
                // Those may be gone
                self.forget_last();
            }
            flows.map.insert(key, f);
        }
        last.store(key.tag(), Ordering::Relaxed);
    }

    /// Whose a flow is that is not in the table, when this device sends a
    /// packet of it that opens nothing. Every connection the peer opens is
    /// seen to open, so it is ours, except for what was dropped, and for a
    /// while what may be from before: in doubt that is the peer's, which
    /// makes a difference only where it has no access (any more).
    fn started(&self, key: &FlowKey, flows: &Flows, now: Instant) -> By {
        let &FlowKey(proto, _, theirs, ours) = key;
        if flows.dropped.contains_key(&(proto, ours)) {
            return By::Peer;
        }
        if proto == ICMP || now.saturating_duration_since(self.since) >= idle(proto) {
            return By::Us;
        }
        let may_be_theirs = if self.restricted() {
            let ports = self.ports.read().unwrap();
            ports.iter().any(|r| r.matches(proto, ours))
        } else {
            theirs >= CONNECTING
        };
        // Whoever connects over TCP has the higher port. A UDP flow is as
        // likely to have started just now.
        if may_be_theirs || proto == TCP && (ours < CONNECTING || ours <= theirs) {
            By::Peer
        } else {
            By::Us
        }
    }

    fn forget_last(&self) {
        for l in self.last.iter().flatten() {
            l.store(0, Ordering::Relaxed);
        }
    }

    /// Whether a packet from the peer may come in
    pub fn inbound(&self, p: &[u8], here: &Here) -> bool {
        if p.len() < 20 {
            return false;
        }
        let dst = Ipv4Addr::new(p[16], p[17], p[18], p[19]);
        // The usual case, quickly
        if dst == here.ip {
            return self.passes(p);
        }
        match here.classify(dst) {
            None => false,
            Some(Dest::Internet) => !self.no_exit.load(Ordering::Relaxed),
            // A network it routes may be the one it is in itself
            Some(Dest::Subnet) => {
                !self.restricted() && (!crate::host::is_own(dst) || self.passes(p))
            }
            Some(Dest::Own) => self.passes(p),
        }
    }

    /// The access rules alone. Also for a packet on its way to a device that
    /// has none itself (a plain WireGuard app).
    pub fn passes(&self, p: &[u8]) -> bool {
        if self.restricted() {
            return self.allowed(p);
        }
        if let Some(h) = parse(p) {
            self.note(By::Peer, &h);
        }
        true
    }

    /// Access rules for a restricted peer's packet to this device
    fn allowed(&self, p: &[u8]) -> bool {
        let Some(h) = parse(p) else { return false };
        if h.later_fragment {
            return false;
        }
        let port = if h.proto == ICMP { 0 } else { h.dport };
        // Echo requests are new traffic; echo replies and ICMP errors answer ours
        let new = h.proto != ICMP || h.icmp_type == 8;
        if new
            && self
                .ports
                .read()
                .unwrap()
                .iter()
                .any(|r| r.matches(h.proto, port))
        {
            self.note(By::Peer, &h);
            return true;
        }
        match h.proto {
            // Whoever opens a connection does not answer one
            TCP if h.tcp_flags & (SYN | ACK) == SYN => false,
            TCP | UDP => self.reply(&h),
            ICMP if h.icmp_type == 0 => self.reply(&h),
            // Destination unreachable, time exceeded: about a packet of ours,
            // whose start it quotes
            ICMP if matches!(h.icmp_type, 3 | 11) => {
                let quoted = p.get((p[0] & 0x0f) as usize * 4 + 8..).and_then(parse);
                quoted.is_some_and(|q| {
                    let key = FlowKey::sent(&q);
                    let flows = self.flows.lock().unwrap();
                    !q.later_fragment && flows.map.get(&key).is_some_and(|f| f.alive(&key, now()))
                })
            }
            _ => false,
        }
    }

    fn reply(&self, h: &Header) -> bool {
        let key = FlowKey::received(h);
        let now = now();
        let mut flows = self.flows.lock().unwrap();
        match flows.map.get_mut(&key) {
            Some(f) if f.by == By::Us && f.alive(&key, now) => {
                f.seen(By::Peer, h.tcp_flags, now);
                true
            }
            _ => false,
        }
    }

    /// Drops idle flows
    fn expire(&self) {
        let mut flows = self.flows.lock().unwrap();
        flows.expire(now());
        let Flows { map, dropped } = &mut *flows;
        if map.capacity() > 256.max(map.len() * 4) {
            map.shrink_to_fit();
        }
        if dropped.capacity() > 256.max(dropped.len() * 4) {
            dropped.shrink_to_fit();
        }
        // The flows still in use are noted again
        self.forget_last();
    }
}

impl Flows {
    fn expire(&mut self, now: Instant) {
        let Flows { map, dropped } = self;
        dropped.retain(|(proto, _), at| now.saturating_duration_since(*at) < idle(*proto));
        map.retain(|k, f| {
            let alive = f.alive(k, now);
            // One that is closing, or seems to be, may yet go on
            if !alive && k.0 == TCP && f.by == By::Peer {
                dropped.insert((TCP, k.3), now);
            }
            alive
        });
    }

    /// Idle flows go, then the oldest of those the peer started, then of
    /// ours, which come back with the next packet
    fn make_room(&mut self, now: Instant) {
        self.expire(now);
        let Some(last) = self.map.len().checked_sub(MAX_FLOWS / 4 * 3 + 1) else {
            return;
        };
        let flows = self.map.iter().map(|(k, f)| (f.by == By::Us, f.at, *k));
        let mut flows: Vec<_> = flows.collect();
        flows.select_nth_unstable_by_key(last, |(ours, at, _)| (*ours, *at));
        for (ours, _, k) in &flows[..=last] {
            self.map.remove(k);
            if !ours {
                self.dropped.insert((k.0, k.3), now);
            }
        }
    }
}

/// A public unicast address: what exit-node traffic is for. Documentation
/// ranges count, since they never reach the real internet anyway and test
/// networks use them.
pub fn is_internet(ip: Ipv4Addr) -> bool {
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_unspecified()
        || ip.octets()[0] == 0
        || ip.octets()[0] >= 240
        || retail_proto::in_mesh(ip))
}

#[cfg(test)]
use tests::now;

#[cfg(test)]
mod tests {
    use super::*;
    use retail_proto::mesh::DEFAULT_CIDR;

    thread_local! {
        static AHEAD: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
    }

    pub fn now() -> Instant {
        Instant::now() + AHEAD.get()
    }

    fn later(by: Duration) {
        AHEAD.set(AHEAD.get() + by);
    }

    const ME: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 1);
    const PEER: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 2);

    fn packet(proto: u8, src: Ipv4Addr, dst: Ipv4Addr, sport: u16, dport: u16) -> Vec<u8> {
        let mut p = vec![0u8; 28];
        p[0] = 0x45;
        p[9] = proto;
        p[12..16].copy_from_slice(&src.octets());
        p[16..20].copy_from_slice(&dst.octets());
        p[20..22].copy_from_slice(&sport.to_be_bytes());
        p[22..24].copy_from_slice(&dport.to_be_bytes());
        p
    }

    fn icmp(ty: u8, src: Ipv4Addr, dst: Ipv4Addr, id: u16) -> Vec<u8> {
        let mut p = packet(ICMP, src, dst, 0, 0);
        p[20] = ty;
        p[24..26].copy_from_slice(&id.to_be_bytes());
        p
    }

    fn tcp(flags: u8, src: Ipv4Addr, dst: Ipv4Addr, sport: u16, dport: u16) -> Vec<u8> {
        let mut p = packet(TCP, src, dst, sport, dport);
        p.resize(40, 0);
        p[33] = flags;
        p
    }

    /// The daemon has just started
    fn fresh() -> Filter {
        Filter::new(now())
    }

    /// As it is long after the daemon started
    fn settled() -> Filter {
        let f = fresh();
        later(TCP_IDLE);
        f
    }

    /// An ICMP error from the peer about the packet `p` of ours
    fn error(p: &[u8]) -> Vec<u8> {
        let mut e = icmp(3, PEER, ME, 0);
        e.extend_from_slice(&p[..28]);
        e
    }

    fn only(ports: &[&str]) -> Accept {
        Accept::Ports {
            ports: ports.iter().map(|p| PortRule::parse(p).unwrap()).collect(),
        }
    }

    const PLAIN: Here<'static> = Here {
        ip: ME,
        mesh: DEFAULT_CIDR,
        exit: false,
        routes: &[],
    };
    const EXIT: Here<'static> = Here {
        ip: ME,
        mesh: DEFAULT_CIDR,
        exit: true,
        routes: &[],
    };

    #[test]
    fn unrestricted_peers_reach_this_device_only() {
        let f = fresh();
        assert!(f.inbound(&packet(TCP, PEER, ME, 1000, 22), &PLAIN));
        assert!(f.inbound(
            &packet(UDP, PEER, Ipv4Addr::new(224, 0, 0, 251), 5353, 5353),
            &PLAIN
        ));
        // Services bound to loopback stay local, exit node or not
        for here in [&PLAIN, &EXIT] {
            assert!(!f.inbound(&packet(TCP, PEER, Ipv4Addr::LOCALHOST, 1000, 41112), here));
            assert!(!f.inbound(&packet(TCP, PEER, Ipv4Addr::UNSPECIFIED, 1000, 41112), here));
        }
        // Not a way into other networks, nor to the internet unless an exit node
        let lan = packet(TCP, PEER, Ipv4Addr::new(10, 99, 0, 7), 1000, 22);
        assert!(!f.inbound(&lan, &PLAIN));
        let internet = packet(TCP, PEER, Ipv4Addr::new(8, 8, 8, 8), 40000, 80);
        assert!(!f.inbound(&internet, &PLAIN));
        assert!(f.inbound(&internet, &EXIT));
        assert!(
            !f.inbound(&lan, &EXIT),
            "an exit node keeps its private networks to itself"
        );
        // A routed network is reachable
        let routes: [Ipv4Net; 1] = ["10.99.0.0/24".parse().unwrap()];
        let router = Here {
            ip: ME,
            mesh: DEFAULT_CIDR,
            exit: false,
            routes: &routes,
        };
        assert!(f.inbound(&lan, &router));
        assert!(!f.inbound(
            &packet(TCP, PEER, Ipv4Addr::new(10, 98, 0, 7), 1000, 22),
            &router
        ));
    }

    #[test]
    fn an_approved_route_can_forward_the_old_shared_address_range() {
        let routes = ["100.70.0.0/24".parse().unwrap()];
        let router = Here {
            ip: Ipv4Addr::new(10, 23, 42, 1),
            mesh: "10.23.42.0/24".parse().unwrap(),
            exit: false,
            routes: &routes,
        };
        assert!(router.forwarded(Ipv4Addr::new(100, 70, 0, 2)));
    }

    #[test]
    fn only_the_internet_and_routed_networks_are_forwarded() {
        assert!(EXIT.forwarded(Ipv4Addr::new(8, 8, 8, 8)));
        assert!(!PLAIN.forwarded(Ipv4Addr::new(8, 8, 8, 8)));
        // Even under a route that should never have been approved
        let routes: [Ipv4Net; 2] = [
            "10.99.0.0/24".parse().unwrap(),
            "128.0.0.0/1".parse().unwrap(),
        ];
        let router = Here {
            ip: ME,
            mesh: DEFAULT_CIDR,
            exit: true,
            routes: &routes,
        };
        assert!(router.forwarded(Ipv4Addr::new(10, 99, 0, 7)));
        for dst in [
            [127, 0, 0, 1],
            [0, 0, 0, 0],
            [169, 254, 169, 254],
            [224, 0, 0, 1],
            [255, 255, 255, 255],
            [100, 64, 0, 9],
            [240, 0, 0, 1],
        ] {
            assert!(!router.forwarded(Ipv4Addr::from(dst)), "{dst:?}");
        }
        // An exit node keeps its private networks to itself
        for dst in [[192, 168, 1, 1], [10, 0, 0, 1], [172, 16, 0, 1]] {
            assert!(!EXIT.forwarded(Ipv4Addr::from(dst)), "{dst:?}");
        }
    }

    #[test]
    fn allowed_ports_and_replies_only() {
        let f = fresh();
        f.set(&Accept::Ports {
            ports: vec![PortRule::parse("tcp:443").unwrap()],
        });
        assert!(f.inbound(&packet(TCP, PEER, ME, 40000, 443), &PLAIN));
        assert!(!f.inbound(&packet(TCP, PEER, ME, 40000, 22), &PLAIN));
        assert!(!f.inbound(&packet(UDP, PEER, ME, 40000, 443), &PLAIN));
        // We connect to the peer's port 22: its answers come back, others do not
        f.outbound(&tcp(SYN, ME, PEER, 50000, 22));
        assert!(f.inbound(&packet(TCP, PEER, ME, 22, 50000), &PLAIN));
        assert!(
            !f.inbound(&tcp(SYN, PEER, ME, 22, 50000), &PLAIN),
            "a new connection is no answer"
        );
        assert!(!f.inbound(&packet(TCP, PEER, ME, 22, 50001), &PLAIN));
        assert!(!f.inbound(
            &packet(TCP, Ipv4Addr::new(100, 64, 0, 3), ME, 22, 50000),
            &PLAIN
        ));
        // Pings: ours get answered, theirs are not let in
        f.outbound(&icmp(8, ME, PEER, 7));
        assert!(f.inbound(&icmp(0, PEER, ME, 7), &PLAIN));
        assert!(!f.inbound(&icmp(0, PEER, ME, 8), &PLAIN));
        assert!(!f.inbound(&icmp(8, PEER, ME, 9), &PLAIN));
        // Port rules leave internet traffic through us as an exit node alone
        let internet = packet(TCP, PEER, Ipv4Addr::new(8, 8, 8, 8), 40000, 80);
        assert!(f.inbound(&internet, &EXIT));
        assert!(
            !f.inbound(&internet, &PLAIN),
            "not an exit node: no internet traffic either"
        );
        // Broadcast and other mesh addresses are not let in on the side
        for dst in [
            Ipv4Addr::new(192, 168, 1, 10),
            Ipv4Addr::new(255, 255, 255, 255),
            Ipv4Addr::new(224, 0, 0, 251),
            Ipv4Addr::new(100, 64, 0, 9),
        ] {
            assert!(
                !f.inbound(&packet(UDP, PEER, dst, 40000, 5353), &EXIT),
                "{dst}"
            );
        }
        // Routed networks only for peers with full access
        let routes: [Ipv4Net; 1] = ["10.99.0.0/24".parse().unwrap()];
        let router = Here {
            ip: ME,
            mesh: DEFAULT_CIDR,
            exit: false,
            routes: &routes,
        };
        assert!(!f.inbound(
            &packet(TCP, PEER, Ipv4Addr::new(10, 99, 0, 7), 40000, 443),
            &router
        ));
        // Garbage and later fragments are dropped
        assert!(!f.inbound(&[0x45, 0, 0], &PLAIN));
        let mut frag = packet(TCP, PEER, ME, 40000, 443);
        frag[7] = 1;
        assert!(!f.inbound(&frag, &PLAIN));
    }

    #[test]
    fn the_internet_is_for_peers_whose_group_allows_it() {
        let f = fresh();
        let internet = packet(TCP, PEER, Ipv4Addr::new(8, 8, 8, 8), 40000, 80);
        f.set(&Accept::All);
        f.set_exit(false);
        assert!(!f.inbound(&internet, &EXIT));
        assert!(f.inbound(&packet(TCP, PEER, ME, 40000, 22), &EXIT));
        f.set_exit(true);
        assert!(f.inbound(&internet, &EXIT));
    }

    #[test]
    fn replies_only_and_back_to_all() {
        let f = fresh();
        f.set(&Accept::Ports { ports: vec![] });
        assert!(!f.inbound(&icmp(8, PEER, ME, 1), &PLAIN));
        f.set(&Accept::All);
        assert!(f.inbound(&icmp(8, PEER, ME, 1), &PLAIN));
    }

    /// Taking access away ends what the peer has open, however much this
    /// device still sends into it, and nothing else
    #[test]
    fn narrowing_ends_the_sessions_the_peer_started() {
        let f = settled();
        let (ssh, stream) = ((40000, 22), (40001, 48000));
        let theirs = |f: &Filter| {
            [
                f.inbound(&tcp(ACK, PEER, ME, ssh.0, ssh.1), &PLAIN),
                f.inbound(&packet(UDP, PEER, ME, stream.0, stream.1), &PLAIN),
            ]
        };
        let ours = |f: &Filter| {
            f.inbound(&tcp(ACK, PEER, ME, 22, 50000), &PLAIN)
                && f.inbound(&packet(UDP, PEER, ME, 53, 50001), &PLAIN)
                && f.inbound(&icmp(0, PEER, ME, 7), &PLAIN)
        };
        let talk = |f: &Filter| {
            f.outbound(&tcp(ACK, ME, PEER, ssh.1, ssh.0));
            f.outbound(&packet(UDP, ME, PEER, stream.1, stream.0));
            f.outbound(&tcp(ACK, ME, PEER, 50000, 22));
        };
        assert!(f.inbound(&tcp(SYN, PEER, ME, ssh.0, ssh.1), &PLAIN));
        f.outbound(&tcp(SYN | ACK, ME, PEER, ssh.1, ssh.0));
        f.outbound(&tcp(SYN, ME, PEER, 50000, 22));
        f.outbound(&packet(UDP, ME, PEER, 50001, 53));
        f.outbound(&icmp(8, ME, PEER, 7));
        assert_eq!(theirs(&f), [true, true]);
        talk(&f);
        assert!(ours(&f));

        f.set(&only(&[]));
        for _ in 0..3 {
            talk(&f);
            assert_eq!(theirs(&f), [false, false]);
            assert!(ours(&f));
            f.expire();
        }
        // Access to one port, and none again
        f.set(&only(&["udp:48000"]));
        assert_eq!(theirs(&f), [false, true]);
        talk(&f);
        f.set(&only(&[]));
        talk(&f);
        assert_eq!(theirs(&f), [false, false]);
        assert!(ours(&f));
    }

    /// Connections outlive a restart of the daemon
    #[test]
    fn connections_from_before_go_on() {
        let f = fresh();
        f.set(&only(&[]));
        f.outbound(&tcp(ACK, ME, PEER, 50000, 22));
        assert!(f.inbound(&tcp(ACK, PEER, ME, 22, 50000), &PLAIN));
        // The peer's own do not
        f.outbound(&tcp(ACK, ME, PEER, 22, 50000));
        assert!(!f.inbound(&tcp(ACK, PEER, ME, 50000, 22), &PLAIN));
        // After a day that is a guess no more: the peer's would be known
        let f = settled();
        f.set(&only(&[]));
        f.outbound(&tcp(ACK, ME, PEER, 40000, 48010));
        assert!(f.inbound(&tcp(ACK, PEER, ME, 48010, 40000), &PLAIN));
    }

    /// What the peer was using when the daemon restarted still ends with its
    /// access, though the first packet seen of it is one of ours
    #[test]
    fn connections_the_peer_had_from_before_end_with_its_access() {
        for before in [Accept::All, only(&["udp:47998-48010", "tcp:47989"])] {
            for port in [50000, 40000] {
                let f = fresh();
                f.set(&before);
                f.outbound(&packet(UDP, ME, PEER, 47998, port));
                f.outbound(&tcp(ACK, ME, PEER, 47989, port));
                assert!(f.inbound(&packet(UDP, PEER, ME, port, 47998), &PLAIN));
                assert!(f.inbound(&tcp(ACK, PEER, ME, port, 47989), &PLAIN));
                f.set(&only(&[]));
                f.outbound(&packet(UDP, ME, PEER, 47998, port));
                f.outbound(&tcp(ACK, ME, PEER, 47989, port));
                assert!(!f.inbound(&packet(UDP, PEER, ME, port, 47998), &PLAIN));
                assert!(!f.inbound(&tcp(ACK, PEER, ME, port, 47989), &PLAIN));
            }
        }
        // A stream of ours from a device that may only answer goes on
        let f = fresh();
        f.set(&only(&[]));
        f.outbound(&packet(UDP, ME, PEER, 40000, 47998));
        assert!(f.inbound(&packet(UDP, PEER, ME, 47998, 40000), &PLAIN));
    }

    /// A service that listens on all addresses answers from the mesh address
    #[test]
    fn what_came_in_by_another_address_is_the_peers_too() {
        let lan = if_addrs::get_if_addrs().unwrap().into_iter();
        let lan = lan.filter_map(|i| match i.ip() {
            std::net::IpAddr::V4(ip) if ip.is_private() => Some(ip),
            _ => None,
        });
        let lan: Vec<Ipv4Addr> = lan.take(1).collect();
        let routes: Vec<Ipv4Net> = (lan.iter())
            .map(|ip| Ipv4Net::new(*ip, 24).unwrap())
            .collect();
        let routing = Here {
            routes: &routes,
            ..PLAIN
        };
        let to_all = [Ipv4Addr::BROADCAST, Ipv4Addr::new(224, 0, 0, 251)];
        for dst in to_all.iter().chain(&lan) {
            for here in [&PLAIN, &routing] {
                let f = settled();
                assert!(f.inbound(&packet(UDP, PEER, *dst, 50000, 5353), here));
                f.outbound(&packet(UDP, ME, PEER, 5353, 50000));
                f.set(&only(&[]));
                f.outbound(&packet(UDP, ME, PEER, 5353, 50000));
                assert!(
                    !f.inbound(&packet(UDP, PEER, ME, 50000, 5353), here),
                    "{dst}"
                );
            }
        }
    }

    /// A peer cannot have its flow forgotten and then counted as ours
    #[test]
    fn a_full_table_forgets_nothing_in_the_peers_favour() {
        let flood = |f: &Filter| {
            for port in 2..=MAX_FLOWS as u16 + 2 {
                assert!(f.inbound(&packet(UDP, PEER, ME, port, 9), &PLAIN));
            }
            assert!(f.flows.lock().unwrap().map.len() < MAX_FLOWS);
        };
        let answers = |f: &Filter| {
            f.outbound(&packet(UDP, ME, PEER, 48000, 1));
            f.inbound(&packet(UDP, PEER, ME, 1, 48000), &PLAIN)
        };
        let f = settled();
        assert!(f.inbound(&packet(UDP, PEER, ME, 1, 48000), &PLAIN));
        flood(&f);
        f.set(&only(&[]));
        assert!(!answers(&f));
        f.set(&only(&[]));
        assert!(!answers(&f));
        // Nor with what it is left with
        let f = settled();
        assert!(f.inbound(&packet(UDP, PEER, ME, 1, 48000), &PLAIN));
        f.set(&only(&["udp:9"]));
        assert!(!answers(&f));
        flood(&f);
        assert!(!answers(&f));
    }

    /// Nor does it push out what this device has open
    #[test]
    fn a_full_table_keeps_the_connections_of_this_device() {
        let f = settled();
        f.set(&only(&["tcp:443"]));
        f.outbound(&tcp(SYN, ME, PEER, 50000, 22));
        f.outbound(&packet(UDP, ME, PEER, 50000, 53));
        for port in 1..=MAX_FLOWS as u16 + 2 {
            assert!(f.inbound(&tcp(SYN, PEER, ME, port, 443), &PLAIN));
        }
        assert!(f.inbound(&tcp(ACK, PEER, ME, 22, 50000), &PLAIN));
        assert!(f.inbound(&packet(UDP, PEER, ME, 53, 50000), &PLAIN));
    }

    /// A connection of ours stays open however many others there were
    /// meanwhile, answered or not
    #[test]
    fn what_this_device_has_open_outlasts_a_full_table() {
        let f = settled();
        f.set(&only(&[]));
        let answered = |f: &Filter| f.inbound(&tcp(ACK, PEER, ME, 22, 50000), &PLAIN);
        f.outbound(&tcp(SYN, ME, PEER, 50000, 22));
        assert!(answered(&f));
        for port in 0..=MAX_FLOWS as u16 {
            f.outbound(&tcp(SYN, ME, PEER, 40000, port));
        }
        f.outbound(&tcp(ACK, ME, PEER, 50000, 22));
        assert!(answered(&f));
        // Those nobody answered do not stay for a day
        later(FLOW_IDLE);
        f.expire();
        assert_eq!(f.flows.lock().unwrap().map.len(), 1);
        assert!(answered(&f));
    }

    /// A connection the peer opened stays the peer's, whatever it sends to
    /// have it forgotten or not seen
    #[test]
    fn a_connection_does_not_change_hands() {
        let theirs = tcp(ACK, PEER, ME, 1000, 47989);
        let kept = |f: &Filter| {
            f.outbound(&tcp(ACK, ME, PEER, 47989, 1000));
            f.set(&only(&[]));
            f.outbound(&tcp(ACK, ME, PEER, 47989, 1000));
            f.inbound(&theirs, &PLAIN)
        };
        for start in [fresh, settled] {
            for end in [RST, FIN] {
                for wait in [FLOW_IDLE, FLOW_IDLE * 2] {
                    let f = start();
                    f.inbound(&tcp(SYN, PEER, ME, 1000, 47989), &PLAIN);
                    f.outbound(&tcp(SYN | ACK, ME, PEER, 47989, 1000));
                    f.inbound(&tcp(end, PEER, ME, 1000, 47989), &PLAIN);
                    later(wait);
                    if wait > FLOW_IDLE {
                        f.expire();
                    }
                    assert!(f.inbound(&theirs, &PLAIN));
                    assert!(!kept(&f));
                }
            }
            // In pieces, of which none says that it opens one
            let f = start();
            let mut a = tcp(SYN, PEER, ME, 1000, 47989);
            let mut b = a.clone();
            a.truncate(28);
            a[6] = 0x20;
            b.drain(20..28);
            b[7] = 1;
            assert!(f.inbound(&a, &PLAIN) && f.inbound(&b, &PLAIN));
            f.outbound(&tcp(SYN | ACK, ME, PEER, 47989, 1000));
            assert!(!kept(&f));
        }
    }

    #[test]
    fn errors_come_in_if_they_are_about_a_packet_of_ours() {
        let f = settled();
        f.set(&only(&["tcp:443"]));
        // Of a connection we opened, and of one the peer may have here
        let ours = tcp(SYN, ME, PEER, 50000, 22);
        f.outbound(&ours);
        assert!(f.inbound(&tcp(SYN, PEER, ME, 40000, 443), &PLAIN));
        let answer = tcp(SYN | ACK, ME, PEER, 443, 40000);
        f.outbound(&answer);
        for p in [&ours, &answer] {
            assert!(f.inbound(&error(p), &PLAIN));
        }
        for p in [
            tcp(SYN, ME, PEER, 50001, 22),
            packet(UDP, ME, PEER, 50000, 22),
        ] {
            assert!(!f.inbound(&error(&p), &PLAIN));
        }
        assert!(!f.inbound(&icmp(3, PEER, ME, 0), &PLAIN), "about nothing");
    }

    /// A peer that was away for a while is known by what it had open
    #[test]
    fn a_filter_outlasts_its_peer() {
        let filters = Filters::default();
        let f = filters.get(PEER, ME);
        assert!(f.inbound(&packet(UDP, PEER, ME, 50000, 48000), &PLAIN));
        drop(f);
        filters.expire();
        let f = filters.get(PEER, ME);
        f.set(&only(&[]));
        f.outbound(&packet(UDP, ME, PEER, 48000, 50000));
        assert!(!f.inbound(&packet(UDP, PEER, ME, 50000, 48000), &PLAIN));
        later(FLOW_IDLE);
        filters.expire();
        assert_eq!(filters.all.lock().unwrap().len(), 1, "still used");
        drop(f);
        filters.expire();
        assert!(filters.all.lock().unwrap().is_empty());
    }
}
