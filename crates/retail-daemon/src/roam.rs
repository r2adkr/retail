//! Notices that the computer slept or moved to another network, so the
//! connections are checked at once instead of after their timeouts.

use std::net::SocketAddr;
use std::sync::LazyLock;
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::watch;

/// How often to look. Reading the addresses takes well under a millisecond.
pub const LOOK: Duration = Duration::from_secs(2);
/// Looks further apart than this mean the computer slept. By the wall clock,
/// since `Instant` stands still during sleep on macOS and Linux.
const GAP: Duration = Duration::from_secs(8);

static CHANGES: LazyLock<watch::Sender<u64>> = LazyLock::new(|| watch::channel(0).0);

/// Tells `changes` receivers that the network may be another one now
pub fn announce() {
    CHANGES.send_modify(|n| *n = n.wrapping_add(1));
}

pub fn changes() -> watch::Receiver<u64> {
    CHANGES.subscribe()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Change {
    pub slept: bool,
    /// An address this device had is gone
    pub lost: bool,
}

pub struct Watch {
    at: SystemTime,
    addrs: Vec<SocketAddr>,
}

impl Watch {
    pub fn new(now: SystemTime, addrs: Vec<SocketAddr>) -> Self {
        Watch { at: now, addrs }
    }

    /// What happened since the last look
    pub fn look(&mut self, now: SystemTime, addrs: Vec<SocketAddr>) -> Option<Change> {
        // A clock set back counts as no time at all
        let slept = now.duration_since(self.at).unwrap_or_default() > GAP;
        let lost = self.addrs.iter().any(|a| !addrs.contains(a));
        let gained = addrs.iter().any(|a| !self.addrs.contains(a));
        self.at = now;
        self.addrs = addrs;
        (slept || lost || gained).then_some(Change { slept, lost })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Fault {
    /// Try again at once
    Retry,
    /// Try again after this long
    Wait(Duration),
    /// It does not recover: start over with a new socket
    GiveUp,
}

/// Receive errors in a row. A socket that only fails would otherwise keep a
/// core busy for good.
#[derive(Default)]
pub struct Faults {
    count: u32,
    since: Option<Instant>,
}

impl Faults {
    const PATIENCE: Duration = Duration::from_secs(5);

    pub fn clear(&mut self) {
        *self = Faults::default();
    }

    pub fn add(&mut self, e: &std::io::Error, now: Instant) -> Fault {
        use std::io::ErrorKind::*;
        // A peer's port was closed: about one datagram sent, not this socket
        if matches!(e.kind(), ConnectionReset | ConnectionRefused | Interrupted) {
            return Fault::Retry;
        }
        self.count += 1;
        let since = *self.since.get_or_insert(now);
        if self.count <= 3 {
            Fault::Retry
        } else if now.duration_since(since) < Self::PATIENCE {
            Fault::Wait(Duration::from_millis(50))
        } else {
            Fault::GiveUp
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_and_new_networks_are_noticed() {
        let addr = |s: &str| s.parse::<SocketAddr>().unwrap();
        let (home, away) = (addr("192.168.0.5:1"), addr("10.1.2.3:1"));
        let t = SystemTime::now();
        let mut w = Watch::new(t, vec![home]);
        assert_eq!(w.look(t + LOOK, vec![home]), None);
        let change = |slept, lost| Some(Change { slept, lost });
        // Slept for an hour, then the clock is set back
        let t = t + Duration::from_secs(3600);
        assert_eq!(w.look(t, vec![home]), change(true, false));
        assert_eq!(w.look(t - Duration::from_secs(60), vec![home]), None);
        let t = t - Duration::from_secs(60);
        assert_eq!(w.look(t + LOOK, vec![home, away]), change(false, false));
        assert_eq!(w.look(t + LOOK, vec![away]), change(false, true));
    }

    #[test]
    fn a_broken_socket_is_given_up_and_a_working_one_is_not() {
        let broken = std::io::Error::other("broken");
        let reset = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        let t = Instant::now();
        let mut f = Faults::default();
        for _ in 0..3 {
            assert_eq!(f.add(&broken, t), Fault::Retry);
        }
        assert!(matches!(f.add(&broken, t), Fault::Wait(_)));
        assert_eq!(f.add(&broken, t + Faults::PATIENCE), Fault::GiveUp);
        f.clear();
        assert_eq!(f.add(&broken, t + Faults::PATIENCE), Fault::Retry);
        // Windows reports one of these for every datagram to a closed port
        f.clear();
        for i in 0..1000 {
            let at = t + Duration::from_secs(i);
            assert_eq!(f.add(&reset, at), Fault::Retry);
        }
    }
}
