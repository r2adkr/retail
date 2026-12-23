//! Two engines in one process, joined by real UDP sockets on loopback. Their
//! TUN devices are socket pairs, so this needs no privileges.
//!
//! `cargo test --release -p retail-daemon sim::bench -- --ignored --nocapture`
//! measures throughput, latency and CPU per packet.

use super::*;
use std::os::fd::{FromRawFd, IntoRawFd};
use std::os::unix::net::UnixDatagram;

/// macOS puts the address family in front of each packet
const HEAD: usize = 4;
const NET: Ipv4Addr = Ipv4Addr::new(10, 99, 0, 0);

fn addr(n: u8) -> Ipv4Addr {
    Ipv4Addr::from(u32::from(NET) + u32::from(n))
}

struct Side {
    engine: Arc<Engine>,
    /// The system's end of the TUN device
    app: UnixDatagram,
    stop: watch::Sender<bool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Side {
    fn new(n: u8) -> Self {
        let (app, dev) = UnixDatagram::pair().unwrap();
        for s in [&app, &dev] {
            let s = socket2::SockRef::from(s);
            let _ = s.set_recv_buffer_size(4 << 20);
            let _ = s.set_send_buffer_size(4 << 20);
        }
        app.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        // SAFETY: an open descriptor whose ownership passes to the device
        let tun = unsafe { Tun::from_raw_fd(dev.into_raw_fd()) };
        Self::with(n, app, Some(tun))
    }

    /// Without a `tun`, a real one, which needs root
    fn with(n: u8, app: UnixDatagram, tun: Option<Tun>) -> Self {
        let cfg = EngineConfig {
            private_key: StaticSecret::from([n; 32]),
            ip: addr(n),
            prefix_len: 24,
            listen_port: 0,
            tun_name: None,
            memory_limit_mb: None,
        };
        let tun = tun.unwrap_or_else(|| Engine::open_tun(&cfg).unwrap());
        let engine = Arc::new(Engine::with_tun(cfg, tun).unwrap());
        let (stop, stopped) = watch::channel(false);
        let threads = engine
            .data_plane_tasks()
            .into_iter()
            .map(|(_, fut)| {
                let mut stopped = stopped.clone();
                std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_time()
                        .build()
                        .unwrap();
                    rt.block_on(async {
                        tokio::select! { _ = fut => {}, _ = stopped.wait_for(|s| *s) => {} }
                    });
                })
            })
            .collect();
        tokio::spawn(engine.clone().timer_loop());
        Side {
            engine,
            app,
            stop,
            threads,
        }
    }

    fn node(&self, n: u8) -> Node {
        serde_json::from_value(serde_json::json!({
            "id": n, "hostname": format!("n{n}"), "os": "test",
            "node_key": Key(self.engine.public.to_bytes()), "ip": addr(n),
            "endpoints": [format!("127.0.0.1:{}", self.engine.listen_port)], "online": true,
        }))
        .unwrap()
    }

    fn meet(&self, me: Node, peer: Node) {
        self.engine.apply_netmap(
            serde_json::from_value(serde_json::json!({
                "self_node": me, "mesh_cidr": "10.99.0.0/24", "peers": [peer],
                "stun_servers": ["127.0.0.1:9"],
            }))
            .unwrap(),
        );
    }
}

impl Drop for Side {
    fn drop(&mut self) {
        self.stop.send_replace(true);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// A UDP packet with `seq` as its payload's first bytes
fn packet(from: u8, to: u8, seq: u64, len: usize) -> Vec<u8> {
    let mut p = vec![0u8; HEAD + len];
    p[3] = libc::AF_INET as u8;
    let ip = &mut p[HEAD..];
    ip[0] = 0x45;
    ip[2..4].copy_from_slice(&(len as u16).to_be_bytes());
    ip[8] = 64;
    ip[9] = 17;
    ip[12..16].copy_from_slice(&addr(from).octets());
    ip[16..20].copy_from_slice(&addr(to).octets());
    ip[20..22].copy_from_slice(&5000u16.to_be_bytes());
    ip[22..24].copy_from_slice(&5001u16.to_be_bytes());
    ip[24..26].copy_from_slice(&((len - 20) as u16).to_be_bytes());
    ip[28..36].copy_from_slice(&seq.to_be_bytes());
    p
}

fn seq(p: &[u8]) -> u64 {
    u64::from_be_bytes(p[HEAD + 28..HEAD + 36].try_into().unwrap())
}

/// The packet with this number, skipping what came before it
fn wait_for(app: &UnixDatagram, want: u64, within: Duration) -> bool {
    let mut buf = [0u8; 2048];
    let t = Instant::now();
    while t.elapsed() < within {
        if let Ok(n) = app.recv(&mut buf)
            && n >= HEAD + 36
            && seq(&buf) == want
        {
            return true;
        }
    }
    false
}

/// Two devices that have exchanged a packet
fn pair() -> (Side, Side) {
    let (a, b) = (Side::new(1), Side::new(2));
    a.meet(a.node(1), b.node(2));
    b.meet(b.node(2), a.node(1));
    a.app.send(&packet(1, 2, u64::MAX, 100)).unwrap();
    assert!(
        wait_for(&b.app, u64::MAX, Duration::from_secs(8)),
        "no tunnel"
    );
    (a, b)
}

fn cpu() -> Duration {
    // SAFETY: an all-zero rusage is valid, and getrusage fills it in
    let u = unsafe {
        let mut u: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut u);
        u
    };
    let d = |t: libc::timeval| {
        Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
    };
    d(u.ru_utime) + d(u.ru_stime)
}

/// Sends for `time` with at most `window` packets on the way, as TCP would.
/// Returns (delivered, lost, CPU per delivered packet).
fn stream(a: &Side, b: &Side, window: u64, time: Duration) -> (u64, u64, Duration) {
    let newest = AtomicU64::new(0);
    let done = AtomicBool::new(false);
    let c0 = cpu();
    let (sent, got) = std::thread::scope(|s| {
        let rx = s.spawn(|| {
            let mut buf = [0u8; 2048];
            let mut got = 0u64;
            loop {
                match b.app.recv(&mut buf) {
                    Ok(n) if n >= HEAD + 36 => {
                        got += 1;
                        newest.fetch_max(seq(&buf), Ordering::Relaxed);
                    }
                    Ok(_) => {}
                    Err(_) if done.load(Ordering::Relaxed) => return got,
                    Err(_) => {}
                }
            }
        });
        let (t0, mut n, mut p) = (Instant::now(), 0u64, packet(1, 2, 0, 1280));
        let mut stuck = Instant::now();
        while t0.elapsed() < time {
            if n - newest.load(Ordering::Relaxed).min(n) >= window {
                // Everything on the way was lost: go on, as a retransmit would
                if stuck.elapsed() > Duration::from_millis(50) {
                    newest.store(n, Ordering::Relaxed);
                }
                std::thread::yield_now();
                continue;
            }
            stuck = Instant::now();
            p[HEAD + 28..HEAD + 36].copy_from_slice(&(n + 1).to_be_bytes());
            if a.app.send(&p).is_ok() {
                n += 1;
            }
        }
        done.store(true, Ordering::Relaxed);
        (n, rx.join().unwrap())
    });
    (
        got,
        sent.saturating_sub(got),
        (cpu() - c0) / got.max(1) as u32,
    )
}

fn round_trips(a: &Side, b: &Side, n: usize) -> (Duration, Duration) {
    let mut took = Vec::with_capacity(n);
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut buf = [0u8; 2048];
            for _ in 0..n {
                let Ok(_) = b.app.recv(&mut buf) else { return };
                let _ = b.app.send(&packet(2, 1, seq(&buf), 200));
            }
        });
        for i in 0..n as u64 {
            let t = Instant::now();
            a.app.send(&packet(1, 2, i + 1, 200)).unwrap();
            if wait_for(&a.app, i + 1, Duration::from_millis(400)) {
                took.push(t.elapsed());
            }
        }
    });
    took.sort();
    (took[took.len() / 2], took[took.len() * 99 / 100])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn packets_cross_in_order() {
    let (a, b) = pair();
    tokio::task::block_in_place(|| {
        for i in 1..=300u64 {
            a.app.send(&packet(1, 2, i, 1280)).unwrap();
        }
        let mut buf = [0u8; 2048];
        for want in 1..=300u64 {
            let n = b.app.recv(&mut buf).unwrap();
            assert_eq!((n, seq(&buf)), (HEAD + 1280, want));
        }
    });
}

/// Greeting a peer gives a new session at once, since it may have let the old
/// one expire while this device slept
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_greeting_brings_a_new_session() {
    let (a, b) = pair();
    let peer = a.engine.peers.read().unwrap().by_ip[&addr(2)].clone();
    let age = || {
        peer.tunn
            .lock()
            .unwrap()
            .time_since_last_handshake()
            .unwrap()
    };
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(age() >= Duration::from_secs(1));
    a.engine.greet_peers(Instant::now(), false);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(age() < Duration::from_secs(1), "still the old session");
    tokio::task::block_in_place(|| {
        a.app.send(&packet(1, 2, 7, 200)).unwrap();
        assert!(wait_for(&b.app, 7, Duration::from_secs(2)));
    });
}

/// A device switched off while data went to it is offline, with nothing left
/// of its last minute, rather than "Relay" with that minute's jitter
#[tokio::test]
async fn a_device_switched_off_shows_as_offline() {
    let a = Side::new(1);
    // Known from the server only: nothing answers at its address
    let mut b: Node = serde_json::from_value(serde_json::json!({
        "id": 2, "hostname": "n2", "os": "test", "node_key": Key([7; 32]),
        "ip": addr(2), "endpoints": ["127.0.0.1:9"], "online": true,
    }))
    .unwrap();
    a.meet(a.node(1), b.clone());
    let seen = || {
        let p = a.engine.peer_status().remove(0);
        (p.online, p.path, p.rtt_ms, p.rtt_history.len())
    };

    // Reached directly and measured, then lost while sending, as
    // `check_liveness` leaves it
    let peer = a.engine.peers.read().unwrap().by_ip[&addr(2)].clone();
    {
        let mut info = peer.info.lock().unwrap();
        let now = Instant::now();
        let nonce = info.ping.due(100_000, now).unwrap();
        info.ping.answered(nonce, now + Duration::from_millis(20));
        info.endpoint = Some("127.0.0.1:9".parse().unwrap());
        info.last_rx = None;
        info.needs_proof = true;
    }
    // Still online for the server: through the relay, until it says otherwise
    assert_eq!(seen(), (true, Some("relay".into()), Some(20), 1));
    b.online = false;
    a.meet(a.node(1), b.clone());
    assert_eq!(seen(), (false, None, None, 0));

    // Back on: what was measured before does not count
    b.online = true;
    a.meet(a.node(1), b);
    assert_eq!(seen(), (true, Some("relay".into()), None, 0));
}

/// After sleep the control connection is kept if the server answers and
/// replaced within seconds if not
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_doubted_control_connection_is_checked() {
    use futures_util::StreamExt;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::protocol::Role;
    let side = Side::new(3);
    let mut relay_out = side.engine.take_relay_out().unwrap();
    for alive in [true, false] {
        let (near, far) = tokio::io::duplex(1 << 16);
        let ws = WebSocketStream::from_raw_socket(near, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(far, Role::Server, None).await;
        // Reading answers pings; a dead server only holds the connection open
        let server = tokio::spawn(async move {
            while alive && server.next().await.is_some() {}
            std::future::pending::<()>().await;
        });
        side.engine.control_check.notify_one();
        let key = Key(side.engine.public.to_bytes());
        let session = crate::control::session(&side.engine, ws, key, &mut relay_out);
        let ended = tokio::time::timeout(Duration::from_secs(6), session).await;
        assert_eq!(ended.is_err(), alive);
        server.abort();
    }
}

/// TCP, UDP and ping from one device to the internet through another one's
/// real TUN device and network stack
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs root and the internet"]
async fn system_exit_reaches_the_internet() {
    use crate::forward::{checksum, ipv4_packets, l4_checksum, udp_datagram};
    use std::net::SocketAddrV4;

    const WEB: Ipv4Addr = Ipv4Addr::new(1, 1, 1, 1);
    let a = Side::new(1);
    let b = Side::with(2, UnixDatagram::unbound().unwrap(), None);
    let mut exit = b.node(2);
    exit.exit_node = true;
    a.meet(a.node(1), exit);
    b.meet(b.node(2), a.node(1));
    a.engine
        .set_exit_node(Some(Key(b.engine.public.to_bytes())));
    b.engine.set_advertise_exit(true);
    b.engine.set_userspace_forwarding(true).unwrap();

    let send = |dst: Ipv4Addr, proto: u8, l4: &[u8]| {
        for ip in ipv4_packets(addr(1), dst, proto, 7, l4) {
            let mut p = vec![0, 0, 0, libc::AF_INET as u8];
            p.extend_from_slice(&ip);
            a.app.send(&p).unwrap();
        }
    };
    // The transport part of the next answer of this kind, checksums verified
    let answer = |proto: u8, within: Duration| -> Option<Vec<u8>> {
        let mut buf = [0u8; 4096];
        let t = Instant::now();
        while t.elapsed() < within {
            let Ok(n) = a.app.recv(&mut buf) else {
                continue;
            };
            let p = &buf[HEAD..n];
            if p[9] == proto && p[12..16] == WEB.octets() && p[16..20] == addr(1).octets() {
                let l4 = &p[(p[0] & 15) as usize * 4..];
                if proto != 1 {
                    assert_eq!(l4_checksum(WEB, addr(1), proto, l4), 0, "bad checksum");
                }
                return Some(l4.to_vec());
            }
        }
        None
    };
    let segment = |flags: u8, seq: u32, ack: u32, data: &[u8]| {
        let mut t = vec![0u8; 20];
        t[..2].copy_from_slice(&40000u16.to_be_bytes());
        t[2..4].copy_from_slice(&80u16.to_be_bytes());
        t[4..8].copy_from_slice(&seq.to_be_bytes());
        t[8..12].copy_from_slice(&ack.to_be_bytes());
        t[12] = 5 << 4;
        t[13] = flags;
        t[14..16].copy_from_slice(&60000u16.to_be_bytes());
        t.extend_from_slice(data);
        let sum = l4_checksum(addr(1), WEB, 6, &t);
        t[16..18].copy_from_slice(&sum.to_be_bytes());
        t
    };
    tokio::task::block_in_place(|| {
        // A name lookup; retried, as the first one also brings the tunnel up
        let mut query = vec![0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        query.extend_from_slice(b"\x03one\x03one\x03one\x03one\0\0\x01\0\x01");
        let query = udp_datagram(
            SocketAddrV4::new(addr(1), 40001),
            SocketAddrV4::new(WEB, 53),
            &query,
        );
        let reply = (0..4)
            .find_map(|_| {
                send(WEB, 17, &query);
                answer(17, Duration::from_secs(3))
            })
            .expect("no answer over UDP");
        assert_eq!(reply[8..10], [0x12, 0x34]);

        send(WEB, 6, &segment(0x02, 1000, 0, &[]));
        let syn = answer(6, Duration::from_secs(8)).expect("no answer to a TCP SYN");
        assert_eq!(syn[13] & 0x17, 0x12, "refused");
        let theirs = u32::from_be_bytes(syn[4..8].try_into().unwrap()).wrapping_add(1);
        send(
            WEB,
            6,
            &segment(
                0x18,
                1001,
                theirs,
                b"GET / HTTP/1.1\r\nHost: 1.1.1.1\r\nConnection: close\r\n\r\n",
            ),
        );
        let page = (0..20)
            .filter_map(|_| answer(6, Duration::from_secs(1)))
            .find_map(|t| {
                let data = t[(t[12] >> 4) as usize * 4..].to_vec();
                (!data.is_empty()).then_some(data)
            })
            .expect("no data over TCP");
        assert!(page.starts_with(b"HTTP/1.1 "));

        // Some networks drop pings, so this one only reports
        let mut ping = vec![8, 0, 0, 0, 0, 9, 0, 1, b'h', b'i'];
        let sum = checksum(&ping, 0);
        ping[2..4].copy_from_slice(&sum.to_be_bytes());
        send(WEB, 1, &ping);
        let pong = answer(1, Duration::from_secs(4));
        println!(
            "TCP and UDP work; ping {}",
            if pong.is_some() {
                "works"
            } else {
                "got no answer"
            }
        );
    });
    b.engine.set_userspace_forwarding(false).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a benchmark"]
async fn bench() {
    let (a, b) = pair();
    tokio::task::block_in_place(|| {
        for window in [64, 512, 1024] {
            for _ in 0..3 {
                let t = Duration::from_secs(2);
                let (got, lost, cpu) = stream(&a, &b, window, t);
                println!(
                    "window {window:>4}: {:>6.0} Mbit/s, lost {lost} of {}, {cpu:?} CPU per packet",
                    got as f64 * 1280.0 * 8.0 / t.as_secs_f64() / 1e6,
                    got + lost,
                );
            }
        }
        for _ in 0..3 {
            let (median, p99) = round_trips(&a, &b, 5000);
            println!("round trip: median {median:?}, 99% {p99:?}");
        }
        for (n, s) in [("sender", &a), ("receiver", &b)] {
            println!("{n}: {:?}", s.engine.stats.take_line());
        }
    });
}

/// A phone with a plain WireGuard app: standard WireGuard over its own
/// socket, knowing nothing but the key and address of one device
struct Phone {
    tunn: Tunn,
    udp: std::net::UdpSocket,
    hub: SocketAddr,
}

impl Phone {
    const N: u8 = 3;

    fn new(hub: &Side) -> Self {
        // Set up from nothing but what the phone scans
        let config = crate::host::wireguard_config(
            &StaticSecret::from([Self::N; 32]),
            addr(Self::N),
            Key(hub.engine.public.to_bytes()),
            "10.99.0.0/24".parse().unwrap(),
            &format!("127.0.0.1:{}", hub.engine.listen_port),
        );
        let value = |name: &str| {
            let line = config.lines().find_map(|l| l.strip_prefix(name));
            line.unwrap().trim_start_matches(" = ").to_string()
        };
        assert_eq!(value("Address"), "10.99.0.3/32");
        assert_eq!(value("AllowedIPs"), "10.99.0.0/24");
        let key = |name| Key::from_base64(&value(name)).unwrap().0;
        let private = StaticSecret::from(key("PrivateKey"));
        let public = PublicKey::from(key("PublicKey"));
        let keepalive = value("PersistentKeepalive").parse().unwrap();
        Phone {
            tunn: Tunn::new(private, public, None, Some(keepalive), 7, None),
            udp: Self::socket(),
            hub: value("Endpoint").parse().unwrap(),
        }
    }

    fn socket() -> std::net::UdpSocket {
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        udp.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        udp
    }

    fn key() -> Key {
        Key(PublicKey::from(&StaticSecret::from([Self::N; 32])).to_bytes())
    }

    fn node(via: &Side, takes: serde_json::Value) -> Node {
        serde_json::from_value(serde_json::json!({
            "id": Self::N, "hostname": "phone", "os": "wireguard",
            "node_key": Self::key(), "ip": addr(Self::N), "endpoints": [], "online": true,
            "via": Key(via.engine.public.to_bytes()), "takes": takes,
        }))
        .unwrap()
    }

    fn send(&mut self, packet: &[u8]) {
        let mut out = [0u8; 2048];
        if let TunnResult::WriteToNetwork(d) = self.tunn.encapsulate(&packet[HEAD..], &mut out) {
            self.udp.send_to(d, self.hub).unwrap();
        }
    }

    /// Whether the packet with this number comes in, answering handshakes
    /// meanwhile
    fn gets(&mut self, want: u64, within: Duration) -> bool {
        let t = Instant::now();
        let (mut d, mut out) = ([0u8; 2048], [0u8; 2048]);
        while t.elapsed() < within {
            let Ok(n) = self.udp.recv(&mut d) else {
                continue;
            };
            let mut r = self.tunn.decapsulate(None, &d[..n], &mut out);
            while let TunnResult::WriteToNetwork(d) = r {
                self.udp.send_to(d, self.hub).unwrap();
                r = self.tunn.decapsulate(None, &[], &mut out);
            }
            if let TunnResult::WriteToTunnelV4(p, _) = r
                && p.len() >= 36
                && p[28..36] == want.to_be_bytes()
            {
                return true;
            }
        }
        false
    }
}

/// What answers `packet(to, from, …)`
fn answer(from: u8, to: u8, seq: u64) -> Vec<u8> {
    let mut p = packet(from, to, seq, 100);
    p[HEAD + 20..HEAD + 22].copy_from_slice(&5001u16.to_be_bytes());
    p[HEAD + 22..HEAD + 24].copy_from_slice(&5000u16.to_be_bytes());
    p
}

impl Side {
    fn know(&self, me: Node, peers: &[Node]) {
        self.engine.apply_netmap(
            serde_json::from_value(serde_json::json!({
                "self_node": me, "mesh_cidr": "10.99.0.0/24", "peers": peers,
                "stun_servers": ["127.0.0.1:9"],
            }))
            .unwrap(),
        );
    }
}

/// `hub` hosts the network, `b` is another device, and the phone reaches
/// both through the hub
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plain_wireguard_app_reaches_every_device_through_the_hub() {
    let (hub, b) = pair();
    let all = serde_json::json!({ "kind": "all" });
    let everyone =
        serde_json::json!([{ "ip": addr(1), "accept": all }, { "ip": addr(2), "accept": all }]);
    let phone_node = Phone::node(&hub, everyone);
    hub.know(hub.node(1), &[b.node(2), phone_node.clone()]);
    b.know(b.node(2), &[hub.node(1), phone_node.clone()]);
    let long = Duration::from_secs(8);
    let short = Duration::from_millis(700);
    let mut phone = Phone::new(&hub);
    assert!(hub.engine.plain_online().is_empty());

    tokio::task::block_in_place(|| {
        // With the hub, whichever way the first packet goes
        phone.send(&packet(3, 1, 1, 100));
        assert!(phone.gets(u64::MAX, short) || wait_for(&hub.app, 1, long));
        phone.send(&packet(3, 1, 2, 1280));
        assert!(wait_for(&hub.app, 2, long), "phone to hub");
        hub.app.send(&packet(1, 3, 3, 1280)).unwrap();
        assert!(phone.gets(3, long), "hub to phone");
        // With the other device, through the hub
        phone.send(&packet(3, 2, 4, 1280));
        assert!(wait_for(&b.app, 4, long), "phone to device");
        b.app.send(&packet(2, 3, 5, 1280)).unwrap();
        assert!(phone.gets(5, long), "device to phone");
        // Only its own address and the network
        phone.send(&packet(9, 2, 6, 100));
        phone.send(&packet(3, 8, 6, 100));
        assert!(!wait_for(&b.app, 6, short), "a made-up address got through");

        // On another network now
        phone.udp = Phone::socket();
        phone.send(&packet(3, 2, 7, 100));
        assert!(wait_for(&b.app, 7, long), "after moving");
        b.app.send(&packet(2, 3, 8, 100)).unwrap();
        assert!(phone.gets(8, long), "back, after moving");
    });
    assert_eq!(hub.engine.plain_online(), vec![Phone::key()]);
    let seen = |s: &Side| {
        let peers = s.engine.peer_status();
        let p = peers.into_iter().find(|p| p.wireguard).unwrap();
        (p.hostname, p.online, p.endpoint.is_some(), p.relay_via)
    };
    assert_eq!(seen(&hub), ("phone".into(), true, true, None));
    assert_eq!(
        seen(&b),
        ("phone".into(), true, false, Some("n1".to_string()))
    );
    assert!(b.engine.find_peer("phone").is_err());

    // The phone takes only answers from the device now, which the hub sees to
    let replies = serde_json::json!({ "kind": "ports", "ports": [] });
    let takes =
        serde_json::json!([{ "ip": addr(1), "accept": all }, { "ip": addr(2), "accept": replies }]);
    hub.know(hub.node(1), &[b.node(2), Phone::node(&hub, takes)]);
    tokio::task::block_in_place(|| {
        b.app.send(&packet(2, 3, 9, 100)).unwrap();
        assert!(!phone.gets(9, short), "against the phone's rules");
        phone.send(&packet(3, 2, 10, 100));
        assert!(wait_for(&b.app, 10, long));
        b.app.send(&answer(2, 3, 11)).unwrap();
        assert!(phone.gets(11, long), "an answer");
    });

    // The device takes nothing from the phone but answers
    let mut quiet = phone_node.clone();
    quiet.accept = serde_json::from_value(replies).unwrap();
    let open = Phone::node(
        &hub,
        serde_json::json!([{ "ip": addr(1), "accept": all }, { "ip": addr(2), "accept": all }]),
    );
    hub.know(hub.node(1), &[b.node(2), open]);
    b.know(b.node(2), &[hub.node(1), quiet]);
    tokio::task::block_in_place(|| {
        phone.send(&packet(3, 2, 12, 100));
        assert!(!wait_for(&b.app, 12, short), "against the device's rules");
        b.app.send(&packet(2, 3, 13, 100)).unwrap();
        assert!(phone.gets(13, long));
        phone.send(&answer(3, 2, 14));
        assert!(wait_for(&b.app, 14, long), "an answer");
    });

    // Removed from the network
    b.know(b.node(2), &[hub.node(1)]);
    hub.know(hub.node(1), &[b.node(2)]);
    tokio::task::block_in_place(|| {
        phone.send(&packet(3, 1, 15, 100));
        assert!(!wait_for(&hub.app, 15, short), "after its removal");
    });
}
