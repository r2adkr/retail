//! Upload limit: keeps what this device sends under its line's upload speed,
//! so the queue is not in the router, where a download fills it and every
//! packet behind waits (bufferbloat). Over the limit, big packets are dropped
//! and their TCP senders slow down; small ones (games, calls, ACKs, DNS) still
//! go, within a bounded debt. TCP leaves the last quarter of the allowance
//! alone: a video over UDP comes in bursts, and what is dropped of it is
//! missing from the picture. Not beside a download over UDP (QUIC), which
//! takes the whole line and would leave TCP next to nothing.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// At most this size (IP packet) counts as small
pub const SMALL: usize = 300;

pub struct Limiter {
    /// Bytes per second, 0 when off
    rate: AtomicU64,
    bucket: Mutex<Bucket>,
}

struct Bucket {
    /// Holds at most this much
    burst: f64,
    tokens: f64,
    last: Instant,
    /// Bytes other than TCP in about the last second
    other: f64,
}

impl Default for Limiter {
    fn default() -> Self {
        Limiter {
            rate: AtomicU64::new(0),
            bucket: Mutex::new(Bucket {
                burst: 0.0,
                tokens: 0.0,
                last: Instant::now(),
                other: 0.0,
            }),
        }
    }
}

impl Limiter {
    /// `None` or 0 turns it off
    pub fn set_mbit(&self, mbit: Option<u32>) {
        let rate = u64::from(mbit.unwrap_or(0)) * 1_000_000 / 8;
        self.rate.store(rate, Ordering::Relaxed);
        let mut b = self.bucket.lock().unwrap();
        *b = Bucket {
            burst: burst(rate),
            tokens: burst(rate),
            last: Instant::now(),
            other: 0.0,
        };
    }

    /// In bytes per second, for a rate that changes often (`smooth`). A burst
    /// is shorter here: it waits in the line's queue before a stream.
    pub fn set_rate(&self, rate: Option<u64>) {
        let rate = rate.unwrap_or(0);
        let mut b = self.bucket.lock().unwrap();
        self.rate.store(rate, Ordering::Relaxed);
        b.burst = (rate as f64 * 0.01).max(32768.0);
        b.tokens = b.tokens.min(b.burst);
    }

    pub fn on(&self) -> bool {
        self.rate.load(Ordering::Relaxed) != 0
    }

    /// Whether a packet of `len` bytes may go now. `tcp`: its sender slows
    /// down if not.
    pub fn allow(&self, len: usize, tcp: bool) -> bool {
        self.allow_at(len, tcp, Instant::now())
    }

    /// The same for an IPv4 packet
    pub fn allow_packet(&self, p: &[u8]) -> bool {
        self.allow(p.len(), p.get(9) == Some(&6))
    }

    /// The bytes that go within `time`
    pub fn in_time(&self, time: Duration) -> usize {
        (self.rate.load(Ordering::Relaxed) as f64 * time.as_secs_f64()) as usize
    }

    /// How long until a packet of `len` bytes may go
    pub fn wait(&self, len: usize) -> Duration {
        let rate = self.rate.load(Ordering::Relaxed);
        let b = self.bucket.lock().unwrap();
        let missing = len as f64 - b.tokens;
        if rate == 0 || missing <= 0.0 {
            return Duration::ZERO;
        }
        let due = Duration::from_secs_f64(missing / rate as f64);
        due.saturating_sub(b.last.elapsed())
    }

    pub(crate) fn allow_at(&self, len: usize, tcp: bool, now: Instant) -> bool {
        let rate = self.rate.load(Ordering::Relaxed);
        if rate == 0 {
            return true;
        }
        let mut b = self.bucket.lock().unwrap();
        let burst = b.burst;
        let dt = now.saturating_duration_since(b.last).as_secs_f64();
        b.last = now;
        b.tokens = (b.tokens + dt * rate as f64).min(burst);
        b.other *= (-dt).exp();
        let len = len as f64;
        let floor = if len <= SMALL as f64 {
            -burst / 2.0
        } else if tcp && b.other < 0.85 * rate as f64 {
            burst / 4.0
        } else {
            0.0
        };
        if b.tokens - len >= floor {
            b.tokens -= len;
            if !tcp {
                b.other += len;
            }
            true
        } else {
            false
        }
    }
}

/// About 30 ms at the rate, but room for a few full GSO bursts at low rates
fn burst(rate: u64) -> f64 {
    (rate as f64 * 0.03).max(4.0 * 65536.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_to_the_rate_and_lets_small_packets_through() {
        let l = Limiter::default();
        assert!(l.allow(1500, false));
        l.set_mbit(Some(80)); // 10 MB/s
        let t0 = Instant::now();
        // One second of 1500-byte packets offered at twice the rate
        let mut sent = 0usize;
        for i in 0..13_333 {
            if l.allow_at(1500, false, t0 + Duration::from_micros(i * 75)) {
                sent += 1500;
            }
        }
        let limit = 10_000_000.0 + burst(10_000_000);
        assert!(
            sent as f64 <= limit && sent as f64 > 0.9 * 10_000_000.0,
            "{sent}"
        );
        // Bulk is refused now, a game's packet is not
        let later = t0 + Duration::from_secs(1);
        let bulk = (0..10).filter(|_| l.allow_at(1500, false, later));
        assert!(bulk.count() <= 1);
        assert!(l.allow_at(120, false, later));
        // ...but small packets cannot run up an endless debt
        let flood = (0..100_000)
            .filter(|_| l.allow_at(120, false, later))
            .count();
        assert!(flood * 120 <= burst(10_000_000) as usize, "{flood}");
        l.set_mbit(None);
        assert!(!l.on() && l.allow(1500, false));
    }

    /// A download from this device takes what a video over UDP leaves
    #[test]
    fn a_video_loses_nothing_to_tcp() {
        for frames in [60, 0] {
            let l = Limiter::default();
            l.set_mbit(Some(50));
            let (t0, us) = (Instant::now(), Duration::from_micros);
            let (mut tcp, mut udp, mut lost) = (0u64, 0u64, 0);
            // For 10 s: TCP at twice the rate, and 20 Mbit/s in 40 packets at once
            let mut frame = 0;
            for i in 0..96_000 {
                let at = us(i * 104);
                if frames > 0 && at >= us(frame * 1_000_000 / frames) {
                    frame += 1;
                    for _ in 0..40 {
                        match l.allow_at(1050, false, t0 + at) {
                            true => udp += 1050,
                            false => lost += 1,
                        }
                    }
                }
                if l.allow_at(1300, true, t0 + at) {
                    tcp += 1300;
                }
            }
            assert_eq!(lost, 0, "of {frame} pictures");
            let all = (tcp + udp) as f64;
            assert!(all <= 62_500_000.0 + burst(6_250_000), "{all}");
            assert!(all > 0.9 * 62_500_000.0, "{all}");
        }
    }

    /// QUIC slows down as TCP does, once something is dropped
    #[test]
    fn a_download_over_udp_leaves_tcp_a_share() {
        let l = Limiter::default();
        l.set_mbit(Some(50));
        let t0 = Instant::now();
        // TCP and the other: bytes per second, what is due, when it may slow
        // down again, and what got through
        let mut flows = [(1e6, 0.0, 0, 0u64), (6e6, 0.0, 0, 0)];
        for i in 0..600_000 {
            let at = t0 + Duration::from_micros(i * 100);
            for (n, (rate, due, again, through)) in flows.iter_mut().enumerate() {
                *rate += 100.0;
                *due += *rate / 10_000.0;
                while *due >= 1300.0 {
                    *due -= 1300.0;
                    if l.allow_at(1300, n == 0, at) {
                        *through += 1300;
                    } else if i >= *again {
                        *rate *= 0.7;
                        *again = i + 200;
                    }
                }
            }
        }
        let [tcp, other] = flows.map(|f| f.3 as f64);
        assert!(tcp + other > 0.8 * 60.0 * 6_250_000.0, "{tcp} {other}");
        assert!(tcp > 0.1 * other, "{tcp} {other}");
    }
}
