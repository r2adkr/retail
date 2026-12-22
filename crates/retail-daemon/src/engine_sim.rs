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
        let tun = unsafe { AsyncDevice::from_raw_fd(dev.into_raw_fd()) };
        let cfg = EngineConfig {
            private_key: StaticSecret::from([n; 32]),
            ip: addr(n),
            prefix_len: 24,
            listen_port: 0,
            tun_name: None,
            memory_limit_mb: None,
        };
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
