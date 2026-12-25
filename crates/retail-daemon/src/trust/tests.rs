//! A server that was taken over: it says whatever helps it.

use super::*;
use crate::engine::sim::{Side, addr};
use std::sync::Arc;
use std::time::Duration;

struct Dev {
    side: Side,
    trust: Arc<Trust>,
    dir: PathBuf,
}

struct World {
    devs: Vec<Dev>,
}

const SOON: Duration = Duration::from_secs(10);
const NEVER: Duration = Duration::from_millis(1500);

impl World {
    fn new(name: &str, count: u8) -> Self {
        let base = std::env::temp_dir().join(format!("retail-trust-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dev = |n: u8| {
            let dir = base.join(format!("{n}"));
            std::fs::create_dir_all(&dir).unwrap();
            let side = Side::keyed(n, n);
            let trust = Arc::new(Trust::new(&dir));
            side.engine.set_trust(trust.clone());
            Dev { side, trust, dir }
        };
        World {
            devs: (1..=count).map(dev).collect(),
        }
    }

    fn d(&self, n: u8) -> &Dev {
        &self.devs[n as usize - 1]
    }

    fn key(&self, n: u8) -> Key {
        self.node(n).node_key
    }

    fn node(&self, n: u8) -> Node {
        let mut node = self.d(n).side.node(n);
        node.own = true;
        node.dns_name = format!("n{n}.retail.internal");
        node
    }

    /// What the server tells `to`: these devices, bent
    fn tell(&self, to: u8, of: &[u8], bend: &dyn Fn(u8, &mut Node)) {
        let peers = of.iter().filter(|n| **n != to).map(|&n| {
            let mut node = self.node(n);
            bend(n, &mut node);
            node
        });
        let peers: Vec<Node> = peers.collect();
        self.d(to).side.netmap(self.node(to), &peers);
    }

    fn all(&self, of: &[u8]) {
        for &n in of {
            self.tell(n, of, &|_, _| {});
        }
    }

    fn status(&self, n: u8) -> TrustStatus {
        self.d(n).trust.status(&self.key(n))
    }

    fn asks(&self, n: u8) -> Vec<TrustAsk> {
        self.status(n).requests.iter().map(|r| r.ask).collect()
    }

    fn act(&self, at: u8, action: TrustAction) {
        self.d(at).trust.act(&self.key(at), action).unwrap();
        self.d(at).side.engine.judge_again();
    }

    fn answer(&self, at: u8, about: u8, ask: TrustAsk, on: bool) {
        let device = self.key(about);
        self.act(at, TrustAction::Answer { device, ask, on });
    }

    fn lets_in(&self, at: u8, device: u8) -> bool {
        self.d(at).side.engine.lets_in(&self.key(device))
    }

    /// Whether what an app on `a` sends arrives at an app on `b`
    fn reaches(&self, a: u8, b: u8, seq: u64) -> bool {
        self.d(a).side.sends(a, b, seq);
        let within = if self.lets_in(b, a) { SOON } else { NEVER };
        self.d(b).side.gets(seq, within)
    }
}

fn called(name: &str) -> String {
    format!("{name}.retail.internal")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_device_connects_without_a_question() {
    let w = World::new("join", 3);
    w.all(&[1, 2]);
    w.all(&[1, 2, 3]);
    assert!(w.reaches(3, 1, 1) && w.reaches(1, 3, 2));
    for n in 1..=3 {
        assert!(w.asks(n).is_empty());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nobody_takes_anothers_name_or_address() {
    // Its name, its address, or both, with the server's own key
    for (i, (name, ip)) in [(true, false), (false, true), (true, true)]
        .into_iter()
        .enumerate()
    {
        let w = World::new(&format!("place{i}"), 3);
        w.all(&[1, 2]);
        let bend = |_: u8, n: &mut Node| {
            if name {
                n.dns_name = called("N1");
            }
            if ip {
                n.ip = addr(1);
            }
        };
        w.tell(2, &[3], &bend);
        assert!(!w.lets_in(2, 3), "name {name}, address {ip}");
        assert_eq!(w.asks(2), [TrustAsk::Device]);
        let e = &w.d(2).side.engine;
        assert!(e.find_ssh_peer("n1").is_err() && !e.takes_files_from(addr(1)));
        // Refused, also after a restart
        w.answer(2, 3, TrustAsk::Device, false);
        assert!(!w.lets_in(2, 3) && w.asks(2).is_empty());
        let again = Trust::new(&w.d(2).dir);
        assert_eq!(again.status(&w.key(2)).refused.len(), 1);
        // The user did set it up anew
        w.answer(2, 3, TrustAsk::Device, true);
        assert!(w.lets_in(2, 3) && w.status(2) == TrustStatus::default());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_put_in_anothers_place_gets_nothing_and_hears_nothing() {
    let w = World::new("nothing", 3);
    w.all(&[1, 2]);
    w.d(3).side.netmap(w.node(3), &[w.node(2)]);
    w.tell(2, &[1, 3], &|n, node| {
        if n == 3 {
            node.dns_name = called("n1");
        }
    });
    assert!(!w.reaches(3, 2, 1), "in");
    w.d(2).side.sends(2, 3, 2);
    assert!(!w.d(3).side.gets(2, NEVER), "out");
    assert!(w.reaches(1, 2, 3), "the real one goes on");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renaming_the_real_one_first_does_not_help() {
    let w = World::new("steps", 3);
    w.all(&[1, 2]);
    // Many times, to have it forget the first name
    for i in 0..40 {
        w.tell(2, &[1], &|_, n| n.dns_name = called(&format!("x{i}")));
        assert!(w.lets_in(2, 1), "a new name is no harm");
    }
    w.tell(2, &[1, 3], &|k, n| {
        n.dns_name = called(if k == 1 { "x40" } else { "n1" });
    });
    assert!(w.lets_in(2, 1) && !w.lets_in(2, 3));
    // Nor do two that are known change places
    let w = World::new("swap", 3);
    w.all(&[1, 2, 3]);
    w.tell(2, &[1, 3], &|k, n| n.ip = addr(if k == 1 { 3 } else { 1 }));
    assert!(!w.lets_in(2, 1) && !w.lets_in(2, 3));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_routes_wait() {
    let w = World::new("routes", 2);
    let lan: Ipv4Net = "172.30.1.0/24".parse().unwrap();
    let bank: Ipv4Net = "203.0.113.0/24".parse().unwrap();
    w.tell(1, &[2], &|_, n| n.routes = vec![lan]);
    let e = &w.d(1).side.engine;
    let routes = || e.subscribe_routes().borrow().accepted.clone();
    assert_eq!(routes(), [lan], "as it was when this began");
    w.tell(1, &[2], &|_, n| n.routes = vec![lan, bank]);
    assert_eq!(routes(), [lan], "part of the internet goes its usual way");
    let ask = TrustAsk::Route(bank);
    assert_eq!(w.asks(1), [ask]);
    w.answer(1, 2, ask, false);
    assert!(w.asks(1).is_empty() && w.status(1).refused.len() == 1);
    assert_eq!(routes(), [lan]);
    w.answer(1, 2, ask, true);
    assert_eq!(routes(), [lan, bank]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_device_is_no_helper_without_its_user() {
    let w = World::new("helper", 2);
    w.all(&[1, 2]);
    let nm: NetMap = serde_json::from_value(serde_json::json!({
        "self_node": w.node(1), "mesh_cidr": "10.99.0.0/24", "peers": [w.node(2)],
        "helper": true, "stun_servers": [],
    }))
    .unwrap();
    let e = &w.d(1).side.engine;
    e.apply_netmap(nm);
    assert!(!*e.subscribe_helper_role().borrow());
    assert_eq!(w.asks(1), [TrustAsk::Helper]);
    w.answer(1, 1, TrustAsk::Helper, true);
    assert!(*e.subscribe_helper_role().borrow());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_file_of_a_new_device_is_asked_about() {
    let w = World::new("files", 4);
    w.all(&[1, 2]);
    let t = &w.d(1).trust;
    assert!(t.takes_files(addr(2)), "one that was there");
    w.tell(1, &[2, 3, 4], &|k, n| n.own = k != 4);
    assert!(!t.takes_files(addr(3)) && !t.takes_files(addr(4)));
    t.took_file(addr(3));
    t.took_file(addr(4));
    assert!(t.takes_files(addr(3)));
    assert!(!t.takes_files(addr(4)), "somebody else's");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_forgets_nothing_and_a_damaged_file_allows_nothing() {
    let w = World::new("restart", 3);
    w.all(&[1, 2]);
    let file = w.d(1).dir.join("trust.json");
    let lan: Ipv4Net = "172.30.1.0/24".parse().unwrap();
    let after = |name: &str| {
        let trust = Trust::new(&w.d(1).dir);
        let mut node = w.node(3);
        node.dns_name = called(name);
        node.routes = vec![lan];
        let nm: NetMap = serde_json::from_value(serde_json::json!({
            "self_node": w.node(1), "mesh_cidr": "10.99.0.0/24", "peers": [node],
            "helper": true, "stun_servers": [],
        }))
        .unwrap();
        let j = trust.judge(&w.key(1), &nm, nm.peers.iter().collect());
        let v = &j.devices[&w.key(3)];
        (v.held, v.routes.clone().unwrap().len(), j.helper)
    };
    assert_eq!(after("n2"), (true, 0, false));
    std::fs::write(&file, "{\"half").unwrap();
    assert_eq!(after("n2"), (false, 0, false));
    assert_eq!(after("n2"), (false, 0, false), "also the next time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_is_the_users_choice() {
    let w = World::new("open", 3);
    w.all(&[1, 2]);
    let lan: Ipv4Net = "172.30.1.0/24".parse().unwrap();
    let bend = |_: u8, n: &mut Node| {
        n.dns_name = called("n2");
        n.routes = vec![lan];
    };
    w.act(1, TrustAction::Open { on: true });
    w.tell(1, &[3], &bend);
    let e = &w.d(1).side.engine;
    let routes = || e.subscribe_routes().borrow().accepted.len();
    assert!(w.lets_in(1, 3) && routes() == 1 && w.asks(1).is_empty());
    w.act(1, TrustAction::Open { on: false });
    assert!(w.lets_in(1, 3) && routes() == 1, "what was there stays");
    w.tell(1, &[2], &bend);
    assert!(!w.lets_in(1, 2));
}
