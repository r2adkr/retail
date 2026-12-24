//! Helper node: a public machine (a VPS) that makes a server behind CGNAT
//! reachable. The server keeps a link to it, and the helper hands every
//! connection it receives to the server over a fresh connection the server
//! opens on request, bytes untouched. TLS, REALITY and tunnels still end at
//! the server, so the helper never sees inside. It also answers STUN.
//!
//! The server's own connections name [`LINK_NAME`] as SNI and authenticate
//! with the helper's secret inside the helper's TLS:
//! - `CTRL <secret>`: the link. The helper writes `OPEN <id> <client addr>` per
//!   client and `PING` now and then.
//! - `WORK <secret> <id>`: the connection that carries client `id`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::passed_on::Counted;
use crate::slots::Slot;
use crate::tls::BoxIo;

/// SNI of the server's own connections to its helper
pub const LINK_NAME: &str = "link.retail.invalid";
/// How long a client waits for the server to pick it up
const PICKUP: Duration = Duration::from_secs(10);
const PING: Duration = Duration::from_secs(20);
const MAX_PENDING: usize = 256;
/// Clients one address may have waiting for pickup, so one source cannot fill the pool
const MAX_PENDING_PER_IP: usize = 16;
/// Connections claiming the link name that have not yet shown the secret,
/// per source address and in all. Each is held at most 2 x `PICKUP`. A cap
/// per address keeps one source from crowding out the server's own links.
const MAX_UNAUTHENTICATED_LINKS_PER_IP: usize = 8;
const MAX_UNAUTHENTICATED_LINKS: usize = 1024;
/// Client connections per source address and in all. The helper cannot tell
/// devices from strangers, so these leave room for a whole office. Each takes
/// two open files, one of them towards the server.
const MAX_CLIENTS_PER_IP: usize = 256;
const MAX_CLIENTS: usize = 2048;

pub struct HelperConfig {
    pub data_dir: PathBuf,
    pub listen: SocketAddr,
    pub extra_listen: Vec<SocketAddr>,
    pub stun_listen: SocketAddr,
}

#[derive(Default)]
struct Shared {
    /// The server's link: new clients to announce
    link: Mutex<Option<mpsc::Sender<(u64, SocketAddr)>>>,
    pending: Mutex<HashMap<u64, (oneshot::Sender<BoxIo>, std::net::IpAddr)>>,
    next: AtomicU64,
    linked: AtomicBool,
    /// Unauthenticated link connections per source address
    unauthenticated_links: Mutex<HashMap<std::net::IpAddr, usize>>,
}

/// Counts one link connection until it has authenticated (or gone)
struct LinkSlot<'a> {
    shared: &'a Shared,
    ip: std::net::IpAddr,
}

impl<'a> LinkSlot<'a> {
    fn take(shared: &'a Shared, ip: std::net::IpAddr) -> Option<Self> {
        let mut map = shared.unauthenticated_links.lock().unwrap();
        let total: usize = map.values().sum();
        let mine = map.entry(ip).or_insert(0);
        if *mine >= MAX_UNAUTHENTICATED_LINKS_PER_IP || total >= MAX_UNAUTHENTICATED_LINKS {
            return None;
        }
        *mine += 1;
        Some(LinkSlot { shared, ip })
    }
}

impl Drop for LinkSlot<'_> {
    fn drop(&mut self) {
        let mut map = self.shared.unauthenticated_links.lock().unwrap();
        if let Some(n) = map.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                map.remove(&self.ip);
            }
        }
    }
}

pub struct Helper {
    pin: [u8; 32],
    secret: String,
    port: u16,
    shared: Arc<Shared>,
    tasks: Vec<JoinHandle<()>>,
}

impl Helper {
    pub async fn start(cfg: HelperConfig) -> Result<Helper> {
        std::fs::create_dir_all(&cfg.data_dir)
            .with_context(|| format!("creating {}", cfg.data_dir.display()))?;
        let (tls, pin) = crate::tls::self_signed(&cfg.data_dir.join("tls"))?;
        let secret = load_secret(&cfg.data_dir.join("helper-secret"))?;
        let mut listeners = vec![tokio::net::TcpListener::from_std(
            crate::net::bind_tcp(cfg.listen)
                .with_context(|| format!("binding tcp/{}", cfg.listen))?,
        )?];
        for addr in &cfg.extra_listen {
            match crate::net::bind_tcp(*addr).and_then(tokio::net::TcpListener::from_std) {
                Ok(l) => listeners.push(l),
                Err(e) => tracing::info!("helper: not listening on tcp/{addr}: {e}"),
            }
        }
        let port = listeners[0].local_addr()?.port();
        let stun = crate::net::bind_udp(cfg.stun_listen)
            .with_context(|| format!("binding udp/{}", cfg.stun_listen))?;
        let shared = Arc::new(Shared::default());
        let acceptor = tokio_rustls::TlsAcceptor::from(tls);
        let slots = crate::slots::Slots::new(MAX_CLIENTS_PER_IP, MAX_CLIENTS);
        let mut tasks = Vec::new();
        for l in listeners {
            let (shared, acceptor, secret) = (shared.clone(), acceptor.clone(), secret.clone());
            let slots = slots.clone();
            tasks.push(tokio::spawn(async move {
                loop {
                    let Ok((tcp, peer)) = l.accept().await else {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    };
                    let _ = tcp.set_nodelay(true);
                    retail_proto::relay::tune(&tcp);
                    crate::net::keepalive(&tcp, Duration::from_secs(60));
                    let (shared, acceptor, secret) =
                        (shared.clone(), acceptor.clone(), secret.clone());
                    let (io, counted) = slots.guard(Box::new(tcp), peer.ip());
                    tokio::spawn(async move {
                        if let Err(e) = handle(io, counted, peer, &shared, &acceptor, &secret).await
                        {
                            tracing::debug!(%peer, "helper: {e:#}");
                        }
                    });
                }
            }));
        }
        tasks.push(tokio::spawn(async move {
            if let Err(e) = crate::stun::run(stun).await {
                tracing::error!("STUN stopped: {e:#}");
            }
        }));
        tracing::info!("helper: listening on tcp/{port}");
        Ok(Helper {
            pin,
            secret,
            port,
            shared,
            tasks,
        })
    }

    pub fn pin(&self) -> [u8; 32] {
        self.pin
    }

    pub fn secret(&self) -> &str {
        &self.secret
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Whether a server is linked right now
    pub fn linked(&self) -> bool {
        self.shared.linked.load(Ordering::Relaxed)
    }

    pub async fn stop(mut self) {
        for t in self.tasks.drain(..) {
            t.abort();
            let _ = t.await;
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

fn load_secret(path: &std::path::Path) -> Result<String> {
    if let Ok(s) = std::fs::read_to_string(path) {
        let s = s.trim().to_string();
        if s.len() >= 32 {
            return Ok(s);
        }
    }
    let mut b = [0u8; 24];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut b);
    let s: String = b.iter().map(|x| format!("{x:02x}")).collect();
    std::fs::write(path, &s).with_context(|| format!("writing {}", path.display()))?;
    Ok(s)
}

async fn handle(
    mut tcp: BoxIo,
    counted: Slot,
    peer: SocketAddr,
    shared: &Shared,
    acceptor: &tokio_rustls::TlsAcceptor,
    secret: &str,
) -> Result<()> {
    let (prefix, hello) = tokio::time::timeout(PICKUP, crate::tls::read_client_hello(&mut tcp))
        .await
        .context("no data")??;
    let sni = hello
        .as_deref()
        .and_then(crate::reality::parse_client_hello)
        .and_then(|h| h.server_name);
    let io = crate::tls::Prefixed::new(prefix, tcp);
    if sni.as_deref() == Some(LINK_NAME) {
        // The link name is public, so until the secret is shown this is anyone:
        // bound how many may wait and for how long
        let slot = LinkSlot::take(shared, crate::net::same_network(peer.ip()))
            .context("too many unauthenticated link connections")?;
        let tls = crate::tls::small_buffer(
            tokio::time::timeout(PICKUP, acceptor.accept(io))
                .await
                .context("link handshake timed out")??,
        );
        return link(tls, shared, secret, slot, &counted).await;
    }
    // Anyone else is a client of the server
    let Some(announce) = shared.link.lock().unwrap().clone() else {
        anyhow::bail!("no server linked");
    };
    let id = shared.next.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = oneshot::channel();
    {
        let ip = crate::net::same_network(peer.ip());
        let mut pending = shared.pending.lock().unwrap();
        if pending.len() >= MAX_PENDING
            || pending.values().filter(|(_, from)| *from == ip).count() >= MAX_PENDING_PER_IP
        {
            anyhow::bail!("too many clients waiting");
        }
        pending.insert(id, (tx, ip));
    }
    let picked = async {
        announce.send((id, peer)).await.ok()?;
        tokio::time::timeout(PICKUP, rx).await.ok()?.ok()
    };
    let work = picked.await;
    shared.pending.lock().unwrap().remove(&id);
    let work = work.context("the server did not pick up the connection")?;
    let (mut io, mut work) = (Counted(io), Counted(work));
    tokio::io::copy_bidirectional(&mut io, &mut work).await?;
    Ok(())
}

async fn link<S>(
    tls: S,
    shared: &Shared,
    secret: &str,
    slot: LinkSlot<'_>,
    counted: &Slot,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    let mut reader = BufReader::new(tls);
    let mut line = String::new();
    tokio::time::timeout(PICKUP, (&mut reader).take(256).read_line(&mut line))
        .await
        .context("link authentication timed out")??;
    let mut words = line.split_whitespace();
    let (kind, given) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
    if !constant_time_eq(given.as_bytes(), secret.as_bytes()) {
        anyhow::bail!("wrong helper secret");
    }
    drop(slot);
    counted.release();
    match kind {
        "WORK" => {
            let id: u64 = words
                .next()
                .and_then(|w| w.parse().ok())
                .context("malformed WORK")?;
            let waiting = shared.pending.lock().unwrap().remove(&id);
            if let Some((tx, _)) = waiting {
                // Bytes the server sent early stay in the reader's buffer
                let _ = tx.send(Box::new(reader));
            }
            Ok(())
        }
        "CTRL" => {
            let (tx, mut rx) = mpsc::channel(64);
            *shared.link.lock().unwrap() = Some(tx.clone());
            shared.linked.store(true, Ordering::Relaxed);
            tracing::info!("helper: server linked");
            let (r, mut w) = tokio::io::split(reader);
            let mut lines = BufReader::new(r).lines();
            let mut ping = tokio::time::interval(PING);
            let mut last_heard = tokio::time::Instant::now();
            let result: Result<()> = loop {
                tokio::select! {
                    Some((id, peer)) = rx.recv() => {
                        if let Err(e) = w.write_all(format!("OPEN {id} {peer}\n").as_bytes()).await {
                            break Err(e.into());
                        }
                    }
                    l = lines.next_line() => match l {
                        Ok(Some(_)) => last_heard = tokio::time::Instant::now(),
                        Ok(None) => break Ok(()),
                        Err(e) => break Err(e.into()),
                    },
                    _ = ping.tick() => {
                        if last_heard.elapsed() > PING * 3 {
                            break Err(anyhow::anyhow!("link went silent"));
                        }
                        if let Err(e) = w.write_all(b"PING\n").await {
                            break Err(e.into());
                        }
                    }
                }
            };
            let mut link = shared.link.lock().unwrap();
            // A newer link may have replaced this one already
            if link.as_ref().is_some_and(|l| l.same_channel(&tx)) {
                *link = None;
                shared.linked.store(false, Ordering::Relaxed);
                tracing::info!("helper: server link closed");
            }
            result
        }
        _ => anyhow::bail!("unknown request"),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpStream;

    #[test]
    fn unauthenticated_links_are_capped_per_address() {
        let shared = Shared::default();
        let a: std::net::IpAddr = "192.0.2.1".parse().unwrap();
        let b: std::net::IpAddr = "192.0.2.2".parse().unwrap();
        let held: Vec<_> = (0..MAX_UNAUTHENTICATED_LINKS_PER_IP)
            .map(|_| LinkSlot::take(&shared, a).unwrap())
            .collect();
        assert!(
            LinkSlot::take(&shared, a).is_none(),
            "one address is capped"
        );
        assert!(
            LinkSlot::take(&shared, b).is_some(),
            "another still gets in"
        );
        drop(held);
        assert!(LinkSlot::take(&shared, a).is_some(), "slots come back");
        assert!(shared.unauthenticated_links.lock().unwrap().is_empty());
        // An IPv6 host owns its /64, so new addresses in it share the cap
        let v6 = |i: u16| {
            crate::net::same_network(std::net::IpAddr::from([0x2001, 0xdb8, 0, 0, 0, 0, 0, i]))
        };
        let held: Vec<_> = (0..MAX_UNAUTHENTICATED_LINKS_PER_IP)
            .map(|i| LinkSlot::take(&shared, v6(i as u16)).unwrap())
            .collect();
        assert!(LinkSlot::take(&shared, v6(999)).is_none());
        drop(held);
    }

    #[tokio::test]
    async fn one_address_cannot_fill_the_pickup_pool() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let shared = Arc::new(Shared::default());
        let (tx, mut announced) = mpsc::channel(1024);
        *shared.link.lock().unwrap() = Some(tx);
        let acceptor = tokio_rustls::TlsAcceptor::from(
            crate::tls::self_signed(
                &std::env::temp_dir().join(format!("retail-helper-test-{}", std::process::id())),
            )
            .unwrap()
            .0,
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let mut clients = Vec::new();
        for _ in 0..MAX_PENDING_PER_IP + 4 {
            let mut c = TcpStream::connect(addr).await.unwrap();
            tokio::io::AsyncWriteExt::write_all(&mut c, b"GET / HTTP/1.1\r\n\r\n")
                .await
                .unwrap();
            clients.push(c);
            let (tcp, peer) = l.accept().await.unwrap();
            let (shared, acceptor) = (shared.clone(), acceptor.clone());
            tokio::spawn(async move {
                handle(
                    Box::new(tcp),
                    Slot::default(),
                    peer,
                    &shared,
                    &acceptor,
                    "s",
                )
                .await
            });
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(shared.pending.lock().unwrap().len(), MAX_PENDING_PER_IP);
        let mut n = 0;
        while announced.try_recv().is_ok() {
            n += 1;
        }
        assert_eq!(n, MAX_PENDING_PER_IP);
    }
}
