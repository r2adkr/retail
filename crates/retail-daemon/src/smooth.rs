//! Keeps a stream between two devices (a remote desktop, a game) even while
//! this device also sends a lot (`Prefs.steady_wifi`).
//!
//! A file sent beside a stream fills the queue of the router or the modem, and
//! every packet of the stream then waits in it. So while a stream runs, its
//! peer is asked five times a second how long an answer takes. If even the
//! quickest of the last ones took clearly longer than usual, a queue stands
//! somewhere, and what is no stream has to send less until it is gone.
//! Afterwards it may send a little more each second, up to where the line is
//! full again. Where sending less changes nothing, the wait is not of this
//! device's making (Wi-Fi, someone else's download), and nothing is slowed.

use std::collections::{HashMap, VecDeque};
use std::net::Ipv4Addr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use retail_proto::Key;
use retail_proto::route::Ipv4Net;

use crate::shaper::{Limiter, SMALL};

pub const TICK: Duration = Duration::from_millis(200);
const TICKS_A_SECOND: u32 = 5;
/// From here on a ping's number is one of this module's (see `ping::Log`)
pub const NONCES: u32 = 1 << 31;

/// A still remote desktop brings several times as much a second; checks of
/// the links and keepalives are far below
const STREAM_BYTES: u64 = 40 << 10;
/// Seconds in a row that make a stream
const START: u32 = 3;
/// Seconds without one that end it
const END: u32 = 30;

/// The quickest answer within this time is the line without a queue
const USUAL: Duration = Duration::from_secs(30);
/// Pings that tell whether a queue stands now
const RECENT: usize = 4;
/// Seconds above the usual that count as one, besides an eighth of the usual
const QUEUE: f64 = 0.010;

/// What the rest keeps of its speed each time a queue is found
const CUT: f64 = 0.6;
/// Between two cuts, so that the pings show what the first did
const CUT_EVERY: Duration = Duration::from_millis(1000);
/// Growth per second well below the speed that last filled the line, and near it
const GROW: (f64, f64) = (0.15, 0.03);
/// At most this much of it waits here, and at least this many bytes may
const HOLD: Duration = Duration::from_millis(100);
const HOLD_LEAST: usize = 64 << 10;
/// Bytes per second that the rest always keeps
const LEAST: f64 = 128.0 * 1024.0;
/// If cuts for this long changed nothing, the queue is someone else's
const GIVE_UP: Duration = Duration::from_secs(6);
/// ...and is let be for this long
const LET_BE: Duration = Duration::from_secs(30);

/// Tells from a byte count, looked at once a second, whether a stream runs
#[derive(Default)]
pub struct Stream {
    last: Option<u64>,
    on: bool,
    /// Seconds in a row that speak against `on`
    against: u32,
}

impl Stream {
    pub fn second(&mut self, total: u64) -> bool {
        // Counters that went back belong to a new session
        let moved = self
            .last
            .replace(total)
            .and_then(|l| total.checked_sub(l))
            .unwrap_or(0);
        if (moved >= STREAM_BYTES) == self.on {
            self.against = 0;
        } else {
            self.against += 1;
            if self.against >= if self.on { END } else { START } {
                self.on = !self.on;
                self.against = 0;
            }
        }
        self.on
    }
}

/// Whether an IP packet belongs to something live: between two devices of the
/// network, and not TCP, which carries files and web pages. Video, sound,
/// games and calls use UDP.
pub fn live(p: &[u8], mesh: Ipv4Net) -> bool {
    let at = |i: usize| Ipv4Addr::new(p[i], p[i + 1], p[i + 2], p[i + 3]);
    p.len() >= 20 && p[9] != 6 && mesh.contains(at(12)) && mesh.contains(at(16))
}

/// Whether it has to make way for a stream. Small packets take no time.
fn is_rest(p: &[u8], mesh: Ipv4Net) -> bool {
    p.len() > SMALL && !live(p, mesh)
}

/// Packets of the rest that wait here for their turn, behind no stream. Were
/// they dropped instead, their TCP would send far less than it may.
#[derive(Default)]
pub struct Held {
    packets: VecDeque<Vec<u8>>,
    bytes: usize,
}

impl Held {
    pub fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    /// Takes a packet that has to wait. Otherwise it is to go on.
    pub fn takes(&mut self, smooth: &Smooth, p: &[u8], mesh: Ipv4Net) -> bool {
        // Those that wait go first
        if !(smooth.on() && smooth.rest.on() || !self.packets.is_empty()) || !is_rest(p, mesh) {
            return false;
        }
        // Too many: TCP slows down for one that is lost
        if self.bytes + p.len() <= smooth.rest.in_time(HOLD).max(HOLD_LEAST) {
            self.bytes += p.len();
            self.packets.push_back(p.to_vec());
        }
        true
    }

    /// The next one, if it may go now
    pub fn next(&mut self, smooth: &Smooth, now: Instant) -> Option<Vec<u8>> {
        let len = self.packets.front()?.len();
        if !smooth.take(len, now) {
            return None;
        }
        self.bytes -= len;
        self.packets.pop_front()
    }

    /// Returns when the next one may go, never without one
    pub async fn ready(&self, smooth: &Smooth) {
        match self.packets.front() {
            // The rate may change meanwhile
            Some(p) => tokio::time::sleep(smooth.rest.wait(p.len()).min(HOLD)).await,
            None => std::future::pending().await,
        }
    }
}

#[derive(Default)]
pub struct Smooth {
    on: AtomicBool,
    /// Holds back what is no stream
    rest: Limiter,
    /// Bytes of it that were let go
    sent: AtomicU64,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    peers: HashMap<Key, Watched>,
    ticks: u32,
    nonce: u32,
    control: Control,
}

/// A peer that may have a stream with this device
#[derive(Default)]
struct Watched {
    stream: Stream,
    on: bool,
    pings: VecDeque<Ping>,
}

struct Ping {
    nonce: u32,
    at: Instant,
    /// Seconds until the answer
    took: Option<f64>,
}

impl Smooth {
    pub fn set(&self, on: bool) {
        self.on.store(on, Ordering::Relaxed);
        if !on {
            *self.state.lock().unwrap() = State::default();
            self.rest.set_rate(None);
        }
    }

    pub fn on(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }

    /// Whether a packet that leaves over this device's line may go now, for
    /// where it cannot wait (`Held`)
    pub fn allow(&self, p: &[u8], mesh: Ipv4Net) -> bool {
        !self.on() || !is_rest(p, mesh) || self.take(p.len(), Instant::now())
    }

    fn take(&self, len: usize, now: Instant) -> bool {
        let go = self.rest.allow_at(len, false, now);
        if go {
            self.sent.fetch_add(len as u64, Ordering::Relaxed);
        }
        go
    }

    /// Every `TICK`, with the live bytes exchanged with each peer so far.
    /// Returns whom to ping, with which number.
    pub fn tick(&self, peers: &[(Key, u64)], now: Instant) -> Vec<(Key, u32)> {
        let mut state = self.state.lock().unwrap();
        // Turned off while waiting for the lock
        if !self.on() {
            return Vec::new();
        }
        let s = &mut *state;
        s.ticks = s.ticks.wrapping_add(1);
        s.peers.retain(|k, _| peers.iter().any(|(p, _)| p == k));
        let (mut ask, mut queue) = (Vec::new(), None::<f64>);
        for (key, bytes) in peers {
            let w = s.peers.entry(*key).or_default();
            if s.ticks.is_multiple_of(TICKS_A_SECOND) {
                w.on = w.stream.second(*bytes);
            }
            if !w.on {
                w.pings.clear();
                continue;
            }
            if let Some(q) = w.queue(now) {
                queue = Some(queue.unwrap_or(0.0).max(q));
            }
            s.nonce = s.nonce.wrapping_add(1) % NONCES;
            let nonce = NONCES + s.nonce;
            w.pings.push_back(Ping {
                nonce,
                at: now,
                took: None,
            });
            ask.push((*key, nonce));
        }
        let sent = self.sent.load(Ordering::Relaxed);
        let before = s.control.limit;
        if ask.is_empty() {
            s.control = Control::default();
        } else {
            s.control.tick(queue, sent, now);
        }
        let limit = s.control.limit;
        if limit != before {
            self.rest.set_rate(limit.map(|l| l as u64));
            if limit.is_some() != before.is_some() {
                tracing::debug!(limited = limit.is_some(), "a stream shares the line");
            }
        }
        ask
    }

    pub fn answered(&self, key: &Key, nonce: u32, now: Instant) {
        let mut s = self.state.lock().unwrap();
        let ping = s.peers.get_mut(key).and_then(|w| {
            let mut pings = w.pings.iter_mut().rev();
            pings.find(|p| p.nonce == nonce)
        });
        if let Some(p) = ping
            && p.took.is_none()
        {
            p.took = Some(now.saturating_duration_since(p.at).as_secs_f64());
        }
    }
}

impl Watched {
    /// Seconds that packets wait in a queue now, 0 without one, `None` while
    /// that is not known
    fn queue(&mut self, now: Instant) -> Option<f64> {
        while self.pings.front().is_some_and(|p| now - p.at > USUAL) {
            self.pings.pop_front();
        }
        let answers = self.pings.iter().filter_map(|p| p.took);
        let usual = answers.fold(f64::INFINITY, f64::min);
        let queue = |took: f64| took - usual;
        let much = QUEUE + usual / 8.0;
        // One still on its way took this long already, which tells something
        // only once it is late
        let mut recent = self.pings.iter().rev().filter_map(|p| match p.took {
            Some(took) => Some(queue(took)),
            None => Some(queue((now - p.at).as_secs_f64())).filter(|q| *q > much),
        });
        let mut least = f64::INFINITY;
        for _ in 0..RECENT {
            least = least.min(recent.next()?);
        }
        usual
            .is_finite()
            .then_some(if least > much { least } else { 0.0 })
    }
}

/// Finds how much the rest may send
#[derive(Default)]
struct Control {
    /// Bytes per second, `None` while nothing is held back
    limit: Option<f64>,
    /// What filled the line when it was last cut
    full: f64,
    cut_at: Option<Instant>,
    /// Since when cuts go on without the queue getting away, and how long it
    /// was at first
    trying: Option<(Instant, f64)>,
    let_be: Option<Instant>,
    /// Bytes sent at the last tick, and per second about lately
    sent: Option<(u64, Instant)>,
    speed: f64,
}

impl Control {
    fn tick(&mut self, queue: Option<f64>, sent: u64, now: Instant) {
        let mut dt = 0.0;
        if let Some((before, at)) = self.sent.replace((sent, now)) {
            dt = now.saturating_duration_since(at).as_secs_f64();
            if dt > 0.0 {
                let speed = sent.saturating_sub(before) as f64 / dt;
                self.speed += (speed - self.speed) * (dt / 0.5).min(1.0);
            }
        }
        let Some(queue) = queue else { return };
        if queue == 0.0 {
            self.trying = None;
            if let Some(limit) = &mut self.limit {
                // An unused allowance says nothing about the line
                if self.speed > 0.6 * *limit {
                    let near = *limit > 0.85 * self.full;
                    *limit *= 1.0 + dt * if near { GROW.1 } else { GROW.0 };
                }
            }
            return;
        }
        if self.let_be.is_some_and(|until| now < until) {
            return;
        }
        if let Some((since, first)) = self.trying
            && now - since >= GIVE_UP
        {
            self.trying = None;
            if queue > 0.7 * first {
                self.limit = None;
                self.let_be = Some(now + LET_BE);
                return;
            }
        }
        let waits = self.cut_at.is_some_and(|at| now - at < CUT_EVERY);
        // Too little to be what fills the line, unless it was cut to that
        let little = self.speed < LEAST / 2.0 && self.limit.is_none();
        if waits || little {
            return;
        }
        let from = self.limit.map_or(self.speed, |l| l.min(self.speed));
        if self.trying.is_none() {
            self.trying = Some((now, queue));
            self.full = from;
        }
        self.limit = Some((from * CUT).max(LEAST));
        self.cut_at = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MESH: &str = "100.64.0.0/10";
    const LINE: f64 = 20e6 / 8.0;

    fn packet(proto: u8, dst: [u8; 4], len: usize) -> Vec<u8> {
        let mut p = vec![0; len];
        p[0] = 0x45;
        p[9] = proto;
        p[12..16].copy_from_slice(&[100, 64, 0, 1]);
        p[16..20].copy_from_slice(&dst);
        p
    }

    #[test]
    fn a_video_is_live_and_a_file_is_not() {
        let mesh = MESH.parse().unwrap();
        assert!(live(&packet(17, [100, 64, 0, 2], 1200), mesh));
        assert!(!live(&packet(6, [100, 64, 0, 2], 1200), mesh));
        assert!(!live(&packet(17, [1, 1, 1, 1], 1200), mesh));
        assert!(!live(&[0x45; 9], mesh));
    }

    /// A line with a queue of 400 ms in front, a video of 8 Mbit/s, and a file
    /// over TCP that sends more until something is lost
    struct World {
        smooth: Smooth,
        held: Held,
        now: Instant,
        /// Seconds until the queue is empty
        queue: f64,
        /// Seconds that all of it takes longer, for another reason
        other: f64,
        file: bool,
        video: u64,
        /// Bytes per second of the file, and what is due
        speed: f64,
        due: f64,
        slower: Option<Instant>,
        answers: VecDeque<(Instant, u32)>,
        /// Waits of the video's packets
        waits: Vec<f64>,
        /// Bytes of the file that arrived
        through: f64,
    }

    impl World {
        fn new(on: bool) -> Self {
            let smooth = Smooth::default();
            smooth.set(on);
            World {
                smooth,
                held: Held::default(),
                now: Instant::now(),
                queue: 0.0,
                other: 0.0,
                file: false,
                video: 0,
                speed: 1e5,
                due: 0.0,
                slower: None,
                answers: VecDeque::new(),
                waits: Vec::new(),
                through: 0.0,
            }
        }

        /// The file's sender hears of a loss
        fn lose(&mut self) {
            if self.slower.is_none_or(|t| self.now >= t) {
                self.speed *= 0.7;
                self.slower = Some(self.now + Duration::from_millis(50));
            }
        }

        /// A packet of the file at the router
        fn arrive(&mut self) {
            if self.queue < 0.4 {
                self.queue += 1300.0 / LINE;
                self.through += 1300.0;
            } else {
                self.lose();
            }
        }

        fn run(&mut self, seconds: u32) {
            let mesh = MESH.parse().unwrap();
            let file = packet(6, [100, 64, 0, 3], 1300);
            let key = Key([2; 32]);
            (self.waits, self.through) = (Vec::new(), 0.0);
            for ms in 0..seconds * 1000 {
                self.now += Duration::from_millis(1);
                self.queue = (self.queue - 0.001).max(0.0);
                if ms % 16 == 0 {
                    for _ in 0..13 {
                        self.queue += 1230.0 / LINE;
                        self.waits.push(self.queue + self.other);
                        self.video += 1230;
                    }
                }
                if self.file {
                    self.speed += 400.0;
                    self.due += self.speed / 1000.0;
                }
                while self.due >= 1300.0 {
                    self.due -= 1300.0;
                    // Refused here, or no room in the router
                    let before = self.held.bytes;
                    let waits = self.held.takes(&self.smooth, &file, mesh);
                    let full = waits && self.held.bytes == before;
                    if !waits {
                        assert!(self.smooth.take(1300, self.now));
                    }
                    if full {
                        self.lose();
                    } else if !waits {
                        self.arrive();
                    }
                }
                while self.held.next(&self.smooth, self.now).is_some() {
                    self.arrive();
                }
                while self.answers.front().is_some_and(|a| a.0 <= self.now) {
                    let (_, nonce) = self.answers.pop_front().unwrap();
                    self.smooth.answered(&key, nonce, self.now);
                }
                if ms % 200 == 0 {
                    for (_, nonce) in self.smooth.tick(&[(key, self.video)], self.now) {
                        let wait = Duration::from_secs_f64(self.queue + self.other + 0.008);
                        self.answers.push_back((self.now + wait, nonce));
                    }
                }
            }
            self.waits.sort_by(f64::total_cmp);
        }

        /// Milliseconds that this share of the video's packets waits at most
        fn wait(&self, share: f64) -> f64 {
            self.waits[((self.waits.len() - 1) as f64 * share) as usize] * 1000.0
        }

        fn mbit(&self, seconds: f64) -> f64 {
            self.through * 8.0 / seconds / 1e6
        }
    }

    #[test]
    fn a_file_makes_way_for_a_video() {
        let mut seen = Vec::new();
        for on in [false, true] {
            let mut w = World::new(on);
            w.run(10);
            w.file = true;
            w.run(60);
            println!(
                "{on}: the video waits {:.0} ms, 95% {:.0}, 99% {:.0}, longest {:.0}; the file gets {:.1} Mbit/s",
                w.wait(0.5),
                w.wait(0.95),
                w.wait(0.99),
                w.wait(1.0),
                w.mbit(60.0)
            );
            seen.push((w.wait(0.5), w.wait(0.95), w.mbit(60.0)));
        }
        let [(before, _, _), (median, most, file)] = seen[..] else {
            unreachable!()
        };
        assert!(before > 150.0, "{before}");
        assert!(median < 20.0 && most < 60.0, "{median} {most}");
        // 12 Mbit/s are left beside the video
        assert!(file > 6.0, "{file}");
    }

    #[test]
    fn a_wait_of_other_making_slows_nothing_for_long() {
        let mut w = World::new(true);
        w.run(10);
        // Well below what the line takes
        w.file = true;
        w.speed = 5e5;
        w.other = 0.04;
        w.run(12);
        assert_eq!(w.smooth.state.lock().unwrap().control.limit, None);
    }

    #[test]
    fn without_a_stream_nothing_is_asked_or_held_back() {
        let s = Smooth::default();
        s.set(true);
        let (key, t) = (Key([2; 32]), Instant::now());
        for i in 0..100 {
            let asked = s.tick(&[(key, u64::from(i) * 1000)], t + TICK * i);
            assert!(asked.is_empty());
        }
        for i in 0..100u32 {
            s.tick(&[(key, u64::from(i) * 100_000)], t + TICK * (100 + i));
        }
        assert!(s.state.lock().unwrap().peers[&key].on);
        s.set(false);
        assert!(s.tick(&[(key, 0)], t + TICK * 300).is_empty());
        assert!(s.state.lock().unwrap().peers.is_empty());
    }
}
