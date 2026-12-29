//! Happy Eyeballs (RFC 8305) TCP connect over every resolved address. Without
//! it a broken IPv6 route (common on home networks) or a dead address stalls
//! the control connection for the OS connect timeout, often 20 s or more,
//! before the next address is tried.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use retail_proto::api::FailReason;
use retail_proto::route::Ipv4Net;
use tokio::net::{TcpSocket, TcpStream};
use tokio::task::JoinSet;

use crate::failure::Tagged;

const ATTEMPT_DELAY: Duration = Duration::from_millis(250);
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);
/// For a handshake before the next address is tried as well
const HANDSHAKE_HEAD_START: Duration = Duration::from_millis(1500);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Last addresses that resolved for each `host:port`, used when a lookup fails.
/// With an exit node DNS to a public resolver goes through the tunnel, and if
/// that path is down the control connection (which carries the relay) must
/// still reach the server.
type Resolved = HashMap<(String, u16), Vec<SocketAddr>>;

static RESOLVED: Mutex<Option<Resolved>> = Mutex::new(None);

/// One TUN session is active in the daemon. Dials to its hosts use the
/// tunnel, and local endpoint discovery ignores the interface's addresses.
pub struct ActiveTun {
    cidr: Ipv4Net,
    ip: Ipv4Addr,
    name: String,
    index: Option<u32>,
}

static ACTIVE_TUN: Mutex<Option<Arc<ActiveTun>>> = Mutex::new(None);

pub struct TunGuard(Arc<ActiveTun>);

impl TunGuard {
    pub fn activate(cidr: Ipv4Net, ip: Ipv4Addr, name: String, index: Option<u32>) -> Self {
        let active = Arc::new(ActiveTun {
            cidr,
            ip,
            name,
            index,
        });
        *ACTIVE_TUN.lock().unwrap() = Some(active.clone());
        Self(active)
    }
}

impl Drop for TunGuard {
    fn drop(&mut self) {
        let mut active = ACTIVE_TUN.lock().unwrap();
        if active.as_ref().is_some_and(|tun| Arc::ptr_eq(tun, &self.0)) {
            *active = None;
        }
    }
}

pub fn active_tun() -> Option<Arc<ActiveTun>> {
    ACTIVE_TUN.lock().unwrap().clone()
}

impl ActiveTun {
    pub fn is_interface(&self, iface: &if_addrs::Interface) -> bool {
        self.index.is_some_and(|index| iface.index == Some(index))
            || (!self.name.is_empty() && iface.name == self.name)
            || iface.ip() == self.ip
    }
}

async fn resolve(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    let key = (host.to_string(), port);
    let looked_up =
        tokio::time::timeout(LOOKUP_TIMEOUT, tokio::net::lookup_host((host, port))).await;
    match looked_up {
        Ok(Ok(addrs)) => {
            let addrs: Vec<SocketAddr> = addrs.collect();
            if !addrs.is_empty() {
                RESOLVED
                    .lock()
                    .unwrap()
                    .get_or_insert_with(HashMap::new)
                    .insert(key, addrs.clone());
            }
            Ok(addrs)
        }
        failed => {
            let cached = RESOLVED
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|m| m.get(&key).cloned());
            match (cached, failed) {
                (Some(addrs), _) => {
                    tracing::debug!(host, "name lookup failed; using the last known addresses");
                    Ok(addrs)
                }
                (None, Ok(Err(e))) => Err(crate::failure::name_lookup(host, e)),
                (None, _) => Err(crate::failure::name_lookup(host, "timed out")),
            }
        }
    }
}

async fn connect_one(addr: SocketAddr, mesh: Option<Ipv4Net>) -> io::Result<TcpStream> {
    let sock = if addr.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    // A server's mesh address (a device hosting the network) is reached
    // through the tunnel; everything else around it
    let through_mesh = matches!(addr.ip().to_canonical(), std::net::IpAddr::V4(v4) if mesh.is_some_and(|mesh| mesh.contains(v4)));
    if !through_mesh
        && let Err(e) = crate::exit::bypass(socket2::SockRef::from(&sock), addr.is_ipv6())
    {
        tracing::debug!("marking control socket: {e}");
    }
    sock.connect(addr).await
}

pub fn interleave(addrs: impl IntoIterator<Item = SocketAddr>) -> Vec<SocketAddr> {
    let (v6, v4): (Vec<_>, Vec<_>) = addrs.into_iter().partition(SocketAddr::is_ipv6);
    let mut out = Vec::with_capacity(v6.len() + v4.len());
    let (mut a, mut b) = (v6.into_iter(), v4.into_iter());
    loop {
        match (a.next(), b.next()) {
            (None, None) => return out,
            (x, y) => out.extend(x.into_iter().chain(y)),
        }
    }
}

/// Races `host:port` together with `alts`, which are `host:port` strings
pub async fn connect_many(host: &str, port: u16, alts: &[String]) -> io::Result<TcpStream> {
    connect_addrs(&addresses(host, port, alts).await?).await
}

/// `connect_many`, taking an address only once `handshake` over it succeeds.
/// Something else can answer on one of a server's addresses (the router on
/// its public one, seen from inside), and then the next is tried.
pub async fn connect_verified<T, F>(
    host: &str,
    port: u16,
    alts: &[String],
    handshake: impl Fn(TcpStream) -> F,
) -> anyhow::Result<(T, SocketAddr)>
where
    F: Future<Output = anyhow::Result<T>>,
{
    let mut addrs = addresses(host, port, alts).await?;
    let mut missed: Vec<Miss> = Vec::new();
    let mut shaking = FuturesUnordered::new();
    loop {
        // A slow handshake goes on while the next address is tried
        let busy = !shaking.is_empty();
        let head_start = async {
            if busy {
                tokio::time::sleep(HANDSHAKE_HEAD_START).await;
            }
            race(&addrs).await
        };
        tokio::select! {
            Some((peer, result)) = shaking.next() => match result {
                Ok(done) => return Ok((done, peer)),
                Err(e) => {
                    tracing::debug!(%peer, "not the server: {e:#}");
                    missed.push(Miss::new(peer, &e));
                }
            },
            connected = head_start, if !addrs.is_empty() => match connected {
                Ok(tcp) => {
                    let peer = tcp.peer_addr()?;
                    let before = addrs.len();
                    addrs.retain(|a| (a.ip(), a.port()) != (peer.ip(), peer.port()));
                    if addrs.len() == before {
                        addrs.clear();
                    }
                    let shake = handshake(tcp);
                    shaking.push(async move { (peer, shake.await) });
                    continue;
                }
                Err(misses) => {
                    addrs.clear();
                    missed.extend(misses);
                }
            },
            else => return Err(anyhow::Error::new(sum_up(&missed))),
        }
    }
}

/// An address the server was not reached on
struct Miss {
    addr: SocketAddr,
    reason: FailReason,
    error: String,
}

impl Miss {
    fn new(addr: SocketAddr, e: &anyhow::Error) -> Self {
        Miss {
            addr,
            reason: crate::failure::classify(e),
            error: format!("{e:#}"),
        }
    }
}

/// Means something only on the network it is from: elsewhere another device
/// has it, or none
fn local_only(addr: &SocketAddr) -> bool {
    match addr.ip().to_canonical() {
        IpAddr::V4(a) => {
            a.is_private() || a.is_loopback() || a.is_link_local() || retail_proto::in_mesh(a)
        }
        IpAddr::V6(a) => a.is_loopback() || a.is_unique_local() || a.is_unicast_link_local(),
    }
}

/// Every address with its error, and the reason that tells most. An invite
/// also names the server's address at home. On another network whatever has
/// that address may answer, which says nothing about the server.
fn sum_up(missed: &[Miss]) -> Tagged {
    let outside = missed.iter().any(|m| !local_only(&m.addr));
    let reason = missed
        .iter()
        .filter(|m| !outside || !local_only(&m.addr))
        .map(|m| m.reason)
        .max_by_key(|r| crate::failure::rank(*r))
        .unwrap_or(FailReason::Other);
    let each: Vec<String> = missed
        .iter()
        .map(|m| format!("{}: {}", m.addr, m.error))
        .collect();
    let msg = match each.is_empty() {
        true => "connection failed".into(),
        false => each.join("; "),
    };
    Tagged { reason, msg }
}

/// What `host:port` and `alts` resolve to, in the order to try
async fn addresses(host: &str, port: u16, alts: &[String]) -> io::Result<Vec<SocketAddr>> {
    let mut addrs = Vec::new();
    let mut last_err = None;
    let targets = std::iter::once((host.to_string(), port))
        .chain(alts.iter().filter_map(|a| split_host_port(a)));
    for (h, p) in targets {
        match resolve(&h, p).await {
            Ok(found) => {
                for a in found {
                    if !addrs.contains(&a) {
                        addrs.push(a);
                    }
                }
            }
            Err(e) => {
                last_err = Some(match last_err {
                    Some(old) => crate::failure::better_io(old, e),
                    None => e,
                })
            }
        }
    }
    if addrs.is_empty() {
        return Err(last_err.unwrap_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "no addresses to connect to")
        }));
    }
    if let Some(prefix) = nat64_prefix().await {
        let synthesized: Vec<SocketAddr> = addrs
            .iter()
            .filter_map(|a| synthesize(prefix, *a))
            .collect();
        for a in synthesized {
            if !addrs.contains(&a) {
                addrs.push(a);
            }
        }
    }
    Ok(interleave(addrs))
}

/// NAT64 prefix (RFC 7050) and when it was last looked up
static NAT64: Mutex<Option<(std::time::Instant, Option<[u8; 12]>)>> = Mutex::new(None);
const NAT64_RECHECK: Duration = Duration::from_secs(300);

/// The network's NAT64 /96 prefix, found by resolving `ipv4only.arpa`, which
/// only has IPv4 addresses: a DNS64 resolver answers with synthesized IPv6 ones
pub async fn nat64_prefix() -> Option<[u8; 12]> {
    if let Some((at, p)) = *NAT64.lock().unwrap()
        && at.elapsed() < NAT64_RECHECK
    {
        return p;
    }
    // Only an IPv6-only device needs it, and the lookup loads the system
    // resolver's modules, which cost memory for good
    if has_ipv4() {
        *NAT64.lock().unwrap() = Some((std::time::Instant::now(), None));
        return None;
    }
    let found = match tokio::time::timeout(
        Duration::from_secs(2),
        tokio::net::lookup_host(("ipv4only.arpa", 0)),
    )
    .await
    {
        Ok(Ok(addrs)) => addrs.into_iter().find_map(|a| match a.ip() {
            std::net::IpAddr::V6(v6) => {
                let o = v6.octets();
                (o[12..] == [192, 0, 0, 170] || o[12..] == [192, 0, 0, 171])
                    .then(|| o[..12].try_into().unwrap())
            }
            _ => None,
        }),
        _ => None,
    };
    if found.is_some() && NAT64.lock().unwrap().is_none_or(|(_, p)| p.is_none()) {
        tracing::info!("IPv6-only network with NAT64; IPv4 addresses are reached through it");
    }
    *NAT64.lock().unwrap() = Some((std::time::Instant::now(), found));
    found
}

/// A usable IPv4 address other than the mesh's
fn has_ipv4() -> bool {
    let tun = active_tun();
    if_addrs::get_if_addrs().is_ok_and(|ifs| {
        ifs.iter().any(|i| {
            matches!(i.ip(), std::net::IpAddr::V4(v4)
                if !v4.is_loopback() && !v4.is_link_local() && !retail_proto::in_mesh(v4))
                && !tun.as_ref().is_some_and(|tun| tun.is_interface(i))
        })
    })
}

/// Last known prefix, without looking it up
pub fn nat64_cached() -> Option<[u8; 12]> {
    NAT64.lock().unwrap().and_then(|(_, p)| p)
}

/// The NAT64 address for an IPv4 one
pub fn synthesize(prefix: [u8; 12], addr: SocketAddr) -> Option<SocketAddr> {
    let SocketAddr::V4(v4) = addr else {
        return None;
    };
    let mut o = [0u8; 16];
    o[..12].copy_from_slice(&prefix);
    o[12..].copy_from_slice(&v4.ip().octets());
    Some(SocketAddr::new(
        std::net::Ipv6Addr::from(o).into(),
        v4.port(),
    ))
}

fn split_host_port(s: &str) -> Option<(String, u16)> {
    if let Ok(addr) = s.parse::<SocketAddr>() {
        return Some((addr.ip().to_string(), addr.port()));
    }
    let (h, p) = s.rsplit_once(':')?;
    Some((h.trim_matches(['[', ']']).to_string(), p.parse().ok()?))
}

pub async fn connect_addrs(addrs: &[SocketAddr]) -> io::Result<TcpStream> {
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no addresses to connect to",
        ));
    }
    race(addrs)
        .await
        .map_err(|missed| io::Error::other(sum_up(&missed)))
}

/// The first of `addrs` to connect, or how each one failed
async fn race(addrs: &[SocketAddr]) -> Result<TcpStream, Vec<Miss>> {
    let mut attempts: JoinSet<(SocketAddr, io::Result<TcpStream>)> = JoinSet::new();
    let mut pending = addrs.iter().copied();
    let mut missed = Vec::new();
    let mesh = active_tun().map(|tun| tun.cidr);
    let start = |attempts: &mut JoinSet<_>, addr: SocketAddr| {
        attempts.spawn(async move {
            let done = tokio::time::timeout(ATTEMPT_TIMEOUT, connect_one(addr, mesh)).await;
            let no_answer = || io::Error::new(io::ErrorKind::TimedOut, "no answer (timed out)");
            (addr, done.unwrap_or_else(|_| Err(no_answer())))
        });
    };
    if let Some(first) = pending.next() {
        start(&mut attempts, first);
    }
    loop {
        tokio::select! {
            done = attempts.join_next() => match done {
                Some(Ok((_, Ok(stream)))) => return Ok(stream), // Dropping the set aborts the rest
                Some(Ok((addr, Err(e)))) => {
                    missed.push(Miss::new(addr, &e.into()));
                    if let Some(addr) = pending.next() {
                        start(&mut attempts, addr);
                    }
                }
                Some(Err(e)) => tracing::debug!("connecting: {e}"),
                None => match pending.next() {
                    Some(addr) => start(&mut attempts, addr),
                    None => return Err(missed),
                },
            },
            _ = tokio::time::sleep(ATTEMPT_DELAY), if pending.len() > 0 => {
                if let Some(addr) = pending.next() {
                    start(&mut attempts, addr);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn interleaves_families_ipv6_first() {
        let a: Vec<SocketAddr> = ["1.1.1.1:1", "2.2.2.2:1", "[::1]:1", "3.3.3.3:1", "[::2]:1"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        let got: Vec<String> = interleave(a).iter().map(ToString::to_string).collect();
        assert_eq!(
            got,
            ["[::1]:1", "1.1.1.1:1", "[::2]:1", "2.2.2.2:1", "3.3.3.3:1"]
        );
    }

    #[tokio::test]
    async fn a_blackholed_first_address_does_not_stall() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let _ = listener.accept().await;
            }
        });
        // 192.0.2.1 (TEST-NET-1) is never routed, so the connect just hangs
        let dead: SocketAddr = "192.0.2.1:9".parse().unwrap();
        let t0 = Instant::now();
        let stream = connect_addrs(&[dead, good])
            .await
            .expect("falls through to the working address");
        assert_eq!(stream.peer_addr().unwrap(), good);
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "took {:?}",
            t0.elapsed()
        );
    }

    /// At another home the server's address there may be the TV's
    #[test]
    fn a_stranger_at_a_home_address_does_not_give_the_reason() {
        let miss = |addr: &str, reason, error: &str| Miss {
            addr: addr.parse().unwrap(),
            reason,
            error: error.into(),
        };
        let tv = || miss("192.168.0.59:443", FailReason::Intercepted, "UnknownIssuer");
        let public = miss("203.0.113.5:2467", FailReason::Timeout, "no answer");
        let e = sum_up(&[tv(), public]);
        assert_eq!(e.reason, FailReason::Timeout);
        assert_eq!(
            e.msg,
            "192.168.0.59:443: UnknownIssuer; 203.0.113.5:2467: no answer"
        );
        // Nothing else to go by
        assert_eq!(sum_up(&[tv()]).reason, FailReason::Intercepted);
        let router = miss("203.0.113.5:443", FailReason::Intercepted, "UnknownIssuer");
        assert_eq!(sum_up(&[router]).reason, FailReason::Intercepted);
    }

    /// On a slow line the right address must not be given up for a dead one
    #[tokio::test]
    async fn a_slow_handshake_is_not_abandoned() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good = listener.local_addr().unwrap();
        let shake = |tcp: TcpStream| async move {
            tokio::time::sleep(HANDSHAKE_HEAD_START * 2).await;
            drop(tcp);
            Ok(())
        };
        let ((), peer) = connect_verified("127.0.0.1", good.port(), &["127.0.0.1:9".into()], shake)
            .await
            .unwrap();
        assert_eq!(peer, good);
    }

    #[tokio::test]
    async fn reports_failure_when_nothing_answers() {
        // Port 9 on localhost is refused immediately
        let refused: SocketAddr = "127.0.0.1:9".parse().unwrap();
        assert!(connect_addrs(&[refused]).await.is_err());
    }
}
