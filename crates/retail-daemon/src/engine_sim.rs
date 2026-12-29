//! Two engines in one process, joined by real UDP sockets on loopback. Their
//! TUN devices are socket pairs, so this needs no privileges.
//!
//! `cargo test --release -p retail-daemon sim::bench -- --ignored --nocapture`
//! measures throughput, latency and CPU per packet; with `RETAIL_BENCH_BUSY=40`
//! only a stream's latency, beside that many programs that want the CPU.

use super::*;
use std::os::fd::{FromRawFd, IntoRawFd};
use std::os::unix::net::UnixDatagram;

/// macOS puts the address family in front of each packet
const HEAD: usize = 4;
const NET: Ipv4Addr = Ipv4Addr::new(10, 99, 0, 0);

pub fn addr(n: u8) -> Ipv4Addr {
    Ipv4Addr::from(u32::from(NET) + u32::from(n))
}

pub struct Side {
    pub engine: Arc<Engine>,
    /// The system's end of the TUN device
    app: UnixDatagram,
    stop: watch::Sender<bool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Side {
    pub fn new(n: u8) -> Self {
        Self::keyed(n, n)
    }

    pub fn keyed(n: u8, key: u8) -> Self {
        let (app, dev) = UnixDatagram::pair().unwrap();
        for s in [&app, &dev] {
            let s = socket2::SockRef::from(s);
            let _ = s.set_recv_buffer_size(4 << 20);
            let _ = s.set_send_buffer_size(4 << 20);
        }
        app.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let own = Reactors::new().unwrap();
        let tun = {
            let _in = own.as_ref().map(|r| r.tun.enter());
            // SAFETY: an open descriptor whose ownership passes to the device
            unsafe { Tun::from_raw_fd(dev.into_raw_fd()) }
        };
        Self::with(n, key, app, Some((tun, own)))
    }

    /// Without a `tun`, a real one, which needs root
    fn with(n: u8, key: u8, app: UnixDatagram, tun: Option<(Tun, Option<Reactors>)>) -> Self {
        let cfg = EngineConfig {
            private_key: StaticSecret::from([key; 32]),
            ip: addr(n),
            prefix_len: 24,
            listen_port: 0,
            tun_name: None,
            memory_limit_mb: None,
        };
        let engine = Arc::new(match tun {
            Some((tun, own)) => Engine::with_tun(cfg, tun, own).unwrap(),
            None => Engine::open(cfg).unwrap(),
        });
        let (stop, stopped) = watch::channel(false);
        let threads = engine
            .data_plane_tasks()
            .into_iter()
            .map(|mut stage| {
                let mut stopped = stopped.clone();
                std::thread::spawn(move || {
                    let rt = stage.prepare().unwrap();
                    rt.block_on(async {
                        tokio::select! { _ = stage.task => {}, _ = stopped.wait_for(|s| *s) => {} }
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

    pub fn node(&self, n: u8) -> Node {
        serde_json::from_value(serde_json::json!({
            "id": n, "hostname": format!("n{n}"), "os": "test",
            "node_key": Key(self.engine.public.to_bytes()), "ip": addr(n),
            "endpoints": [format!("127.0.0.1:{}", self.engine.listen_port)], "online": true,
        }))
        .unwrap()
    }

    fn meet(&self, me: Node, peer: Node) {
        self.netmap(me, &[peer]);
    }

    /// An app on this device sends the packet
    pub fn sends(&self, from: u8, to: u8, seq: u64) {
        self.app.send(&packet(from, to, seq, 100)).unwrap();
    }

    /// Whether the packet arrives at this device's system
    pub fn gets(&self, seq: u64, within: Duration) -> bool {
        tokio::task::block_in_place(|| wait_for(&self.app, seq, within))
    }

    /// A netmap without anyone else
    fn leave(&self, me: Node) {
        self.netmap(me, &[]);
    }

    pub fn netmap(&self, me: Node, peers: &[Node]) {
        self.engine.apply_netmap(
            serde_json::from_value(serde_json::json!({
                "self_node": me, "mesh_cidr": "10.99.0.0/24", "peers": peers,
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
        wait_for(&b.app, u64::MAX, Duration::from_secs(30)),
        "no tunnel"
    );
    (a, b)
}

/// What only looks like a tunnel's packets, longer than any of them, stops
/// nothing: neither from a stranger nor in another device's relay frame
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_junk_stops_nothing() {
    let (a, b) = tokio::task::block_in_place(pair);
    let junk = |session: u32| {
        let mut d = vec![0; 1600];
        d[0] = 4;
        d[4..8].copy_from_slice(&session.to_le_bytes());
        d
    };
    let stranger = "203.0.113.7:9999".parse().unwrap();
    let mut got = RxBatch::new();
    // Every number a session of the first two devices can have
    for session in 256..768 {
        let d = junk(session);
        let one = std::iter::once(&d[..]);
        b.engine.receive_run(one, Src::Udp(stranger), &mut got);
        let mut frame = Vec::new();
        retail_proto::relay::begin(&Key(a.engine.public.to_bytes()), &mut frame);
        assert!(retail_proto::relay::push(&mut frame, &d));
        b.engine.receive_relay(&frame, &mut RelayRx::new()).await;
    }
    assert_eq!(got.len, 0);
    a.app.send(&packet(1, 2, 7, 100)).unwrap();
    assert!(tokio::task::block_in_place(|| {
        wait_for(&b.app, 7, Duration::from_secs(8))
    }));
}

/// How much longer the server's relay takes than the UDP line, as it does for
/// devices near each other
const RELAY_DETOUR: Duration = Duration::from_millis(30);

/// Joins two devices by what can fail: a UDP line that can be cut in either
/// direction, and the server's relay
struct Line {
    /// Nothing gets from the first to the second, and the other way
    cut: Arc<[AtomicBool; 2]>,
    over: Arc<AtomicBool>,
    relays: Vec<tokio::task::JoinHandle<()>>,
}

/// What a line does with a datagram of `n` bytes: when it arrives, `None` if
/// it is lost
type Carry = dyn FnMut(usize) -> Option<Instant> + Send;

/// 20 Mbit/s, and a router that lets up to 300 ms wait
fn narrow() -> Box<Carry> {
    let mut free = Instant::now();
    Box::new(move |n| {
        let now = Instant::now();
        free = free.max(now) + Duration::from_nanos(400) * n as u32;
        if free > now + Duration::from_millis(300) {
            free -= Duration::from_nanos(400) * n as u32;
            return None;
        }
        Some(free)
    })
}

impl Line {
    fn between(a: &Side, b: &Side) -> Self {
        Self::by(a, b, None)
    }

    /// `there`: how the way from the first to the second carries, at once
    /// unless given
    fn by(a: &Side, b: &Side, mut there: Option<Box<Carry>>) -> Self {
        let end = || Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
        // Each stands for the other device
        let (at_a, at_b) = (end(), end());
        let line = Line {
            cut: Default::default(),
            over: Default::default(),
            relays: vec![Self::relay(a, b), Self::relay(b, a)],
        };
        for (way, from, to, dst) in [(0, &at_a, &at_b, b), (1, &at_b, &at_a, a)] {
            let (from, to) = (from.clone(), to.clone());
            let (cut, over) = (line.cut.clone(), line.over.clone());
            let dst = ("127.0.0.1", dst.engine.listen_port);
            from.set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            let mut carry = if way == 0 { there.take() } else { None };
            let (later, waiting) = std::sync::mpsc::channel::<(Instant, Vec<u8>)>();
            if carry.is_some() {
                let to = to.clone();
                std::thread::spawn(move || {
                    for (at, d) in waiting {
                        std::thread::sleep(at.saturating_duration_since(Instant::now()));
                        let _ = to.send_to(&d, dst);
                    }
                });
            }
            std::thread::spawn(move || {
                let mut buf = [0u8; 2048];
                while !over.load(Ordering::Relaxed) {
                    let Ok(n) = from.recv(&mut buf) else { continue };
                    if cut[way].load(Ordering::Relaxed) {
                        continue;
                    }
                    let Some(carry) = &mut carry else {
                        let _ = to.send_to(&buf[..n], dst);
                        continue;
                    };
                    if let Some(at) = carry(n) {
                        let _ = later.send((at, buf[..n].to_vec()));
                    }
                }
            });
        }
        let node = |side: &Side, n, at: &std::net::UdpSocket| {
            let mut node = side.node(n);
            node.endpoints = vec![at.local_addr().unwrap()];
            node
        };
        a.meet(a.node(1), node(b, 2, &at_a));
        b.meet(b.node(2), node(a, 1, &at_b));
        line
    }

    fn relay(from: &Side, to: &Side) -> tokio::task::JoinHandle<()> {
        let mut out = from.engine.take_relay_out().unwrap();
        from.engine.control_connected.store(true, Ordering::Relaxed);
        let (key, to) = (from.engine.public.to_bytes(), to.engine.clone());
        let (tx, mut detour) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let send = async {
                while let Some(frame) = out.recv().await {
                    let _ = tx.send((Instant::now() + RELAY_DETOUR, frame));
                }
            };
            let deliver = async {
                let mut rx = RelayRx::new();
                while let Some((at, mut frame)) = detour.recv().await {
                    tokio::time::sleep_until(at.into()).await;
                    frame[..32].copy_from_slice(&key);
                    to.receive_relay(&frame, &mut rx).await;
                }
            };
            tokio::join!(send, deliver);
        })
    }

    fn cut(&self, there: bool, back: bool) {
        self.cut[0].store(there, Ordering::Relaxed);
        self.cut[1].store(back, Ordering::Relaxed);
    }
}

impl Drop for Line {
    fn drop(&mut self) {
        self.over.store(true, Ordering::Relaxed);
        self.relays.iter().for_each(|r| r.abort());
    }
}

/// The longest time without a packet at the second device while the first
/// sends one every 10 ms; `at` is told the time and may change the line
fn longest_gap(a: &Side, b: &Side, time: Duration, at: impl Fn(Duration) + Sync) -> Duration {
    let start = Instant::now();
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut n = 0;
            while start.elapsed() < time {
                n += 1;
                at(start.elapsed());
                let _ = a.app.send(&packet(1, 2, n, 600));
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let (mut last, mut longest) = (start, Duration::ZERO);
        let mut buf = [0u8; 2048];
        while start.elapsed() < time {
            if b.app.recv(&mut buf).is_ok() {
                longest = longest.max(last.elapsed());
                last = Instant::now();
            }
        }
        longest.max(last.elapsed())
    })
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

/// What the network's groups say about files and exit nodes takes effect with
/// the netmap that says so, on a peer that is connected already
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_permissions_follow_the_netmap() {
    let (a, b) = tokio::task::block_in_place(pair);
    a.engine.set_advertise_exit(true);
    let mut exit = a.node(1);
    exit.exit_node = true;
    b.meet(b.node(2), exit);
    b.engine.set_exit_node(Some(a.node(1).node_key));
    let mut guest = b.node(2);
    let through = |n: u64| {
        let mut p = packet(2, 1, n, 100);
        p[HEAD + 16..HEAD + 20].copy_from_slice(&[8, 8, 8, 8]);
        b.app.send(&p).unwrap();
        tokio::task::block_in_place(|| wait_for(&a.app, n, Duration::from_secs(1)))
    };
    let refused = || a.engine.peer_status().remove(0).refuses_files;
    assert!(through(1) && a.engine.takes_files_from(addr(2)) && !refused());
    assert!(!a.engine.is_own(addr(2)), "only if the server says so");
    // Who asks for a terminal is a guest's only on one of the own devices
    let is_guest = || a.engine.find_ssh_peer("n2").unwrap().guest;
    assert!(!is_guest());
    let mut me = a.node(1);
    me.own = true;
    a.meet(me.clone(), guest.clone());
    assert!(is_guest());
    let mut own = guest.clone();
    own.own = true;
    a.meet(me, own);
    assert!(a.engine.is_own(addr(2)) && !a.engine.is_own(addr(9)) && !is_guest());

    guest.no_exit = true;
    guest.no_files = true;
    guest.refuses_files = true;
    a.meet(a.node(1), guest.clone());
    assert!(!through(2) && !a.engine.takes_files_from(addr(2)) && refused());
    assert!(
        !a.engine.is_own(addr(2)),
        "and no longer when it left the group"
    );
    b.app.send(&packet(2, 1, 3, 100)).unwrap();
    let still = tokio::task::block_in_place(|| wait_for(&a.app, 3, Duration::from_secs(2)));
    assert!(still, "the device itself is still reached");

    guest.no_exit = false;
    a.meet(a.node(1), guest);
    assert!(through(4));
    assert!(!a.engine.takes_files_from(addr(9)), "not a peer");
}

/// Moved to a group that allows nothing, a device loses what it had open
/// here, although this device keeps sending into it
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn taking_access_away_ends_open_sessions() {
    let (a, mut b) = tokio::task::block_in_place(pair);
    let answer = |n: u64| {
        let mut p = packet(1, 2, n, 100);
        p[HEAD + 20..HEAD + 24].rotate_left(2);
        p
    };
    let send = |from: &Side, to: &Side, p: Vec<u8>, n: u64| {
        from.app.send(&p).unwrap();
        tokio::task::block_in_place(|| wait_for(&to.app, n, Duration::from_secs(1)))
    };
    assert!(send(&b, &a, packet(2, 1, 1, 100), 1));
    assert!(send(&a, &b, answer(2), 2));
    // At once, also if the two were apart for a while in between, and if it
    // joined again with a new key, at the address it had
    for round in 0..3 {
        if round > 0 {
            for (side, id) in [(&a, 1), (&b, 2)] {
                side.leave(side.node(id));
            }
            if round == 2 {
                b = tokio::task::block_in_place(|| Side::keyed(2, 77));
            }
            b.meet(b.node(2), a.node(1));
        }
        let mut guest = b.node(2);
        guest.accept = retail_proto::acl::Accept::Ports { ports: Vec::new() };
        a.meet(a.node(1), guest);
        for n in 0..3 {
            let (to, from) = (10 + 10 * round + n, 50 + 10 * round + n);
            assert!(send(&a, &b, answer(to), to));
            assert!(!send(&b, &a, packet(2, 1, from, 100), from));
        }
    }
}

/// A device that joined again elsewhere and the one that got its old address
/// each have what is theirs, in whatever order the netmap names them
#[tokio::test]
async fn an_address_that_changes_hands_brings_no_access() {
    let a = Side::new(1);
    let node = |key: u8, at: u8, accept: &str| -> Node {
        serde_json::from_value(serde_json::json!({
            "id": key, "hostname": format!("n{key}"), "os": "test", "node_key": Key([key; 32]),
            "ip": addr(at), "endpoints": [], "online": true,
            "accept": serde_json::from_str::<serde_json::Value>(accept).unwrap(),
        }))
        .unwrap()
    };
    let (all, none) = (r#"{"kind":"all"}"#, r#"{"kind":"ports","ports":[]}"#);
    for guest_first in [true, false] {
        a.meet(a.node(1), node(7, 2, all));
        let mut peers = [node(8, 2, none), node(7, 3, all)];
        if !guest_first {
            peers.reverse();
        }
        a.netmap(a.node(1), &peers);
        let restricted = |at| {
            a.engine.peers.read().unwrap().by_ip[&addr(at)]
                .filter
                .restricted()
        };
        assert!(restricted(2) && !restricted(3));
        a.leave(a.node(1));
    }
}

/// What the timer loop makes of a direct path, a tick of it at a time. The
/// clock is not waited for: what has happened is moved into the past.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_unanswered_path_is_taken_for_lost() {
    const TICK: Duration = Duration::from_millis(250);
    let (side, other) = (Side::new(3), Side::new(4));
    let here = other.engine.listen_port;
    let at = SocketAddr::from(([127, 0, 0, 1], here));
    let up = || {
        let peer = side.engine.new_peer(&other.node(4), vec![at]);
        peer.confirm_direct(at);
        peer
    };
    let pass = |peer: &Peer, d: Duration| {
        let mut i = peer.info.lock().unwrap();
        let i = &mut *i;
        for t in [
            &mut i.last_rx,
            &mut i.looked,
            &mut i.unanswered,
            &mut i.tx_at,
            &mut i.rx_at,
            &mut i.keepalive_at,
            &mut i.direct_since,
        ] {
            *t = t.map(|t| t - d);
        }
    };
    let mut sent = 0;
    // A tick in which this device sends, and hears an answer if there is one
    let mut tick = |peer: &Peer, sends: bool, answer: bool| {
        pass(peer, TICK);
        sent += u64::from(sends);
        if answer {
            pass(peer, TICK / 10);
            let _ = peer.mark_rx(Src::Udp(at), true);
        }
        peer.check_liveness(sent, 0) != Liveness::Lost
    };

    // Nothing is said for a while, and then something is
    let peer = up();
    assert!((0..60).all(|_| tick(&peer, false, false)));
    assert!(tick(&peer, true, false) && tick(&peer, false, true));
    assert!((0..60).all(|_| tick(&peer, false, false)));
    assert!(peer.is_fresh());
    // The answer is there before the next tick, each time
    let peer = up();
    for _ in 0..10 {
        assert!((0..40).all(|_| tick(&peer, false, false)));
        assert!(tick(&peer, true, true));
    }
    assert!(peer.is_fresh());
    // Data goes one way for long, and a word comes back every 2 s
    let peer = up();
    assert!((1..200).all(|n| tick(&peer, true, n % 8 == 0)));
    // It is lost: noticed 3 s after the first packet without an answer
    for quiet in [0, 60] {
        let peer = up();
        assert!((0..quiet).all(|_| tick(&peer, false, false)));
        let held = (0..100).take_while(|_| tick(&peer, true, false)).count();
        assert!((11..=13).contains(&held), "{quiet}: {held} ticks");
        assert!(!peer.is_fresh() && peer.lost_endpoint() == Some(at));
        // Heard from another address, it is asked there whether it hears this
        // device, and not trusted before
        let now = SocketAddr::from(([127, 0, 0, 1], 9));
        assert!(!peer.mark_rx(Src::Udp(now), true) && !peer.is_fresh());
        assert!(peer.candidates().contains(&now));
    }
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
    let gone = IpAddr::from([198, 51, 100, 7]);
    let here = IpAddr::from([127, 0, 0, 1]);
    #[derive(Clone, Copy, PartialEq)]
    enum Server {
        Answers,
        IsSilent,
        /// It has given this device up meanwhile
        Closes,
    }
    use Server::*;
    // The last: with more on its way than the line takes
    for (is, local, full) in [
        (Answers, Some(here), false),
        (IsSilent, None, false),
        (IsSilent, Some(here), false),
        (IsSilent, Some(gone), false),
        (Closes, Some(here), false),
        (IsSilent, Some(gone), true),
    ] {
        let alive = is == Answers;
        let (near, far) = tokio::io::duplex(1 << 16);
        let ws = WebSocketStream::from_raw_socket(near, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(far, Role::Server, None).await;
        // Reading answers pings; a dead server only holds the connection open
        let server = tokio::spawn(async move {
            if is == IsSilent {
                std::future::pending::<()>().await;
            }
            while let Some(heard) = server.next().await {
                if is == Closes && heard.unwrap().is_ping() {
                    return;
                }
            }
        });
        if !full {
            side.engine.control_check.notify_one();
        }
        let key = Key(side.engine.public.to_bytes());
        let session = crate::control::session(&side.engine, ws, local, key, &mut relay_out);
        // As when the next address comes up a little later
        let again = async {
            if full {
                tokio::time::sleep(Duration::from_millis(100)).await;
                for _ in 0..4 {
                    let one: &[u8] = &[0; 1400];
                    side.engine.relay_send(&key, std::iter::repeat_n(one, 40));
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            } else {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            side.engine.control_check.notify_one();
            std::future::pending::<()>().await;
        };
        let start = Instant::now();
        let ended = tokio::time::timeout(Duration::from_millis(5500), async {
            tokio::select! { r = session => r.map(|_| ()), () = again => Ok(()) }
        })
        .await;
        assert_eq!(ended.is_err(), alive);
        if local == Some(gone) || is == Closes {
            assert!(start.elapsed() < Duration::from_secs(1));
        }
        if !alive {
            // The next try is made at once
            let now = side.engine.control_check.notified();
            tokio::time::timeout(Duration::ZERO, now).await.unwrap();
        }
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
    let b = Side::with(2, 2, UnixDatagram::unbound().unwrap(), None);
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

/// As a video does, 40 packets of 1 KB at once every 8 ms: how long each took,
/// sorted, with those that were lost missing
fn video(a: &Side, b: &Side, time: Duration) -> Vec<Duration> {
    let n = (time.as_secs_f64() * 5000.0) as u64;
    let sent: Vec<_> = (0..n)
        .map(|_| std::sync::OnceLock::<Instant>::new())
        .collect();
    let mut took = std::thread::scope(|s| {
        // These stand for the programs at both ends
        let rx = s.spawn(|| {
            come_first();
            let (mut buf, mut took) = ([0u8; 2048], Vec::with_capacity(n as usize));
            while let Ok(len) = b.app.recv(&mut buf) {
                let i = if len >= HEAD + 36 { seq(&buf) } else { 0 };
                if (1..=n).contains(&i) {
                    took.push(sent[i as usize - 1].get().unwrap().elapsed());
                }
                if i == n {
                    break;
                }
            }
            took
        });
        s.spawn(|| {
            come_first();
            let start = Instant::now();
            for i in 1..=n {
                if i % 40 == 1 {
                    let at = start + Duration::from_micros(200) * (i as u32 - 1);
                    std::thread::sleep(at.saturating_duration_since(Instant::now()));
                }
                sent[i as usize - 1].set(Instant::now()).unwrap();
                let _ = a.app.send(&packet(1, 2, i, 1100));
            }
        });
        rx.join().unwrap()
    });
    took.sort();
    took
}

/// Over a line of 20 Mbit/s: a video of 8 Mbit/s, joined after 5 s by a file
/// over TCP, which sends more until something is lost. Returns how long the
/// video's packets took from 3 s after that on, sorted, the share of them
/// lost, and the file's Mbit/s.
fn video_beside_a_file(smooth: bool) -> (Vec<Duration>, f64, f64) {
    const ALONE: Duration = Duration::from_secs(5);
    const FROM: Duration = Duration::from_secs(8);
    const TIME: Duration = Duration::from_secs(20);
    let (a, b) = (Side::new(1), Side::new(2));
    let line = Line::by(&a, &b, Some(narrow()));
    a.engine.set_smooth(smooth);
    tokio::spawn(a.engine.clone().smooth_loop());
    a.app.send(&packet(1, 2, u64::MAX, 100)).unwrap();
    assert!(wait_for(&b.app, u64::MAX, Duration::from_secs(30)));

    let start = Instant::now();
    let nanos = |t: Duration| t.as_nanos() as u64;
    // The newest of the file's packets that arrived, and how many did
    let (newest, arrived) = (AtomicU64::new(0), AtomicU64::new(0));
    let (mut took, video) = std::thread::scope(|s| {
        let rx = s.spawn(|| {
            let (mut buf, mut took) = ([0u8; 2048], Vec::new());
            while start.elapsed() < TIME + Duration::from_secs(1) {
                let Ok(n) = b.app.recv(&mut buf) else {
                    continue;
                };
                if n < HEAD + 100 || seq(&buf) == u64::MAX {
                    continue;
                }
                if buf[HEAD + 9] == 6 {
                    newest.fetch_max(seq(&buf), Ordering::Relaxed);
                    arrived.fetch_add(1, Ordering::Relaxed);
                } else {
                    let sent = Duration::from_nanos(seq(&buf));
                    if sent >= FROM {
                        took.push(start.elapsed().saturating_sub(sent));
                    }
                }
            }
            took
        });
        let video = s.spawn(|| {
            let mut n = 0;
            for frame in 0u32.. {
                let at = Duration::from_millis(16) * frame;
                if at >= TIME {
                    break;
                }
                std::thread::sleep(at.saturating_sub(start.elapsed()));
                for _ in 0..13 {
                    let now = start.elapsed();
                    n += u64::from(now >= FROM);
                    a.app.send(&packet(1, 2, nanos(now), 1200)).unwrap();
                }
            }
            n
        });
        s.spawn(|| {
            std::thread::sleep(ALONE);
            let mut p = packet(1, 2, 0, 1300);
            p[HEAD + 9] = 6;
            // Packets on the way at most, and what is known to be lost
            let (mut window, mut n, mut lost) = (20.0f64, 0u64, 0u64);
            let mut again = Instant::now();
            while start.elapsed() < TIME {
                let (last, got) = (
                    newest.load(Ordering::Relaxed),
                    arrived.load(Ordering::Relaxed),
                );
                let missing = last.saturating_sub(got);
                if missing > lost {
                    lost = missing;
                    if Instant::now() >= again {
                        window = (window * 0.7).max(10.0);
                        again = Instant::now() + Duration::from_millis(100);
                    }
                }
                // All of the last ones may be gone
                let stuck = again.elapsed() > Duration::from_millis(500) && last < n;
                if (n - last.min(n)) as f64 >= window && !stuck {
                    std::thread::sleep(Duration::from_micros(500));
                    continue;
                }
                if stuck {
                    again = Instant::now();
                }
                n += 1;
                window += 1.0 / window.max(1.0) * 2.0;
                p[HEAD + 28..HEAD + 36].copy_from_slice(&n.to_be_bytes());
                a.app.send(&p).unwrap();
            }
        });
        (rx.join().unwrap(), video.join().unwrap())
    });
    drop(line);
    took.sort();
    let lost = 1.0 - took.len() as f64 / video as f64;
    let file = arrived.load(Ordering::Relaxed) as f64 * 1300.0 * 8.0 / 1e6;
    (took, lost, file / (TIME - ALONE).as_secs_f64())
}

/// `smooth`, through whole engines
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_beside_a_video_makes_way() {
    let run = |smooth| {
        tokio::task::spawn_blocking(move || {
            let (took, lost, file) = video_beside_a_file(smooth);
            let at = |share: f64| took[((took.len() - 1) as f64 * share) as usize];
            println!(
                "{smooth}: median {:?}, 95% {:?}, 99% {:?}, longest {:?}, {:.1}% lost; the file {file:.1} Mbit/s",
                at(0.5),
                at(0.95),
                at(0.99),
                at(1.0),
                lost * 100.0
            );
            (at(0.5), at(0.95), lost, file)
        })
    };
    let (before, after) = tokio::join!(run(false), run(true));
    let (before, after) = (before.unwrap(), after.unwrap());
    assert!(before.0 > Duration::from_millis(80), "{before:?}");
    // Here it is far better; a build machine that is busy measures its own delays
    assert!(after.0 < before.0 / 2, "{before:?} {after:?}");
    assert!(after.2 < 0.05 && after.3 > 3.0, "{after:?}");
}

/// A connection to the server that takes 10 Mbit/s one way: `up` to it, or
/// from it
async fn slow_line(server: &retail_control::Server, up: bool) -> u16 {
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    async fn carry(
        mut from: impl AsyncRead + Unpin,
        mut to: impl AsyncWrite + Unpin,
        slow: bool,
    ) -> std::io::Result<()> {
        let (mut buf, mut at) = ([0; 4096], Instant::now());
        loop {
            let n = from.read(&mut buf).await?;
            if n == 0 {
                return Ok(());
            }
            if slow {
                at = at.max(Instant::now()) + Duration::from_nanos(800) * n as u32;
                tokio::time::sleep_until(at.into()).await;
            }
            to.write_all(&buf[..n]).await?;
        }
    }
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let server = server.injector().unwrap();
    tokio::spawn(async move {
        while let Ok((near, from)) = l.accept().await {
            // Not over loopback, where the system would hold half a second's
            // worth for this end
            let (far, its) = tokio::io::duplex(48 << 10);
            server.send((Box::new(its), from)).await.unwrap();
            let _ = near.set_nodelay(true);
            let (near_in, near_out) = near.into_split();
            let (far_in, far_out) = tokio::io::split(far);
            tokio::spawn(carry(near_in, far_out, up));
            tokio::spawn(carry(far_in, near_out, !up));
        }
    });
    port
}

/// Through the real server, with more to send than the line takes: at the
/// sender's end, then at the receiver's. What goes the other way (a game's
/// input beside its picture) does not wait for it, and small packets that go
/// the same way are not lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_line_to_the_server_holds_up_nothing_the_other_way() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    for slow in [1, 2] {
        let dir = format!("retail-full-line-{}-{slow}", std::process::id());
        let dir = std::env::temp_dir().join(dir);
        let server = retail_control::Server::start(retail_control::Config {
            data_dir: dir.clone(),
            listen: "127.0.0.1:0".parse().unwrap(),
            extra_listen: Vec::new(),
            stun_listen: "127.0.0.1:0".parse().unwrap(),
            stun_advertise: vec![],
            tls: retail_control::Tls::SelfSigned,
            reality: None,
        })
        .await
        .unwrap();
        server
            .set_mesh_cidr("10.99.0.0/24".parse().unwrap())
            .unwrap();
        let mine = [retail_proto::group::MINE];
        let (_, code) = server.set_named_key("home", None, &mine).await.unwrap();
        let mut sides = Vec::new();
        for n in [1, 2] {
            let side = Side::new(n);
            let key = Key(side.engine.public.to_bytes());
            let mut port = server.port();
            if n == slow {
                port = slow_line(&server, n == 1).await;
            }
            let target = crate::http::Target {
                url: format!("https://127.0.0.1:{port}"),
                pin: server.pin(),
                ..Default::default()
            };
            let req = retail_proto::api::RegisterRequest {
                auth_key: code.clone(),
                node_key: key,
                hostname: format!("n{n}"),
                os: "test".into(),
                token: None,
                key_proof: None,
                configurable_mesh: true,
            };
            let me = crate::control::register(&target, &req).await.unwrap();
            assert_eq!(me.ip, addr(n));
            let engine = side.engine.clone();
            let session = crate::control::control_loop(engine, target, me.token, key);
            sides.push((side, tokio::spawn(session)));
        }
        let (a, b) = (&sides[0].0, &sides[1].0);
        tokio::task::block_in_place(|| {
            let met = Instant::now();
            loop {
                a.app.send(&packet(1, 2, u64::MAX, 100)).unwrap();
                if wait_for(&b.app, u64::MAX, Duration::from_millis(500)) {
                    break;
                }
                assert!(met.elapsed() < Duration::from_secs(20), "no tunnel");
            }
            let (start, over) = (Instant::now(), Duration::from_secs(2));
            let (small, came) = (&AtomicU64::new(0), &AtomicU64::new(0));
            let mut took = std::thread::scope(|s| {
                // Every 5 ms, or as many at once as a pause that took longer
                // left out: Windows has none below 15 ms
                let paced = move |send: &mut dyn FnMut()| {
                    let mut n = 0;
                    while start.elapsed() < over {
                        while start.elapsed() > n * Duration::from_millis(5) {
                            send();
                            n += 1;
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                };
                // Twice what the line takes
                s.spawn(move || {
                    paced(&mut || {
                        for _ in 0..10 {
                            let _ = a.app.send(&packet(1, 2, u64::MAX, 1250));
                        }
                        let _ = a.app.send(&packet(1, 2, u64::MAX, 120));
                        small.fetch_add(1, Ordering::Relaxed);
                    })
                });
                s.spawn(|| {
                    while start.elapsed() < over + Duration::from_millis(200) {
                        if b.app.recv(&mut [0; 2048]).is_ok_and(|n| n < 200) {
                            came.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
                s.spawn(move || {
                    paced(&mut || {
                        let now = start.elapsed().as_nanos() as u64;
                        let _ = b.app.send(&packet(2, 1, now, 100));
                    })
                });
                let (mut took, mut buf) = (Vec::new(), [0; 2048]);
                while start.elapsed() < over {
                    if a.app.recv(&mut buf).is_ok_and(|n| n >= HEAD + 36) {
                        let sent = Duration::from_nanos(seq(&buf));
                        took.push(start.elapsed().saturating_sub(sent));
                    }
                }
                took
            });
            took.sort();
            assert!(took.len() > 200, "{slow}: only {}", took.len());
            // It was 100 to 290 ms, and half of the small packets were lost.
            // Under 1 ms now, but not on every machine that tests.
            let most = took[took.len() * 9 / 10];
            assert!(most < Duration::from_millis(50), "{slow}: {most:?}");
            let [small, came] = [small, came].map(|n| n.load(Ordering::Relaxed));
            // On the way up the system holds half a second's worth at the
            // other end of the loopback connection
            if slow == 2 {
                assert!(came * 100 >= small * 90, "{came} of {small}");
            }
        });
        for (side, session) in sides {
            session.abort();
            drop(side);
        }
        server.stop().await;
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_line_that_works_one_way_leaves_the_relay_alone() {
    let (a, b) = (Side::new(1), Side::new(2));
    let line = Line::between(&a, &b);
    tokio::task::block_in_place(|| {
        let s = Duration::from_secs;
        longest_gap(&a, &b, s(2), |_| {});
        line.cut(false, true);
        // The peer's sessions were used up after 24 s
        let gap = longest_gap(&a, &b, s(32), |_| {});
        assert!(gap < s(3), "{gap:?}");
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_line_that_comes_back_is_used_at_once() {
    let (a, b) = (Side::new(1), Side::new(2));
    let line = Line::between(&a, &b);
    tokio::task::block_in_place(|| {
        let s = Duration::from_secs_f32;
        longest_gap(&a, &b, s(2.0), |_| {});
        // The server is gone too
        for side in [&a, &b] {
            side.engine
                .control_connected
                .store(false, Ordering::Relaxed);
        }
        // Up to 6 s when a try to get through came only every 3 s
        for _ in 0..3 {
            let gap = longest_gap(&a, &b, s(8.0), |t| {
                let cut = t > s(1.0) && t < s(4.5);
                line.cut(cut, cut);
            });
            assert!(gap > s(3.0) && gap < s(4.5), "{gap:?}");
        }
    });
}

/// Whatever else the daemon does, and however long that takes
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_daemon_holds_up_no_packet() {
    let (a, b) = pair();
    let (tx, mut rx) = mpsc::unbounded_channel();
    for _ in 0..2 {
        let tx = tx.clone();
        tokio::spawn(async move {
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(1500));
        });
    }
    tokio::task::block_in_place(|| {
        for _ in 0..2 {
            rx.blocking_recv().unwrap();
        }
        let start = Instant::now();
        let (median, _) = round_trips(&a, &b, 50);
        assert!(start.elapsed() < Duration::from_secs(1), "{median:?}");
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a benchmark"]
async fn bench() {
    let (a, b) = pair();
    if let Ok(n) = std::env::var("RETAIL_BENCH_BUSY") {
        let mut yes = std::process::Command::new("yes");
        yes.stdout(std::process::Stdio::null());
        let busy: Vec<_> = (0..n.parse().unwrap())
            .map(|_| yes.spawn().unwrap())
            .collect();
        tokio::task::block_in_place(|| {
            for _ in 0..5 {
                let time = Duration::from_secs(2);
                let before = cpu();
                let took = video(&a, &b, time);
                let used = (cpu() - before).as_secs_f64() / time.as_secs_f64();
                let at = |share: f64| took[((took.len() - 1) as f64 * share) as usize];
                println!(
                    "a stream: median {:?}, 99% {:?}, 99.9% {:?}, longest {:?}, {} of 10000 lost, {:.1}% of a CPU",
                    at(0.5),
                    at(0.99),
                    at(0.999),
                    at(1.0),
                    10_000 - took.len(),
                    used * 100.0
                );
            }
        });
        for mut b in busy {
            b.kill().unwrap();
            b.wait().unwrap();
        }
        return;
    }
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
            "via": Key(via.engine.public.to_bytes()), "takes_from": takes,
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
    let everyone = serde_json::json!([{ "ips": [addr(1), addr(2)], "accept": all }]);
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

        // On another network now, and the hub has just been asleep itself: it
        // greets the phone and hears nothing
        let since = Instant::now();
        hub.engine.greet_peers(since, false);
        hub.engine.greet_peers(since, true);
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
    let takes = serde_json::json!([{ "ips": [addr(1)], "accept": all }, { "ips": [addr(2)], "accept": replies }]);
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
        serde_json::json!([{ "ips": [addr(1), addr(2)], "accept": all }]),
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

/// A phone may send what fits no packet of ours to a device it may reach. It
/// waits for that device like any other, and is left out once it is there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_long_packet_that_waited_ends_nothing() {
    let (hub, b) = (Side::new(1), Side::new(2));
    let all = serde_json::json!({ "kind": "all" });
    let takes = serde_json::json!([{ "ips": [addr(1), addr(2)], "accept": all }]);
    let phone_node = Phone::node(&hub, takes);
    // Reached through the server only
    let relayed = |side: &Side, n, online: bool| {
        let mut node = side.node(n);
        node.endpoints.clear();
        node.online = online;
        node
    };
    hub.know(hub.node(1), &[relayed(&b, 2, false), phone_node.clone()]);
    let long = Duration::from_secs(8);
    let mut phone = Phone::new(&hub);
    tokio::task::block_in_place(|| {
        phone.send(&packet(3, 1, 1, 100));
        assert!(phone.gets(u64::MAX, Duration::from_millis(700)) || wait_for(&hub.app, 1, long));
        phone.send(&packet(3, 1, 2, 1280));
        assert!(wait_for(&hub.app, 2, long), "phone to hub");
    });
    // As the worker gets them that decrypts, with room for 64 KB each
    let from = SocketAddr::from(([127, 0, 0, 1], phone.udp.local_addr().unwrap().port()));
    for (n, size) in [(50, 2000), (51, 100)] {
        let mut d = vec![0u8; size + 32];
        let sealed = phone
            .tunn
            .encapsulate(&packet(3, 2, n, size)[HEAD..], &mut d);
        let TunnResult::WriteToNetwork(d) = sealed else {
            panic!("no session");
        };
        let (src, mut out) = (Src::Udp(from), RxBatch::new());
        (hub.engine).receive_run(std::iter::once(&*d), src, &mut out);
    }
    let control = [Line::relay(&hub, &b), Line::relay(&b, &hub)];
    b.know(b.node(2), &[relayed(&hub, 1, true), phone_node.clone()]);
    hub.know(hub.node(1), &[relayed(&b, 2, true), phone_node]);
    tokio::task::block_in_place(|| {
        assert!(wait_for(&b.app, 51, long), "the next one gets there");
    });
    assert!(control.iter().all(|c| !c.is_finished()));
    assert!(hub.threads.iter().all(|t| !t.is_finished()));
}
