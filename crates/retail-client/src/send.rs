//! Sending a file or a folder to another device: straight to its mesh address
//! (see the daemon's files.rs). A folder goes as a zip.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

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
    let path = zip.as_ref().map_or(path, |z| z.file.as_path());
    let name = file_name(path);
    on(&name, Step::Waiting);
    send(ip, path, &mut |done, total| {
        on(&name, Step::Sending { done, total })
    })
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

/// Copies `len` bytes (or to the end), telling `on` how many so far
pub fn copy(
    from: &mut impl Read,
    to: &mut impl Write,
    len: u64,
    on: &mut dyn FnMut(u64),
) -> std::io::Result<u64> {
    let mut buf = vec![0u8; 256 * 1024];
    let mut done = 0u64;
    while done < len {
        let want = buf.len().min((len - done) as usize);
        let n = from.read(&mut buf[..want])?;
        if n == 0 {
            break;
        }
        to.write_all(&buf[..n])?;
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
        let dir = std::env::temp_dir().join(format!("retail-send-{}-{n}", std::process::id()));
        #[cfg(unix)]
        let private = {
            use std::os::unix::fs::DirBuilderExt;
            let mut b = std::fs::DirBuilder::new();
            b.mode(0o700);
            b
        };
        #[cfg(not(unix))]
        let private = std::fs::DirBuilder::new();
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

impl Drop for Zip {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `Ok(false)` when the other side said no
fn send(ip: Ipv4Addr, path: &Path, on: &mut dyn FnMut(u64, u64)) -> Result<bool, String> {
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    send_from(ip, &file_name(path), &mut file, size, on)
}

/// Sends the `size` bytes `file` gives, as a file called `name`.
/// `Ok(false)` when the other side said no.
pub fn send_from(
    ip: Ipv4Addr,
    name: &str,
    file: &mut impl Read,
    size: u64,
    on: &mut dyn FnMut(u64, u64),
) -> Result<bool, String> {
    let addr = SocketAddr::from((ip, retail_proto::FILE_PORT));
    let mut conn = TcpStream::connect_timeout(&addr, Duration::from_secs(8))
        .map_err(|_| tr("the device does not answer (it may need a newer retail)").to_string())?;
    let header = serde_json::json!({ "name": name, "size": size }).to_string();
    conn.write_all(format!("{header}\n").as_bytes())
        .map_err(|e| e.to_string())?;
    // The other side has two minutes to answer
    conn.set_read_timeout(Some(Duration::from_secs(150))).ok();
    let mut reader = BufReader::new(conn.try_clone().map_err(|e| e.to_string())?);
    let mut answer = String::new();
    reader
        .read_line(&mut answer)
        .map_err(|_| tr("no answer").to_string())?;
    match answer.trim() {
        "ok" => {}
        "busy" => return Err(tr("the device has too many files waiting").into()),
        _ => return Ok(false),
    }
    conn.set_write_timeout(Some(Duration::from_secs(60))).ok();
    on(0, size);
    let sent =
        copy(file, &mut conn, size, &mut |done| on(done, size)).map_err(|e| e.to_string())?;
    if sent != size {
        return Err(tr("the file changed while it was sent").into());
    }
    let _ = conn.shutdown(std::net::Shutdown::Write);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The other end as its daemon plays it: header, answer, then the bytes
    #[test]
    fn a_file_is_sent_after_a_yes_only() {
        let l = std::net::TcpListener::bind(("127.0.0.1", retail_proto::FILE_PORT)).unwrap();
        let path = std::env::temp_dir().join(format!("retail-보내기-{}.bin", std::process::id()));
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        for word in ["ok\n", "no\n"] {
            let (mut got, sent) = std::thread::scope(|s| {
                let far = s.spawn(|| {
                    let mut r = BufReader::new(l.accept().unwrap().0);
                    let mut header = String::new();
                    r.read_line(&mut header).unwrap();
                    let h: serde_json::Value = serde_json::from_str(&header).unwrap();
                    assert_eq!(h["size"], 3_000_000);
                    assert_eq!(h["name"], path.file_name().unwrap().to_str().unwrap());
                    r.get_mut().write_all(word.as_bytes()).unwrap();
                    let mut got = Vec::new();
                    r.read_to_end(&mut got).unwrap();
                    got
                });
                let sent = send(Ipv4Addr::LOCALHOST, &path, &mut |_, _| {});
                (far.join().unwrap(), sent)
            });
            assert_eq!(sent, Ok(word == "ok\n"));
            if word == "no\n" {
                assert!(got.is_empty());
                got = data.clone();
            }
            assert!(got == data);
        }
        std::fs::remove_file(&path).unwrap();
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
