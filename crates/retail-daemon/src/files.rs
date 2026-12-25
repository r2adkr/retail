//! Files sent between devices (tray: a device's ⋯ menu → Send a file). The
//! sending tray connects to the receiver's mesh address on `PORT` and sends a
//! header line, `{"name":…,"size":…}`. The receiver's daemon knows the sender
//! by its mesh address (the tunnel and access rules let it in), holds the
//! connection and lists the offer in `status`. Its tray asks the user; on
//! accept the daemon answers `ok` and hands the bytes to that tray, which
//! writes them into the user's Downloads. On decline, or after two minutes,
//! it answers `no`. The daemon itself writes nothing to disk.
//!
//! A sender from 1.4 on puts a `key` in the header, a number it made up. The
//! answer is then `ok 0`, and `saved` follows once the file is in place. When
//! the connection breaks before that, the sender connects again with the same
//! key and `"again":true`, and `ok N` says how many bytes got here: it goes on
//! from there, and nobody is asked again. `gone` means that this end has given
//! up. Older ones on either side do as before.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use retail_proto::api::FileOffer;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

use crate::engine::Engine;

pub const PORT: u16 = retail_proto::FILE_PORT;
const MAX_HEADER: usize = 4096;
const MAX_OFFERS: usize = 16;
/// Of one device, so that it leaves room for the others'
const OFFERS_EACH: usize = 8;
const WAIT: Duration = Duration::from_secs(120);
const CHUNK: usize = 64 * 1024;

/// How long nothing may come before a transfer is given up. The program that
/// saves the file waits a little longer (`retail_proto::FILE_PATIENCE`).
#[derive(Clone, Copy)]
struct Patience {
    /// From a sender that cannot come back
    once: Duration,
    /// From one that can
    again: Duration,
    /// After one that can has closed the connection. It would come back at
    /// once, unless its program ended.
    closed: Duration,
    /// For word that the file is saved, and for a sender that missed it
    end: Duration,
}

const PATIENCE: Patience = Patience {
    once: Duration::from_secs(60),
    again: retail_proto::FILE_PATIENCE,
    closed: Duration::from_secs(30),
    end: Duration::from_secs(120),
};

#[derive(serde::Deserialize)]
struct Header {
    name: String,
    size: u64,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    again: bool,
}

#[derive(Default)]
pub struct Files {
    next: AtomicU64,
    /// One came in, for a program in the same process (Android)
    pub arrived: tokio::sync::Notify,
    pending: Mutex<Vec<Pending>>,
    coming: Arc<Mutex<Vec<Coming>>>,
}

struct Pending {
    offer: FileOffer,
    from: Ipv4Addr,
    key: Option<String>,
    conn: TcpStream,
    /// When the sender stops waiting
    until: Instant,
}

/// An accepted one, until its sender knows how it ended
struct Coming {
    id: u64,
    from: Ipv4Addr,
    key: Option<String>,
    /// Its sender's next connections
    again: mpsc::Sender<TcpStream>,
    saved: Option<oneshot::Sender<()>>,
}

impl Files {
    /// Offers waiting for an answer; ones left too long are declined. Whether
    /// this device is one of the administrator's own now (`we_own`), and so is
    /// another (`own`), may have changed since it asked.
    pub fn offers(
        &self,
        we_own: bool,
        own: impl Fn(Ipv4Addr) -> bool,
        known: impl Fn(Ipv4Addr) -> bool,
    ) -> Vec<FileOffer> {
        let mut pending = self.pending.lock().unwrap();
        let (old, keep): (Vec<_>, Vec<_>) =
            pending.drain(..).partition(|p| p.until <= Instant::now());
        *pending = keep;
        for p in old {
            answer(p.conn, b"no\n");
        }
        let now = |p: &Pending| FileOffer {
            own: own(p.from) && known(p.from),
            guest: we_own && !own(p.from),
            ..p.offer.clone()
        };
        pending.iter().map(now).collect()
    }

    /// The device that offers it
    pub fn from(&self, id: u64) -> Option<Ipv4Addr> {
        let pending = self.pending.lock().unwrap();
        pending.iter().find(|p| p.offer.id == id).map(|p| p.from)
    }

    pub fn decline(&self, id: u64) -> bool {
        match self.take(id) {
            Some(p) => {
                answer(p.conn, b"no\n");
                true
            }
            // It did not get to its place after all
            None => {
                let mut coming = self.coming.lock().unwrap();
                if let Some(c) = coming.iter_mut().find(|c| c.id == id) {
                    c.saved = None;
                }
                false
            }
        }
    }

    /// Takes the offer: what it is, and its bytes as they come. Whoever saves
    /// them says so with `saved`.
    pub fn accept(&self, id: u64) -> Option<(FileOffer, axum::body::Body)> {
        self.accept_with(id, PATIENCE)
    }

    fn accept_with(&self, id: u64, patience: Patience) -> Option<(FileOffer, axum::body::Body)> {
        let p = self.take(id)?;
        let (again, conns) = mpsc::channel(1);
        let (saved, end) = oneshot::channel();
        let (out, body) = mpsc::channel(2);
        self.coming.lock().unwrap().push(Coming {
            id,
            from: p.from,
            key: p.key.clone(),
            again,
            saved: Some(saved),
        });
        let (coming, size, can) = (self.coming.clone(), p.offer.size, p.key.is_some());
        tokio::spawn(async move {
            let t = Transfer {
                conn: p.conn,
                conns,
                can,
                patience,
            };
            t.run(size, out, end).await;
            coming.lock().unwrap().retain(|c| c.id != id);
        });
        let bytes = futures_util::stream::unfold(body, |mut body| async move {
            body.recv().await.map(|b| (b, body))
        });
        Some((p.offer, axum::body::Body::from_stream(bytes)))
    }

    /// The accepted file `id` is in its place, which its sender is told
    pub fn saved(&self, id: u64) {
        let mut coming = self.coming.lock().unwrap();
        let of = coming.iter_mut().find(|c| c.id == id);
        if let Some(saved) = of.and_then(|c| c.saved.take()) {
            let _ = saved.send(());
        }
    }

    /// Whether an accepted file is still on its way
    pub fn in_use(&self) -> bool {
        self.coming
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.saved.is_some())
    }

    /// Hands a sender that comes back to its transfer
    fn back(&self, from: Ipv4Addr, key: &str, conn: TcpStream) {
        let of = {
            let coming = self.coming.lock().unwrap();
            let of = coming
                .iter()
                .find(|c| c.from == from && c.key.as_deref() == Some(key));
            of.map(|c| c.again.clone())
        };
        // One that is full has a newer connection than it knows of already;
        // the sender tries again
        let left = match of {
            Some(again) => match again.try_send(conn) {
                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => return,
                Err(mpsc::error::TrySendError::Closed(conn)) => conn,
            },
            None => conn,
        };
        answer(left, b"gone\n");
    }

    /// The next network may have another device at a sender's address
    pub fn clear(&self) {
        self.pending.lock().unwrap().clear();
    }

    /// The offer and its connection, which the caller answers
    fn take(&self, id: u64) -> Option<Pending> {
        let mut pending = self.pending.lock().unwrap();
        let i = pending.iter().position(|p| p.offer.id == id)?;
        Some(pending.remove(i))
    }
}

/// An accepted file on its way here
struct Transfer {
    conn: TcpStream,
    /// The sender's next connections
    conns: mpsc::Receiver<TcpStream>,
    /// Whether it can come back
    can: bool,
    patience: Patience,
}

impl Transfer {
    /// Hands `size` bytes to `out`, then waits for word that they are saved
    async fn run(
        mut self,
        size: u64,
        out: mpsc::Sender<std::io::Result<axum::body::Bytes>>,
        end: oneshot::Receiver<()>,
    ) {
        let mut left = size;
        self.go(0).await;
        while left > 0 {
            let mut buf = vec![0u8; CHUNK.min(usize::try_from(left).unwrap_or(CHUNK))];
            let patience = match self.can {
                true => self.patience.again,
                false => self.patience.once,
            };
            let got = tokio::select! {
                r = tokio::time::timeout(patience, self.conn.read(&mut buf)) => r,
                Some(conn) = self.conns.recv() => {
                    self.conn = conn;
                    self.go(size - left).await;
                    continue;
                }
                // Whoever saves it has given up
                _ = out.closed() => return,
            };
            match got {
                Ok(Ok(n)) if n > 0 => {
                    buf.truncate(n);
                    left -= n as u64;
                    if out.send(Ok(buf.into())).await.is_err() {
                        return;
                    }
                }
                // One that left before it sent anything does not
                Ok(_) if self.can && left < size && self.returned(&out).await => {
                    self.go(size - left).await;
                }
                _ => {
                    let e = std::io::Error::other("the sender stopped");
                    let _ = out.send(Err(e)).await;
                    return;
                }
            }
        }
        // That was all of it
        drop(out);
        if self.can {
            self.finish(size, end).await;
        }
    }

    /// Whether a sender that closed the connection comes back
    async fn returned(&mut self, out: &mpsc::Sender<std::io::Result<axum::body::Bytes>>) -> bool {
        let next = tokio::time::timeout(self.patience.closed, self.conns.recv());
        let next = tokio::select! {
            c = next => c.ok().flatten(),
            _ = out.closed() => None,
        };
        next.is_some_and(|conn| {
            self.conn = conn;
            true
        })
    }

    /// Asks for the bytes from `at` on. A connection that breaks meanwhile
    /// shows when it is read.
    async fn go(&mut self, at: u64) {
        let word = match self.can {
            true => format!("ok {at}\n"),
            false => "ok\n".to_string(),
        };
        self.say(&word).await;
    }

    async fn say(&mut self, word: &str) {
        let said = self.conn.write_all(word.as_bytes());
        let _ = tokio::time::timeout(Duration::from_secs(5), said).await;
    }

    /// Tells the sender once the file is saved, also one that comes back for
    /// it. If it is not saved, the connection closes without a word.
    async fn finish(&mut self, size: u64, end: oneshot::Receiver<()>) {
        let mut end = std::pin::pin!(tokio::time::timeout(self.patience.end, end));
        loop {
            tokio::select! {
                r = &mut end => match r {
                    Ok(Ok(())) => break,
                    _ => return,
                },
                Some(conn) = self.conns.recv() => {
                    self.conn = conn;
                    self.go(size).await;
                }
            }
        }
        self.say("saved\n").await;
        let _ = self.conn.shutdown().await;
        let until = tokio::time::Instant::now() + self.patience.end;
        while let Ok(Some(conn)) = tokio::time::timeout_at(until, self.conns.recv()).await {
            self.conn = conn;
            self.say("saved\n").await;
            let _ = self.conn.shutdown().await;
        }
    }
}

fn answer(mut conn: TcpStream, word: &'static [u8]) {
    tokio::spawn(async move {
        let _ = tokio::time::timeout(Duration::from_secs(5), conn.write_all(word)).await;
    });
}

/// Until `stop` turns true (the session ends)
pub async fn serve(
    engine: Arc<Engine>,
    files: Arc<Files>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let listener = match TcpListener::bind((engine.self_ip(), PORT)).await {
        Ok(l) => l,
        Err(e) => {
            // Receiving files is not worth restarting the session for
            tracing::warn!("cannot receive files: {e}");
            return Ok(());
        }
    };
    // Windows lets no one in otherwise
    let _inbound = crate::firewall::Inbound::take();
    let callers = Arc::new(Callers::default());
    loop {
        let accepted = tokio::select! {
            r = listener.accept() => r,
            _ = stop.wait_for(|s| *s) => return Ok(()),
        };
        let Ok((conn, from)) = accepted else {
            // Out of files, say: at once again would be a busy loop
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let Some(caller) = callers.enter(from.ip()) else {
            continue;
        };
        let (engine, files) = (engine.clone(), files.clone());
        tokio::spawn(async move {
            let _caller = caller;
            if let Err(e) = offer(&engine, &files, conn, from).await {
                tracing::debug!(%from, "file offer: {e:#}");
            }
        });
    }
}

/// Connections whose header is still being read, by address. A device that
/// opens many and says nothing must not use up this process's files.
#[derive(Default)]
pub struct Callers(Mutex<Vec<IpAddr>>);

pub struct Caller(Arc<Callers>, IpAddr);

impl Callers {
    const PER_DEVICE: usize = 4;
    const ALL: usize = 32;

    pub fn enter(self: &Arc<Self>, from: IpAddr) -> Option<Caller> {
        let mut now = self.0.lock().unwrap();
        let mine = now.iter().filter(|ip| **ip == from).count();
        if mine >= Self::PER_DEVICE || now.len() >= Self::ALL {
            return None;
        }
        now.push(from);
        Some(Caller(self.clone(), from))
    }
}

impl Drop for Caller {
    fn drop(&mut self) {
        let mut now = self.0.0.lock().unwrap();
        if let Some(i) = now.iter().position(|ip| *ip == self.1) {
            now.swap_remove(i);
        }
    }
}

async fn offer(
    engine: &Engine,
    files: &Files,
    mut conn: TcpStream,
    from: SocketAddr,
) -> Result<()> {
    let IpAddr::V4(ip) = from.ip() else {
        bail!("not a mesh address")
    };
    let peer = engine.find_ssh_peer(&ip.to_string())?;
    // A device calls itself what it likes, also like another one. The name in
    // the network is its alone.
    let hostname = if peer.own { peer.hostname } else { peer.name };
    let allowed = engine.takes_files_from(ip);
    let header = header(&mut conn).await?;
    if !allowed {
        tracing::info!(from = %hostname, "a file offer is refused: its groups do not allow any");
        answer(conn, b"no\n");
        return Ok(());
    }
    files.arrive(header, hostname, ip, conn)
}

/// The line a sender begins with. It waits for the answer before it sends
/// more, so this reads the line only.
async fn header(conn: &mut TcpStream) -> Result<Header> {
    let mut line = Vec::with_capacity(256);
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut b = [0u8; 1];
        while line.len() < MAX_HEADER {
            if conn.read(&mut b).await? == 0 {
                bail!("closed before the header");
            }
            if b[0] == b'\n' {
                return Ok(());
            }
            line.push(b[0]);
        }
        bail!("header too long")
    })
    .await
    .context("no header")??;
    serde_json::from_slice(&line).context("bad header")
}

impl Files {
    fn arrive(
        &self,
        header: Header,
        hostname: String,
        ip: Ipv4Addr,
        conn: TcpStream,
    ) -> Result<()> {
        if let (Some(key), true) = (&header.key, header.again) {
            self.back(ip, key, conn);
            return Ok(());
        }
        let name = safe_name(&header.name).context("no usable file name")?;
        // Without a tray nobody asks for the list, which is what declines old ones
        self.offers(true, |_| false, |_| true);
        let mut pending = self.pending.lock().unwrap();
        let of_it = pending.iter().filter(|p| p.from == ip).count();
        if pending.len() >= MAX_OFFERS || of_it >= OFFERS_EACH {
            drop(pending);
            answer(conn, b"busy\n");
            return Ok(());
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        tracing::info!(from = %hostname, %name, size = header.size, "a file is offered");
        let offer = FileOffer {
            id,
            from: hostname,
            name,
            size: header.size,
            own: false,
            guest: false,
        };
        pending.push(Pending {
            offer,
            from: ip,
            key: header.key,
            conn,
            until: Instant::now() + WAIT,
        });
        drop(pending);
        self.arrived.notify_one();
        Ok(())
    }
}

/// A plain file name: no folders, no control characters, nothing Windows
/// refuses, nothing that turns the text around (`exe.jpg` for `gpj.exe`), at
/// most 200 characters
pub fn safe_name(name: &str) -> Option<String> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let clean: String = base
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        .filter(|c| !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .take(200)
        .collect();
    // Hidden or relative names become plain ones
    let clean = clean
        .trim()
        .trim_start_matches('.')
        .trim_end_matches(['.', ' '])
        .to_string();
    let stem = clean.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit());
    (!clean.is_empty() && !reserved).then_some(clean)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_unanswered_offer_is_declined_and_dropped() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut sender = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
        let conn = l.accept().await.unwrap().0;
        let files = Files::default();
        files.pending.lock().unwrap().push(Pending {
            offer: FileOffer {
                id: 1,
                from: "pc".into(),
                name: "a.txt".into(),
                size: 1,
                own: false,
                guest: false,
            },
            from: Ipv4Addr::LOCALHOST,
            key: None,
            conn,
            until: Instant::now(),
        });
        assert!(files.offers(true, |_| true, |_| true).is_empty());
        let mut got = String::new();
        sender.read_to_string(&mut got).await.unwrap();
        assert_eq!(got, "no\n");
    }

    #[tokio::test]
    async fn whose_device_it_is_is_asked_each_time() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _sender = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
        let (conn, _) = l.accept().await.unwrap();
        let files = Files::default();
        files.pending.lock().unwrap().push(Pending {
            offer: FileOffer {
                id: 1,
                from: "pc".into(),
                name: "a.txt".into(),
                size: 1,
                own: false,
                guest: false,
            },
            from: Ipv4Addr::new(100, 64, 0, 2),
            key: None,
            conn,
            until: Instant::now() + WAIT,
        });
        assert!(files.offers(true, |ip| ip == Ipv4Addr::new(100, 64, 0, 2), |_| true)[0].own);
        assert!(!files.offers(true, |_| true, |_| false)[0].own, "its first");
        let now = &files.offers(true, |_| false, |_| true)[0];
        assert!(!now.own && now.guest, "it left the group since");
        let now = &files.offers(false, |_| false, |_| true)[0];
        assert!(!now.own && !now.guest, "this one left it too");
    }

    const A: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 2);
    const B: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 3);
    const QUICK: Patience = Patience {
        once: Duration::from_millis(300),
        again: Duration::from_secs(5),
        closed: Duration::from_millis(300),
        end: Duration::from_millis(500),
    };

    /// A device that connects from `from` and says `header`
    async fn call(files: &Files, from: Ipv4Addr, header: serde_json::Value) -> TcpStream {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let c = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
        let conn = l.accept().await.unwrap().0;
        let header = serde_json::from_value(header).unwrap();
        files.arrive(header, "pc".into(), from, conn).unwrap();
        c
    }

    #[tokio::test]
    async fn one_device_leaves_room_for_others() {
        let files = Files::default();
        let offer = || serde_json::json!({"name": "a.txt", "size": 1});
        let mut held = Vec::new();
        for _ in 0..OFFERS_EACH {
            held.push(call(&files, A, offer()).await);
        }
        assert_eq!(line(&mut call(&files, A, offer()).await).await, "busy");
        held.push(call(&files, B, offer()).await);
        assert_eq!(
            files.offers(true, |_| false, |_| true).len(),
            OFFERS_EACH + 1
        );
    }

    async fn line(c: &mut TcpStream) -> String {
        let mut got = Vec::new();
        let read = async {
            while let Ok(b) = c.read_u8().await
                && b != b'\n'
            {
                got.push(b);
            }
        };
        tokio::time::timeout(Duration::from_secs(5), read)
            .await
            .expect("an answer");
        String::from_utf8(got).unwrap()
    }

    /// Whoever saves the file, reading all of it
    fn save(
        body: axum::body::Body,
    ) -> tokio::task::JoinHandle<Result<axum::body::Bytes, axum::Error>> {
        tokio::spawn(axum::body::to_bytes(body, usize::MAX))
    }

    #[tokio::test]
    async fn a_transfer_goes_on_over_the_next_connection() {
        let files = Files::default();
        let first = serde_json::json!({"name": "a", "size": 10, "key": "k"});
        let again = serde_json::json!({"name": "a", "size": 10, "key": "k", "again": true});
        let mut one = call(&files, A, first.clone()).await;
        let mut early = call(&files, A, again.clone()).await;
        assert_eq!(line(&mut early).await, "gone", "nobody took it yet");
        let body = files.accept_with(1, QUICK).unwrap().1;
        assert!(files.in_use());
        let whole = save(body);
        assert_eq!(line(&mut one).await, "ok 0");
        one.write_all(b"0123").await.unwrap();
        // What was sent and did not get here is asked for again
        for (from, key) in [(B, "k"), (A, "other")] {
            let not = serde_json::json!({"name": "a", "size": 10, "key": key, "again": true});
            let mut c = call(&files, from, not).await;
            assert_eq!(line(&mut c).await, "gone", "someone else's");
        }
        // The old connection need not have ended
        let mut two = call(&files, A, again.clone()).await;
        assert_eq!(line(&mut two).await, "ok 4");
        two.write_all(b"45").await.unwrap();
        two.shutdown().await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut three = call(&files, A, again.clone()).await;
        assert_eq!(line(&mut three).await, "ok 6");
        three.write_all(b"6789").await.unwrap();
        assert_eq!(whole.await.unwrap().unwrap(), &b"0123456789"[..]);
        // The word was lost, too
        files.saved(1);
        assert!(!files.in_use());
        assert_eq!(line(&mut three).await, "saved");
        let mut four = call(&files, A, again.clone()).await;
        assert_eq!(line(&mut four).await, "saved");
        assert!(
            files.offers(true, |_| true, |_| true).is_empty(),
            "nobody is asked again"
        );
        // And in the end it is forgotten
        tokio::time::sleep(QUICK.end * 2).await;
        assert!(files.coming.lock().unwrap().is_empty());
        let mut five = call(&files, A, again).await;
        assert_eq!(line(&mut five).await, "gone");
    }

    #[tokio::test]
    async fn a_transfer_that_cannot_go_on_ends() {
        let files = Files::default();
        let key = serde_json::json!({"name": "a", "size": 10, "key": "k"});
        // Its sender's program ended
        let mut c = call(&files, A, key.clone()).await;
        let whole = save(files.accept_with(1, QUICK).unwrap().1);
        assert_eq!(line(&mut c).await, "ok 0");
        c.write_all(b"0").await.unwrap();
        drop(c);
        assert!(whole.await.unwrap().is_err());
        // It left before it was taken: at once
        let c = call(&files, A, key.clone()).await;
        drop(c);
        let start = Instant::now();
        let whole = save(files.accept_with(2, PATIENCE).unwrap().1);
        assert!(whole.await.unwrap().is_err());
        assert!(start.elapsed() < Duration::from_secs(5));
        // Whoever saves it gave up
        let mut c = call(&files, A, key.clone()).await;
        drop(files.accept_with(3, QUICK).unwrap().1);
        assert_eq!(line(&mut c).await, "ok 0");
        assert_eq!(line(&mut c).await, "", "closed");
        // It did not get to its place
        let mut c = call(&files, A, key.clone()).await;
        let whole = save(files.accept_with(4, PATIENCE).unwrap().1);
        assert_eq!(line(&mut c).await, "ok 0");
        c.write_all(b"0123456789").await.unwrap();
        assert!(whole.await.unwrap().is_ok());
        assert!(!files.decline(4));
        assert_eq!(line(&mut c).await, "", "closed without a word");
        // An older sender is silent
        let old = serde_json::json!({"name": "a", "size": 10});
        let mut c = call(&files, A, old).await;
        let whole = save(files.accept_with(5, QUICK).unwrap().1);
        assert_eq!(line(&mut c).await, "ok");
        assert!(whole.await.unwrap().is_err());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!files.in_use());
        assert!(files.coming.lock().unwrap().is_empty());
    }

    /// The real sender, over connections that break
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_gets_through_a_bad_connection() {
        let data: Arc<Vec<u8>> = Arc::new((0..20_000_000u32).map(|i| (i % 251) as u8).collect());
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let far = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (addr, behind) = (l.local_addr().unwrap(), far.local_addr().unwrap());
        // What is between them: each connection breaks a little later
        let breaks = Arc::new(AtomicU64::new(0));
        let count = breaks.clone();
        tokio::spawn(async move {
            loop {
                let mut a = l.accept().await.unwrap().0;
                let mut b = TcpStream::connect(behind).await.unwrap();
                let n = count.fetch_add(1, Ordering::Relaxed);
                let pass = async {
                    let (mut ar, mut aw) = a.split();
                    let (mut br, mut bw) = b.split();
                    let mut some = (&mut ar).take(1_000_000 << n);
                    let up = tokio::io::copy(&mut some, &mut bw);
                    let down = tokio::io::copy(&mut br, &mut aw);
                    tokio::select! { _ = up => {}, _ = down => {} }
                };
                pass.await;
            }
        });
        let files = Arc::new(Files::default());
        let at = files.clone();
        tokio::spawn(async move {
            loop {
                let mut conn = far.accept().await.unwrap().0;
                if let Ok(h) = header(&mut conn).await {
                    at.arrive(h, "pc".into(), A, conn).unwrap();
                }
            }
        });
        let from = data.clone();
        let sent = tokio::task::spawn_blocking(move || {
            let mut file = std::io::Cursor::new(&from[..]);
            let size = from.len() as u64;
            retail_client::send::send_at(addr, "a.bin", &mut file, size, &mut |_| {})
        });
        files.arrived.notified().await;
        let (offer, body) = files.accept(1).unwrap();
        assert_eq!(offer.size, 20_000_000);
        let got = save(body).await.unwrap().unwrap();
        assert!(got[..] == data[..]);
        files.saved(1);
        assert_eq!(sent.await.unwrap(), Ok(true));
        assert!(breaks.load(Ordering::Relaxed) >= 4);
        assert!(files.offers(true, |_| true, |_| true).is_empty());
    }

    #[test]
    fn one_device_cannot_take_every_connection() {
        let callers = Arc::new(Callers::default());
        let ip = |n| IpAddr::V4(Ipv4Addr::new(100, 64, 0, n));
        let mut held: Vec<_> = (0..Callers::PER_DEVICE)
            .map(|_| callers.enter(ip(2)).unwrap())
            .collect();
        assert!(callers.enter(ip(2)).is_none());
        assert!(callers.enter(ip(3)).is_some(), "others still get through");
        held.pop();
        assert!(callers.enter(ip(2)).is_some(), "one ended");
    }

    #[test]
    fn names_are_plain() {
        assert_eq!(safe_name("photo.jpg").as_deref(), Some("photo.jpg"));
        assert_eq!(safe_name("../../etc/passwd").as_deref(), Some("passwd"));
        assert_eq!(
            safe_name("C:\\Windows\\evil.exe").as_deref(),
            Some("evil.exe")
        );
        assert_eq!(
            safe_name("a\u{1b}[31mb?.txt").as_deref(),
            Some("a[31mb.txt")
        );
        assert_eq!(
            safe_name("photo\u{202e}gpj.exe").as_deref(),
            Some("photogpj.exe")
        );
        assert_eq!(safe_name(".bashrc").as_deref(), Some("bashrc"));
        assert_eq!(safe_name("CON.txt"), None);
        assert_eq!(safe_name("com1"), None);
        assert_eq!(safe_name("..."), None);
        assert_eq!(safe_name("report. "), Some("report".into()));
    }
}
