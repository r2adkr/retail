//! Limits on connections whose other end has not shown who it is. Anyone can
//! open those, and each takes one of the open files the system allows this
//! process, so left alone a few hundred silent ones would stop the server and
//! the VPN with it.
//!
//! A connection is counted from the moment it is accepted until it is let go
//! of (`Slot::release`, once a device's token or a link's secret checked out).
//! While counted it is closed after [`IDLE`] without a byte either way. A new
//! connection is never refused: when its source, or the whole table, is full,
//! an old one of whoever holds the most is closed instead. So a device sharing
//! an attacker's address still gets in, as it needs its slot for a moment only.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::oneshot;
use tokio::time::{Instant, Sleep};

use crate::tls::BoxIo;

/// Longer than the pings inside a tunnel or relayed connection (30 s)
const IDLE: Duration = Duration::from_secs(60);
/// Open files to ask the system for. macOS refuses more than 10240 while its
/// own limit says "unlimited", and gives a service only 256 unasked.
#[cfg(unix)]
const OPEN_FILES: u64 = 10240;

#[derive(Default)]
struct Table {
    /// Per source, oldest first, each with what closes it
    by_ip: HashMap<IpAddr, VecDeque<(u64, oneshot::Sender<()>)>>,
    total: usize,
    next: u64,
}

impl Table {
    fn close_oldest(&mut self, ip: IpAddr) {
        if let Some((_, close)) = self.by_ip.get_mut(&ip).and_then(VecDeque::pop_front) {
            self.total -= 1;
            let _ = close.send(());
        }
        if self.by_ip.get(&ip).is_some_and(VecDeque::is_empty) {
            self.by_ip.remove(&ip);
        }
    }
}

pub(crate) struct Slots {
    table: Mutex<Table>,
    per_ip: usize,
    total: usize,
}

impl Slots {
    /// At most `per_ip` of one source and `total` in all, the latter lower
    /// where the system allows few open files
    pub fn new(per_ip: usize, total: usize) -> Arc<Self> {
        let total = total.min(open_files() / 4).max(8);
        Arc::new(Slots {
            table: Mutex::default(),
            per_ip: per_ip.min(total),
            total,
        })
    }

    /// Counts a new connection from `ip`. This device's own programs are not
    /// counted: the internet tunnel's cloudflared carries many devices.
    pub fn guard(self: &Arc<Self>, io: BoxIo, ip: IpAddr) -> (BoxIo, Slot) {
        if ip.to_canonical().is_loopback() {
            return (io, Slot(None));
        }
        let ip = crate::net::same_network(ip);
        let (close, closed) = oneshot::channel();
        let mut t = self.table.lock().unwrap();
        if t.by_ip.get(&ip).map_or(0, VecDeque::len) >= self.per_ip {
            t.close_oldest(ip);
        } else if t.total >= self.total {
            let largest = t.by_ip.iter().max_by_key(|(_, v)| v.len());
            if let Some(largest) = largest.map(|(ip, _)| *ip) {
                t.close_oldest(largest);
            }
        }
        t.next += 1;
        let id = t.next;
        t.total += 1;
        t.by_ip.entry(ip).or_default().push_back((id, close));
        drop(t);
        let slot = Slot(Some(Arc::new(Held {
            slots: self.clone(),
            ip,
            id,
        })));
        let guarded = Guarded {
            inner: io,
            limits: Some((closed, Box::pin(tokio::time::sleep(IDLE)))),
            slot: slot.clone(),
        };
        (Box::new(guarded), slot)
    }
}

struct Held {
    slots: Arc<Slots>,
    ip: IpAddr,
    id: u64,
}

/// A connection's place in the table, if it has one
#[derive(Clone, Default)]
pub struct Slot(Option<Arc<Held>>);

impl std::fmt::Debug for Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Slot")
            .field(&self.0.as_ref().map(|h| h.id))
            .finish()
    }
}

impl Slot {
    /// The other end is known, or limited elsewhere: no more limits from here
    pub fn release(&self) {
        let Some(held) = &self.0 else { return };
        let mut t = held.slots.table.lock().unwrap();
        let Some(of_ip) = t.by_ip.get_mut(&held.ip) else {
            return;
        };
        let before = of_ip.len();
        of_ip.retain(|(id, _)| *id != held.id);
        let gone = before - of_ip.len();
        if of_ip.is_empty() {
            t.by_ip.remove(&held.ip);
        }
        t.total -= gone;
    }
}

/// A counted connection: fails once closed by the table or idle for too long
struct Guarded {
    inner: BoxIo,
    /// `None` once released
    limits: Option<(oneshot::Receiver<()>, Pin<Box<Sleep>>)>,
    slot: Slot,
}

impl Guarded {
    fn check(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        let Some((closed, idle)) = &mut self.limits else {
            return Ok(());
        };
        match Pin::new(closed).poll(cx) {
            Poll::Ready(Ok(())) => return Err(io::ErrorKind::ConnectionAborted.into()),
            // Released
            Poll::Ready(Err(_)) => self.limits = None,
            Poll::Pending => {
                if idle.as_mut().poll(cx).is_ready() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
            }
        }
        Ok(())
    }

    fn progress(&mut self) {
        if let Some((_, idle)) = &mut self.limits {
            idle.as_mut().reset(Instant::now() + IDLE);
        }
    }
}

impl Drop for Guarded {
    fn drop(&mut self) {
        self.slot.release();
    }
}

impl AsyncRead for Guarded {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.inner).poll_read(cx, buf);
        if r.is_ready() {
            if buf.filled().len() > before {
                self.progress();
            }
            return r;
        }
        self.check(cx)?;
        Poll::Pending
    }
}

impl AsyncWrite for Guarded {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write(cx, buf);
        if r.is_ready() {
            if matches!(r, Poll::Ready(Ok(n)) if n > 0) {
                self.progress();
            }
            return r;
        }
        self.check(cx)?;
        Poll::Pending
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Open files this process may have, raised to what the server wants first
pub fn open_files() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(raise_open_files)
}

#[cfg(unix)]
fn raise_open_files() -> usize {
    let mut l = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `l` is a valid rlimit for both calls
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) != 0 {
            return 256;
        }
        let want = (OPEN_FILES as libc::rlim_t).min(l.rlim_max);
        if l.rlim_cur < want {
            let raised = libc::rlimit {
                rlim_cur: want,
                rlim_max: l.rlim_max,
            };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &raised) == 0 {
                l = raised;
            } else {
                tracing::warn!(
                    "only {} open files allowed: {}",
                    l.rlim_cur,
                    io::Error::last_os_error()
                );
            }
        }
    }
    usize::try_from(l.rlim_cur).unwrap_or(usize::MAX)
}

/// Windows has no such limit on sockets
#[cfg(not(unix))]
fn raise_open_files() -> usize {
    usize::MAX
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

    fn ip(n: u8) -> IpAddr {
        IpAddr::from([192, 0, 2, n])
    }

    fn slots(per_ip: usize, total: usize) -> Arc<Slots> {
        Arc::new(Slots {
            table: Mutex::default(),
            per_ip,
            total,
        })
    }

    fn open(s: &Arc<Slots>, from: IpAddr) -> (BoxIo, Slot, DuplexStream) {
        let (ours, theirs) = tokio::io::duplex(64);
        let (io, slot) = s.guard(Box::new(ours), from);
        (io, slot, theirs)
    }

    async fn is_closed(io: &mut BoxIo) -> bool {
        let read = tokio::time::timeout(Duration::from_millis(1), io.read_u8()).await;
        matches!(read, Ok(Err(_)))
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_source_loses_its_oldest() {
        let s = slots(2, 100);
        let mut a = open(&s, ip(1));
        let mut other = open(&s, ip(2));
        let mut b = open(&s, ip(1));
        let mut c = open(&s, ip(1));
        assert!(is_closed(&mut a.0).await);
        for io in [&mut b.0, &mut c.0, &mut other.0] {
            assert!(!is_closed(io).await);
        }
        drop((a, b, c, other));
        let t = s.table.lock().unwrap();
        assert!(t.total == 0 && t.by_ip.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_table_takes_from_the_largest_holder() {
        let s = slots(10, 4);
        let mut small = open(&s, ip(1));
        let mut large = [open(&s, ip(2)), open(&s, ip(2)), open(&s, ip(2))];
        let mut new = open(&s, ip(3));
        assert!(is_closed(&mut large[0].0).await);
        assert!(!is_closed(&mut small.0).await && !is_closed(&mut new.0).await);
        assert_eq!(s.table.lock().unwrap().total, 4);
    }

    #[tokio::test(start_paused = true)]
    async fn silence_ends_a_connection_until_it_is_released() {
        let s = slots(10, 10);
        let (mut silent, _slot, _far) = open(&s, ip(1));
        let (mut busy, _slot2, mut far) = open(&s, ip(1));
        let (mut known, slot, _far3) = open(&s, ip(1));
        slot.release();
        assert_eq!(s.table.lock().unwrap().total, 2);
        tokio::time::sleep(IDLE / 2).await;
        far.write_all(b"x").await.unwrap();
        assert_eq!(busy.read_u8().await.unwrap(), b'x');
        tokio::time::sleep(IDLE * 3 / 4).await;
        assert!(is_closed(&mut silent).await);
        assert!(!is_closed(&mut busy).await && !is_closed(&mut known).await);
        tokio::time::sleep(IDLE * 2).await;
        assert!(is_closed(&mut busy).await);
        assert!(!is_closed(&mut known).await);
    }

    #[tokio::test]
    async fn local_programs_are_not_counted() {
        let s = slots(1, 1);
        let _a = open(&s, IpAddr::from([127, 0, 0, 1]));
        assert_eq!(s.table.lock().unwrap().total, 0);
    }
}
