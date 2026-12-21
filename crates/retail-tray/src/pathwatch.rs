//! Tells the user when a device they are using drops from a direct path to
//! the relay, which is slower (a game stream stutters), and when it is
//! direct again. Only for devices with traffic right now, only after the
//! relay has lasted a while (a short failover is not worth a notice), and at
//! most once per device in [`COOLDOWN`].

use std::collections::HashMap;
use std::time::{Duration, Instant};

use retail_proto::Key;
use retail_proto::api::{PathReason, PeerStatus};

/// The relay must last this long before it is worth a notice
pub const SETTLE: Duration = Duration::from_secs(10);
/// Traffic within this long makes a device "in use"
pub const ACTIVE: Duration = Duration::from_secs(15);
/// At most one relay notice per device in this long
pub const COOLDOWN: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Direct,
    Relay,
    None,
}

fn kind(p: &PeerStatus) -> Kind {
    match p.path.as_deref() {
        Some(s) if s.starts_with("direct") => Kind::Direct,
        Some(s) if s.starts_with("relay") => Kind::Relay,
        _ => Kind::None,
    }
}

struct Peer {
    kind: Kind,
    since: Instant,
    /// It was direct at some point, so a relay is a drop
    was_direct: bool,
    bytes: u64,
    traffic_at: Option<Instant>,
    /// This relay spell was told about
    told: bool,
    last_told: Option<Instant>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Dropped to the relay; `reason` as the daemon gave it
    Relayed {
        key: Key,
        name: String,
        reason: Option<PathReason>,
    },
    /// Direct again after a relay notice
    Direct { key: Key, name: String },
}

#[derive(Default)]
pub struct PathWatch {
    peers: HashMap<Key, Peer>,
}

impl PathWatch {
    pub fn update(&mut self, peers: &[PeerStatus], now: Instant) -> Vec<Event> {
        let mut events = Vec::new();
        self.peers
            .retain(|k, _| peers.iter().any(|p| p.node_key == *k));
        for p in peers {
            let k = kind(p);
            let bytes = p.tx_bytes.saturating_add(p.rx_bytes);
            let e = self.peers.entry(p.node_key).or_insert(Peer {
                kind: k,
                since: now,
                was_direct: k == Kind::Direct,
                bytes,
                traffic_at: None,
                told: false,
                last_told: None,
            });
            if bytes > e.bytes {
                e.traffic_at = Some(now);
            }
            e.bytes = bytes;
            if k != e.kind {
                e.kind = k;
                e.since = now;
            }
            let name = name(p);
            match k {
                Kind::Direct => {
                    e.was_direct = true;
                    if std::mem::take(&mut e.told) {
                        events.push(Event::Direct {
                            key: p.node_key,
                            name,
                        });
                    }
                }
                Kind::Relay => {
                    let settled = now.duration_since(e.since) >= SETTLE;
                    let active = e
                        .traffic_at
                        .is_some_and(|t| now.duration_since(t) <= ACTIVE);
                    let cooled = e
                        .last_told
                        .is_none_or(|t| now.duration_since(t) >= COOLDOWN);
                    if e.was_direct && !e.told && settled && active && cooled {
                        e.told = true;
                        e.last_told = Some(now);
                        events.push(Event::Relayed {
                            key: p.node_key,
                            name,
                            reason: p.path_reason,
                        });
                    }
                }
                // Offline or still looking: nothing to say, and nothing to
                // take back later
                Kind::None => e.told = false,
            }
        }
        events
    }
}

fn name(p: &PeerStatus) -> String {
    if p.dns_name.is_empty() {
        p.hostname.clone()
    } else {
        p.dns_name
            .trim_end_matches(&format!(".{}", retail_proto::MAGIC_DNS_DOMAIN))
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(path: &str, bytes: u64) -> PeerStatus {
        let mut p: PeerStatus = serde_json::from_value(serde_json::json!({
            "hostname": "gaming-pc", "ip": "100.64.0.2",
            "node_key": "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=",
            "online": true, "endpoint": null, "path": null, "candidates": [],
            "last_handshake_secs": null, "exit_node": false, "tx_bytes": 0, "rx_bytes": 0,
            "dns_name": "gaming-pc.retail.internal"
        }))
        .unwrap();
        p.path = (!path.is_empty()).then(|| path.to_string());
        p.path_reason = (path == "relay").then_some(PathReason::DirectLost);
        p.rx_bytes = bytes;
        p
    }

    /// Feeds one status a second: `(path, bytes)` per second
    fn run(w: &mut PathWatch, t0: Instant, from: u64, steps: &[(&str, u64)]) -> Vec<(u64, Event)> {
        let mut out = Vec::new();
        for (i, (path, bytes)) in steps.iter().enumerate() {
            let s = from + i as u64;
            for e in w.update(&[peer(path, *bytes)], t0 + Duration::from_secs(s)) {
                out.push((s, e));
            }
        }
        out
    }

    fn busy(path: &'static str, secs: usize, from_bytes: u64) -> Vec<(&'static str, u64)> {
        (0..secs)
            .map(|i| (path, from_bytes + i as u64 * 1000))
            .collect()
    }

    #[test]
    fn a_lasting_drop_while_in_use_is_told_once_and_so_is_the_way_back() {
        let mut w = PathWatch::default();
        let t0 = Instant::now();
        let mut steps = busy("direct 1.2.3.4:41641", 5, 0);
        steps.extend(busy("relay", 20, 5000));
        steps.extend(busy("direct 1.2.3.4:41641", 3, 30_000));
        let ev = run(&mut w, t0, 0, &steps);
        assert_eq!(ev.len(), 2, "{ev:?}");
        // 10 s after the drop at second 5
        assert_eq!(ev[0].0, 15);
        assert!(
            matches!(&ev[0].1, Event::Relayed { name, reason: Some(PathReason::DirectLost), .. } if name == "gaming-pc")
        );
        assert_eq!(ev[1].0, 25);
        assert!(matches!(&ev[1].1, Event::Direct { name, .. } if name == "gaming-pc"));
    }

    #[test]
    fn a_short_failover_is_not_told() {
        let mut w = PathWatch::default();
        let t0 = Instant::now();
        let mut steps = busy("direct 1.2.3.4:41641", 3, 0);
        steps.extend(busy("relay", 6, 3000));
        steps.extend(busy("direct 1.2.3.4:41641", 5, 9000));
        assert!(run(&mut w, t0, 0, &steps).is_empty());
    }

    #[test]
    fn an_idle_device_or_one_never_direct_is_not_told() {
        let t0 = Instant::now();
        // no traffic: the bytes never change
        let mut w = PathWatch::default();
        let mut steps = vec![("direct 1.2.3.4:41641", 100); 3];
        steps.extend(vec![("relay", 100); 30]);
        assert!(run(&mut w, t0, 0, &steps).is_empty());
        // relayed from the start: nothing dropped
        let mut w = PathWatch::default();
        assert!(run(&mut w, t0, 0, &busy("relay", 30, 0)).is_empty());
    }

    #[test]
    fn a_device_flapping_is_told_at_most_once_in_the_cooldown() {
        let mut w = PathWatch::default();
        let t0 = Instant::now();
        let mut steps = Vec::new();
        for round in 0..5u64 {
            steps.extend(busy("direct 1.2.3.4:41641", 3, round * 100_000));
            steps.extend(busy("relay", 15, round * 100_000 + 3000));
        }
        let relayed = run(&mut w, t0, 0, &steps)
            .into_iter()
            .filter(|(_, e)| matches!(e, Event::Relayed { .. }))
            .count();
        assert_eq!(relayed, 1);
        // after the cooldown it may tell again
        let later = COOLDOWN.as_secs() + 100;
        let mut steps = busy("direct 1.2.3.4:41641", 3, 1_000_000);
        steps.extend(busy("relay", 15, 1_003_000));
        let ev = run(&mut w, t0, later, &steps);
        assert!(
            ev.iter().any(|(_, e)| matches!(e, Event::Relayed { .. })),
            "{ev:?}"
        );
    }

    #[test]
    fn a_device_that_goes_away_is_forgotten() {
        let mut w = PathWatch::default();
        let t0 = Instant::now();
        run(&mut w, t0, 0, &busy("direct 1.2.3.4:41641", 3, 0));
        assert_eq!(w.peers.len(), 1);
        w.update(&[], t0 + Duration::from_secs(5));
        assert!(w.peers.is_empty());
    }
}
