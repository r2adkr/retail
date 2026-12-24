//! Sending a file or a folder to another device: straight to its mesh address
//! (see the daemon's files.rs). A folder goes as a zip. When the connection
//! breaks, it goes on from where it was.

use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::i18n::{tr, trf};

/// How far a transfer is
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Making a folder's zip
    Compressing,
    /// The other device has not answered yet
    Waiting,
    Sending {
        done: u64,
        total: u64,
    },
    /// The connection broke: trying to go on
    Reconnecting,
}

/// Sends the file or folder at `path`. Says how it goes to `on`, with the name
/// it is sent under. `Ok(false)` when the other side said no.
pub fn send_path(
    ip: Ipv4Addr,
    path: &Path,
    on: &mut dyn FnMut(&str, Step),
) -> Result<bool, String> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    // Kept until it is sent
    let zip = if path.is_dir() {
        on(&file_name(path), Step::Compressing);
        Some(Zip::new(path, NEXT.fetch_add(1, Ordering::Relaxed))?)
    } else {
        None
    };
    let path = (zip.as_ref()).map_or(path.to_path_buf(), |z| z.file.clone());
    let name = file_name(&path);
    on(&name, Step::Waiting);
    let mut file = std::fs::File::open(&path).map_err(|e| e.to_string())?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    // An open file stays without its name, and then goes however this program
    // ends. Windows does not remove one that is open.
    #[cfg(unix)]
    drop(zip);
    send_from(ip, &name, &mut file, size, &mut |step| on(&name, step))
}

/// How it ended in a sentence, and whether it failed
pub fn outcome(name: &str, device: &str, result: &Result<bool, String>) -> (String, bool) {
    let args: [(&str, &dyn std::fmt::Display); 2] = [("name", &name), ("device", &device)];
    match result {
        Ok(true) => (trf("{name} was sent to {device}.", &args), false),
        Ok(false) => (trf("{device} declined {name}.", &args), true),
        Err(e) => (
            trf(
                "Could not send {name}: {error}",
                &[("name", &name), ("error", e)],
            ),
            true,
        ),
    }
}

/// Which end of a copy failed
#[derive(Debug)]
pub enum Failed {
    Reading(std::io::Error),
    Writing(std::io::Error),
}

/// Copies `len` bytes (or to the end), telling `on` how many so far
pub fn copy(
    from: &mut impl Read,
    to: &mut impl Write,
    len: u64,
    on: &mut dyn FnMut(u64),
) -> Result<u64, Failed> {
    let mut buf = vec![0u8; 256 * 1024];
    let mut done = 0u64;
    while done < len {
        let want = (len - done).min(buf.len() as u64) as usize;
        let n = match from.read(&mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Failed::Reading(e)),
        };
        to.write_all(&buf[..n]).map_err(Failed::Writing)?;
        done += n as u64;
        on(done);
    }
    Ok(done)
}

pub fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// An archive of a folder (a macOS app is one too), in a private temporary
/// folder that goes with it
struct Zip {
    dir: PathBuf,
    file: PathBuf,
}

impl Zip {
    fn new(path: &Path, n: u64) -> Result<Self, String> {
        // A whole drive has no name
        let name = Some(file_name(path)).filter(|n| !n.is_empty());
        let name = name.unwrap_or_else(|| "files".into());
        let dir = roomy().join(format!("retail-send-{}-{n}", std::process::id()));
        #[cfg(unix)]
        let private = {
            use std::os::unix::fs::DirBuilderExt;
            let mut b = std::fs::DirBuilder::new();
            b.mode(0o700);
            b
        };
        #[cfg(not(unix))]
        let private = std::fs::DirBuilder::new();
        // Left by a program that ended while it made one
        let _ = std::fs::remove_dir_all(&dir);
        private.create(&dir).map_err(|e| e.to_string())?;
        let file = dir.join(format!("{name}.zip"));
        let zip = Zip { dir, file };
        #[cfg(not(target_os = "macos"))]
        crate::pack::folder(path, &name, &zip.file)?;
        // What Finder's Compress does: links, permissions and signatures stay
        #[cfg(target_os = "macos")]
        {
            let out = std::process::Command::new("/usr/bin/ditto")
                .args(["-c", "-k", "--sequesterRsrc", "--keepParent"])
                // The best takes longer than sending the few percent it saves
                .args(["--zlibCompressionLevel", "3"])
                .arg(path)
                .arg(&zip.file)
                .output()
                .map_err(|e| e.to_string())?;
            if !out.status.success() {
                let said = String::from_utf8_lossy(&out.stderr);
                return Err(said.lines().next().unwrap_or("ditto").to_string());
            }
        }
        Ok(zip)
    }
}

/// Where a large file may lie for a while
fn roomy() -> PathBuf {
    // On many Linux systems /tmp is in memory
    if cfg!(target_os = "linux") && std::env::var_os("TMPDIR").is_none() {
        let dir = PathBuf::from("/var/tmp");
        if dir.is_dir() {
            return dir;
        }
    }
    std::env::temp_dir()
}

impl Drop for Zip {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// How long the sending side waits
#[derive(Clone, Copy)]
struct Times {
    /// For a connection, and for the first word on one that follows
    connect: Duration,
    /// For the user on the other side, who has two minutes
    answer: Duration,
    /// With not a byte leaving. A new connection comes up much sooner after a
    /// break than TCP tries the old one again.
    stuck: Duration,
    /// The same where the other side takes no second connection
    stuck_once: Duration,
    /// For word that the file is saved
    saved: Duration,
    /// For a broken connection to come back
    back: Duration,
}

const TIMES: Times = Times {
    connect: Duration::from_secs(8),
    answer: Duration::from_secs(150),
    stuck: Duration::from_secs(15),
    stuck_once: Duration::from_secs(60),
    saved: Duration::from_secs(60),
    back: retail_proto::FILE_PATIENCE,
};

/// Sends the `size` bytes `file` gives, as a file called `name`.
/// `Ok(false)` when the other side said no.
pub fn send_from(
    ip: Ipv4Addr,
    name: &str,
    file: &mut (impl Read + Seek),
    size: u64,
    on: &mut dyn FnMut(Step),
) -> Result<bool, String> {
    let addr = SocketAddr::from((ip, retail_proto::FILE_PORT));
    send_at(addr, name, file, size, on)
}

/// The same to any address, for tests
pub fn send_at(
    addr: SocketAddr,
    name: &str,
    file: &mut (impl Read + Seek),
    size: u64,
    on: &mut dyn FnMut(Step),
) -> Result<bool, String> {
    send_on(addr, name, file, size, TIMES, on)
}

/// A connection to the other side, which has answered
struct Link {
    conn: TcpStream,
    reader: BufReader<TcpStream>,
}

impl Link {
    fn open(addr: SocketAddr, connect: Duration) -> std::io::Result<Link> {
        let conn = TcpStream::connect_timeout(&addr, connect)?;
        conn.set_write_timeout(Some(connect)).ok();
        let reader = BufReader::new(conn.try_clone()?);
        Ok(Link { conn, reader })
    }

    /// Its answer to `header`
    fn ask(&mut self, header: &str, wait: Duration) -> std::io::Result<String> {
        self.conn.write_all(format!("{header}\n").as_bytes())?;
        self.word(wait)
    }

    /// The next line it says, empty once it has closed the connection
    fn word(&mut self, wait: Duration) -> std::io::Result<String> {
        self.conn.set_read_timeout(Some(wait)).ok();
        let mut line = String::new();
        (&mut self.reader).take(100).read_line(&mut line)?;
        Ok(line.trim().to_string())
    }
}

/// Why it did not get through
enum Broke {
    /// Trying again changes nothing
    Good(String),
    Connection(String),
}

/// What the other side said when asked to go on
enum Back {
    /// It has this many bytes
    At(Link, u64),
    Saved,
    Gone,
}

fn send_on(
    addr: SocketAddr,
    name: &str,
    file: &mut (impl Read + Seek),
    size: u64,
    times: Times,
    on: &mut dyn FnMut(Step),
) -> Result<bool, String> {
    // What cannot be wound back goes in one piece or not at all
    let key = file.stream_position().ok().map(|start| (start, new_key()));
    let header = |again: bool| {
        let mut h = serde_json::json!({ "name": name, "size": size });
        if let Some((_, key)) = &key {
            h["key"] = key.as_str().into();
            if again {
                h["again"] = true.into();
            }
        }
        h.to_string()
    };
    let mut link = Link::open(addr, times.connect)
        .map_err(|_| tr("the device does not answer (it may need a newer retail)").to_string())?;
    let answer = link
        .ask(&header(false), times.answer)
        .map_err(|_| tr("no answer").to_string())?;
    // Only one from 1.4 on says where it is
    let start = match answer.as_str() {
        "ok" => None,
        "ok 0" => key.as_ref().map(|(start, _)| *start),
        "busy" => return Err(tr("the device has too many files waiting").into()),
        _ => return Ok(false),
    };
    let _awake = crate::awake::Awake::new();
    let mut at = 0;
    // Since when nothing more has got there, though it answers, and how often
    // that was tried
    let mut idle: Option<(Instant, u32)> = None;
    loop {
        let why = match link.push(file, at, size, start.is_some(), times, on) {
            Ok(()) => return Ok(true),
            Err(Broke::Good(e)) => return Err(e),
            Err(Broke::Connection(e)) => e,
        };
        let Some(start) = start else {
            return Err(why);
        };
        on(Step::Reconnecting);
        let broke = Instant::now();
        match back(addr, &header(true), size, times, broke + times.back) {
            Some(Back::At(l, n)) => {
                if n > at {
                    idle = None;
                } else {
                    let (since, tries) = idle.get_or_insert((broke, 0));
                    *tries += 1;
                    // This computer may have slept for most of that time
                    if *tries >= 3 && since.elapsed() >= times.back {
                        return Err(tr("the connection was lost").into());
                    }
                }
                file.seek(SeekFrom::Start(start + n))
                    .map_err(|e| e.to_string())?;
                (link, at) = (l, n);
            }
            Some(Back::Saved) => return Ok(true),
            Some(Back::Gone) => return Err(tr("the device stopped receiving it").into()),
            None => return Err(tr("the connection was lost").into()),
        }
    }
}

/// Tries to go on until `until`
fn back(addr: SocketAddr, header: &str, size: u64, times: Times, until: Instant) -> Option<Back> {
    loop {
        let link = Link::open(addr, times.connect);
        let said = link.and_then(|mut l| l.ask(header, times.connect).map(|said| (l, said)));
        if let Ok((link, said)) = said {
            let at = said.strip_prefix("ok ").and_then(|n| n.parse().ok());
            match (at, said.as_str()) {
                (Some(at), _) if at <= size => return Some(Back::At(link, at)),
                (_, "saved") => return Some(Back::Saved),
                // It closed the connection for a newer one, or ended
                (_, "") => {}
                _ => return Some(Back::Gone),
            }
        }
        if Instant::now() >= until {
            return None;
        }
        std::thread::sleep(Duration::from_secs(1).min(times.connect));
    }
}

impl Link {
    /// Sends what is missing from `at` on, and hears whether it was saved.
    /// `tells`: the other side says so.
    fn push(
        &mut self,
        file: &mut impl Read,
        at: u64,
        size: u64,
        tells: bool,
        times: Times,
        on: &mut dyn FnMut(Step),
    ) -> Result<(), Broke> {
        let stuck = if tells { times.stuck } else { times.stuck_once };
        self.conn.set_write_timeout(Some(stuck)).ok();
        let mut now = |done| {
            on(Step::Sending {
                done: at + done,
                total: size,
            })
        };
        now(0);
        match copy(file, &mut self.conn, size - at, &mut now) {
            Ok(n) if n == size - at => {}
            Ok(_) => {
                return Err(Broke::Good(tr("the file changed while it was sent").into()));
            }
            Err(Failed::Reading(e)) => return Err(Broke::Good(e.to_string())),
            Err(Failed::Writing(e)) => return Err(Broke::Connection(e.to_string())),
        }
        let _ = self.conn.shutdown(std::net::Shutdown::Write);
        let lost = || Broke::Connection(tr("the device stopped receiving it").into());
        match self.word(times.saved) {
            Ok(said) if said == "saved" => Ok(()),
            _ if tells => Err(lost()),
            Ok(_) => Ok(()),
            // An older one closes the connection when it has everything. If
            // the line is slow, what is left goes on its way without us.
            Err(e) if is_timeout(&e) => Ok(()),
            Err(_) => Err(lost()),
        }
    }
}

fn is_timeout(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::{TimedOut, WouldBlock};
    matches!(e.kind(), TimedOut | WouldBlock)
}

/// A number nobody else has. It is only taken from the device it came from,
/// so it need not withstand more than chance.
fn new_key() -> String {
    use std::hash::{BuildHasher, Hasher, RandomState};
    let part = || RandomState::new().build_hasher().finish();
    format!("{:016x}{:016x}", part(), part())
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUICK: Times = Times {
        connect: Duration::from_secs(2),
        answer: Duration::from_secs(5),
        stuck: Duration::from_millis(300),
        stuck_once: Duration::from_millis(300),
        saved: Duration::from_millis(500),
        back: Duration::from_secs(2),
    };

    /// The other end as its daemon plays it
    struct Far(std::net::TcpListener);

    impl Far {
        fn new() -> Self {
            Far(std::net::TcpListener::bind("127.0.0.1:0").unwrap())
        }

        /// A connection, its header, and `word` as the answer
        fn take(&self, word: &str) -> (TcpStream, serde_json::Value) {
            let mut r = BufReader::new(self.0.accept().unwrap().0);
            let mut header = String::new();
            r.read_line(&mut header).unwrap();
            assert!(r.buffer().is_empty(), "it waits for the answer");
            r.get_mut()
                .write_all(format!("{word}\n").as_bytes())
                .unwrap();
            (r.into_inner(), serde_json::from_str(&header).unwrap())
        }

        fn send(&self, data: &[u8], times: Times) -> (Result<bool, String>, Vec<Step>) {
            // Not from its beginning, which must not be taken for the file's
            let mut file = std::io::Cursor::new([b"before", data].concat());
            file.set_position(6);
            let (mut steps, addr) = (Vec::new(), self.0.local_addr().unwrap());
            let sent = send_on(
                addr,
                "사진 1.bin",
                &mut file,
                data.len() as u64,
                times,
                &mut |s| steps.push(s),
            );
            (sent, steps)
        }
    }

    fn data() -> Vec<u8> {
        (0..30_000_000u32).map(|i| (i % 251) as u8).collect()
    }

    fn read(conn: &mut TcpStream, n: usize) -> Vec<u8> {
        let mut got = vec![0; n];
        conn.read_exact(&mut got).unwrap();
        got
    }

    /// Runs `far`'s side beside a sender of `data`
    fn both<T: Send>(data: &[u8], play: impl FnOnce(&Far) -> T + Send) -> (T, Sent) {
        both_in(QUICK, data, play)
    }

    fn both_in<T: Send>(
        times: Times,
        data: &[u8],
        play: impl FnOnce(&Far) -> T + Send,
    ) -> (T, Sent) {
        let far = Far::new();
        std::thread::scope(|s| {
            let other = s.spawn(|| play(&far));
            let sent = far.send(data, times);
            (other.join().unwrap(), sent)
        })
    }

    type Sent = (Result<bool, String>, Vec<Step>);

    #[test]
    fn a_file_is_sent_after_a_yes_only() {
        let data = data();
        for word in ["ok", "no", "busy"] {
            let (got, (sent, _)) = both(&data, |far| {
                // An older one knows nothing of keys and says nothing after
                let (mut conn, h) = far.take(word);
                assert_eq!(h["size"], data.len());
                assert_eq!(h["name"], "사진 1.bin");
                let mut got = Vec::new();
                conn.read_to_end(&mut got).unwrap();
                got
            });
            match word {
                "ok" => assert!(sent == Ok(true) && got == data),
                "no" => assert!(sent == Ok(false) && got.is_empty()),
                _ => assert!(sent.is_err() && got.is_empty()),
            }
        }
    }

    /// Broken off, silent, and closed after the last byte but before the word
    /// that it is saved
    #[test]
    fn it_goes_on_where_the_connection_broke() {
        let data = data();
        let (got, (sent, steps)) = both(&data, |far| {
            let (mut conn, first) = far.take("ok 0");
            assert!(first.get("again").is_none());
            let mut got = read(&mut conn, 1_000_000);
            drop(conn);
            let (mut silent, h) = far.take("ok 1000000");
            assert_eq!((&h["key"], &h["again"]), (&first["key"], &true.into()));
            got.extend(read(&mut silent, 700_000));
            let (mut conn, h) = far.take("ok 1700000");
            assert_eq!(h["key"], first["key"]);
            conn.read_to_end(&mut got).unwrap();
            drop(conn);
            let (_, h) = far.take("saved");
            assert_eq!(h["key"], first["key"]);
            got
        });
        assert_eq!(sent, Ok(true));
        assert!(got == data);
        let breaks = steps.iter().filter(|s| **s == Step::Reconnecting).count();
        assert_eq!(breaks, 3);
        let total = data.len() as u64;
        assert!(steps.contains(&Step::Sending {
            done: 1_700_000,
            total
        }));
    }

    #[test]
    fn one_that_was_not_saved_is_not_sent() {
        let data = data();
        let (_, (sent, _)) = both(&data, |far| {
            drop(far.take("ok 0"));
            drop(far.take("gone"));
        });
        assert_eq!(sent, Err("the device stopped receiving it".into()));
        // An older one that gives up
        let (_, (sent, steps)) = both(&data, |far| drop(far.take("ok")));
        assert!(sent.is_err() && !steps.contains(&Step::Reconnecting));
        // Nobody there any more
        let start = Instant::now();
        let (_, (sent, _)) = both(&data, |far| {
            drop(far.take("ok 0"));
            // It answers nobody from here on
            while start.elapsed() < QUICK.back + QUICK.connect {
                far.0.set_nonblocking(true).unwrap();
                drop(far.0.accept());
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        assert_eq!(sent, Err("the connection was lost".into()));
    }

    /// A long stretch that went well is not held against the next break
    #[test]
    fn every_break_gets_its_time() {
        let data = data();
        // A busy computer may read nothing for a while
        let times = Times {
            stuck: Duration::from_secs(10),
            saved: Duration::from_secs(10),
            ..QUICK
        };
        let (got, (sent, _)) = both_in(times, &data, |far| {
            drop(far.take("ok 0"));
            let (mut conn, _) = far.take("ok 0");
            let (mut got, start) = (Vec::new(), Instant::now());
            while start.elapsed() < QUICK.back + Duration::from_millis(300) {
                got.extend(read(&mut conn, 100_000));
                std::thread::sleep(Duration::from_millis(20));
            }
            drop(conn);
            // Not there yet at the first try
            drop(far.0.accept().unwrap());
            let (mut conn, _) = far.take(&format!("ok {}", got.len()));
            conn.read_to_end(&mut got).unwrap();
            conn.write_all(b"saved\n").unwrap();
            got
        });
        assert_eq!(sent, Ok(true));
        assert!(got == data);
    }

    /// Small packets get through, but nothing larger does
    #[test]
    fn what_never_gets_there_is_given_up() {
        let data = data();
        let (stop, far) = (std::sync::atomic::AtomicBool::new(false), Far::new());
        let start = Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut open = Vec::new();
                open.push(far.take("ok 0"));
                far.0.set_nonblocking(true).unwrap();
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    if let Ok((conn, _)) = far.0.accept() {
                        conn.set_nonblocking(false).unwrap();
                        let mut r = BufReader::new(conn);
                        r.read_line(&mut String::new()).unwrap();
                        r.get_mut().write_all(b"ok 0\n").unwrap();
                        open.push((r.into_inner(), Default::default()));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
            let (sent, steps) = far.send(&data, QUICK);
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(sent, Err("the connection was lost".into()));
            let tries = steps.iter().filter(|s| **s == Step::Reconnecting).count();
            assert!(tries >= 3, "{tries}");
        });
        let took = start.elapsed();
        // Three tries take as long as the computer is slow
        let hangs = Duration::from_secs(30);
        assert!(took >= QUICK.back && took < hangs, "{took:?}");
    }

    #[test]
    fn no_two_keys_are_the_same() {
        let keys: std::collections::HashSet<_> = (0..1000).map(|_| new_key()).collect();
        assert_eq!(keys.len(), 1000);
        assert!(keys.iter().all(|k| k.len() == 32));
    }

    /// An app is a folder: it goes as a zip that gives back the same app
    #[cfg(target_os = "macos")]
    #[test]
    fn an_app_goes_as_a_zip() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("retail-app-{}", std::process::id()));
        let app = dir.join("앱 1.app");
        let program = app.join("Contents/MacOS/run");
        std::fs::create_dir_all(program.parent().unwrap()).unwrap();
        std::fs::write(&program, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("MacOS/run", app.join("Contents/link")).unwrap();

        let zip = Zip::new(&app, u64::MAX).unwrap();
        assert_eq!(file_name(&zip.file), "앱 1.app.zip");
        assert!(zip.file.is_file());
        let out = dir.join("out");
        let ok = std::process::Command::new("/usr/bin/ditto")
            .args(["-x", "-k"])
            .args([&zip.file, &out])
            .status()
            .unwrap();
        assert!(ok.success());
        let back = out.join("앱 1.app/Contents");
        let mode = std::fs::metadata(back.join("MacOS/run")).unwrap();
        assert_eq!(mode.permissions().mode() & 0o777, 0o755);
        assert_eq!(
            std::fs::read_link(back.join("link")).unwrap(),
            Path::new("MacOS/run")
        );
        let made = zip.dir.clone();
        drop(zip);
        assert!(!made.exists(), "the archive stayed behind");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
