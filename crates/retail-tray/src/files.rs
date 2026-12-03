//! Sending files to other devices, and taking the ones they send (see the
//! daemon's files.rs). Sending connects straight to the other device's mesh
//! address. Offers, transfers and how they ended show in retail's own notice
//! windows (notice.rs); an accepted file goes into the user's Downloads,
//! never over an existing file.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use retail_proto::api::FileOffer;
use winit::event_loop::EventLoopProxy;

use crate::UserEvent;
use crate::i18n::{tr, trf};
use crate::notice::Body;

/// Offers already put to the user
static ASKED: Mutex<Option<HashSet<u64>>> = Mutex::new(None);
/// Where notices go: the event loop, which shows them
static PROXY: Mutex<Option<EventLoopProxy<UserEvent>>> = Mutex::new(None);

pub fn set_proxy(proxy: EventLoopProxy<UserEvent>) {
    *PROXY.lock().unwrap() = Some(proxy);
}

fn post(event: UserEvent) {
    if let Some(p) = PROXY.lock().unwrap().as_ref() {
        let _ = p.send_event(event);
    }
}

fn show(key: &str, body: Body) {
    post(UserEvent::Notice(key.to_string(), body));
}

pub fn offer_key(id: u64) -> String {
    format!("offer-{id}")
}

/// Shows each new offer once; one no longer offered (taken back, timed out,
/// answered elsewhere) closes its notice if it is still asking
pub fn on_offers(offers: &[FileOffer]) {
    let mut asked = ASKED.lock().unwrap();
    let asked = asked.get_or_insert_with(HashSet::new);
    // A restarted daemon numbers its offers from 1 again
    asked.retain(|id| {
        let still = offers.iter().any(|o| o.id == *id);
        if !still {
            post(UserEvent::OfferGone(*id));
        }
        still
    });
    for offer in offers {
        if asked.insert(offer.id) {
            show(
                &offer_key(offer.id),
                Body::Offer {
                    id: offer.id,
                    from: offer.from.clone(),
                    name: offer.name.clone(),
                    size: offer.size,
                },
            );
        }
    }
}

/// Reports a transfer's progress at most every 150 ms
struct Progress<'a> {
    key: &'a str,
    text: String,
    total: u64,
    last: Instant,
}

impl Progress<'_> {
    fn update(&mut self, done: u64) {
        if self.last.elapsed() >= Duration::from_millis(150) {
            self.last = Instant::now();
            show(
                self.key,
                Body::Busy {
                    text: self.text.clone(),
                    done,
                    total: Some(self.total),
                },
            );
        }
    }
}

/// Copies `len` bytes (or to the end), reporting as it goes
fn copy(
    from: &mut impl Read,
    to: &mut impl Write,
    len: u64,
    p: &mut Progress,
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
        p.update(done);
    }
    Ok(done)
}

/// Takes the offer, showing how it goes in its notice
pub fn accept(api: SocketAddr, id: u64, name: &str) {
    let key = offer_key(id);
    let text = trf("Receiving {name}…", &[("name", &name)]);
    show(
        &key,
        Body::Busy {
            text: text.clone(),
            done: 0,
            total: None,
        },
    );
    let body = match receive(api, id, name, &key, text) {
        Ok(path) => {
            let shown = path
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_default();
            Body::Done {
                text: trf("Saved {name} in Downloads.", &[("name", &shown)]),
                error: false,
                file: Some(path),
            }
        }
        Err(e) => Body::Done {
            text: trf(
                "Could not save {name}: {error}",
                &[("name", &name), ("error", &e)],
            ),
            error: true,
            file: None,
        },
    };
    show(&key, body);
}

pub fn decline(api: SocketAddr, id: u64) {
    let _ = crate::api::post_blocking(api, &format!("/files/{id}/decline"), "{}");
}

/// Chooses a file and sends it, showing how it goes in a notice
pub fn send_to(ip: Ipv4Addr, device: String) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let Some(path) = pick_file(&trf(
        "Choose a file to send to {device}",
        &[("device", &device)],
    )) else {
        return;
    };
    let name = path
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    let key = format!("send-{}", NEXT.fetch_add(1, Ordering::Relaxed));
    show(
        &key,
        Body::Busy {
            text: trf(
                "Waiting for {device} to accept {name}…",
                &[("name", &name), ("device", &device)],
            ),
            done: 0,
            total: None,
        },
    );
    let sending = trf(
        "Sending {name} to {device}…",
        &[("name", &name), ("device", &device)],
    );
    let (text, error) = match send(ip, &path, &key, sending) {
        Ok(true) => (
            trf(
                "{name} was sent to {device}.",
                &[("name", &name), ("device", &device)],
            ),
            false,
        ),
        Ok(false) => (
            trf(
                "{device} declined {name}.",
                &[("name", &name), ("device", &device)],
            ),
            true,
        ),
        Err(e) => (
            trf(
                "Could not send {name}: {error}",
                &[("name", &name), ("error", &e)],
            ),
            true,
        ),
    };
    show(
        &key,
        Body::Done {
            text,
            error,
            file: None,
        },
    );
}

/// `Ok(false)` when the other side said no
fn send(ip: Ipv4Addr, path: &Path, key: &str, text: String) -> Result<bool, String> {
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    let name = path
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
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
    let mut p = Progress {
        key,
        text,
        total: size,
        last: Instant::now() - Duration::from_secs(1),
    };
    let sent = copy(&mut file, &mut conn, size, &mut p).map_err(|e| e.to_string())?;
    if sent != size {
        return Err(tr("the file changed while it was sent").into());
    }
    let _ = conn.shutdown(std::net::Shutdown::Write);
    Ok(true)
}

/// Streams the accepted file from the daemon into Downloads
fn receive(
    api: SocketAddr,
    id: u64,
    name: &str,
    key: &str,
    text: String,
) -> Result<PathBuf, String> {
    let s = crate::api::open_post(api, &format!("/files/{id}/accept"), Duration::from_secs(90))?;
    let mut reader = BufReader::new(s);
    let mut status = String::new();
    reader.read_line(&mut status).map_err(|e| e.to_string())?;
    let mut length: Option<u64> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            return Err("malformed response".into());
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            length = v.trim().parse().ok();
        }
    }
    if status.split_whitespace().nth(1) != Some("200") {
        let mut body = Vec::new();
        let _ = reader.take(4096).read_to_end(&mut body);
        let code = status
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        return Err(crate::api::api_error(&body, code));
    }
    let length = length.ok_or("no length")?;
    let dir = downloads();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let (part, final_path) = free_names(&dir, name);
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .map_err(|e| e.to_string())?;
    let mut p = Progress {
        key,
        text,
        total: length,
        last: Instant::now() - Duration::from_secs(1),
    };
    let copied = copy(&mut reader, &mut out, length, &mut p);
    drop(out);
    match copied {
        Ok(n) if n == length => {}
        Ok(_) | Err(_) => {
            let _ = std::fs::remove_file(&part);
            return Err(tr("the sender stopped").into());
        }
    }
    std::fs::rename(&part, &final_path).map_err(|e| e.to_string())?;
    Ok(final_path)
}

/// `name`, or `name (2)`, ... that is not taken, and its `.part` while it arrives
fn free_names(dir: &Path, name: &str) -> (PathBuf, PathBuf) {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    for n in 1.. {
        let file = if n == 1 {
            name.to_string()
        } else {
            format!("{stem} ({n}){ext}")
        };
        let path = dir.join(&file);
        let part = dir.join(format!("{file}.part"));
        if !path.exists() && !part.exists() {
            return (part, path);
        }
    }
    unreachable!()
}

fn downloads() -> PathBuf {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .unwrap_or_default();
    #[cfg(all(unix, not(target_os = "macos")))]
    if let Ok(dirs) = std::fs::read_to_string(home.join(".config/user-dirs.dirs"))
        && let Some(line) = dirs.lines().find(|l| l.starts_with("XDG_DOWNLOAD_DIR="))
    {
        let v = line["XDG_DOWNLOAD_DIR=".len()..]
            .trim_matches('"')
            .replace("$HOME", &home.to_string_lossy());
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    home.join("Downloads")
}

// --- Choosing a file, per system ---

#[cfg(target_os = "macos")]
fn osa(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(target_os = "macos")]
fn pick_file(prompt: &str) -> Option<PathBuf> {
    let script = format!(
        "POSIX path of (choose file with prompt \"{}\")",
        osa(prompt)
    );
    let out = std::process::Command::new("osascript")
        .args(["-e", &script])
        .output()
        .ok()?;
    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !path.is_empty()).then(|| PathBuf::from(path))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn pick_file(prompt: &str) -> Option<PathBuf> {
    let tries: [(&str, Vec<String>); 2] = [
        (
            "zenity",
            vec!["--file-selection".into(), format!("--title={prompt}")],
        ),
        (
            "kdialog",
            vec![
                "--getopenfilename".into(),
                ".".into(),
                "--title".into(),
                prompt.into(),
            ],
        ),
    ];
    for (program, args) in tries {
        if let Ok(out) = std::process::Command::new(program).args(&args).output() {
            let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
            return (out.status.success() && !path.is_empty()).then(|| PathBuf::from(path));
        }
    }
    None
}

#[cfg(windows)]
fn pick_file(prompt: &str) -> Option<PathBuf> {
    win::open_dialog(prompt)
}

#[cfg(windows)]
mod win {
    use super::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn open_dialog(prompt: &str) -> Option<PathBuf> {
        use windows_sys::Win32::UI::Controls::Dialogs::{
            GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_PATHMUSTEXIST, OPENFILENAMEW,
        };
        let mut buf = vec![0u16; 4096];
        let title = wide(prompt);
        // SAFETY: zero is a valid OPENFILENAMEW to fill in
        let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.lpstrFile = buf.as_mut_ptr();
        ofn.nMaxFile = buf.len() as u32;
        ofn.lpstrTitle = title.as_ptr();
        ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST;
        // SAFETY: the buffers outlive the call
        if unsafe { GetOpenFileNameW(&mut ofn) } == 0 {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_never_overwrite() {
        let dir = std::env::temp_dir().join(format!("retail-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (part, path) = free_names(&dir, "a.txt");
        assert_eq!(path, dir.join("a.txt"));
        assert_eq!(part, dir.join("a.txt.part"));
        std::fs::write(&path, b"x").unwrap();
        assert_eq!(free_names(&dir, "a.txt").1, dir.join("a (2).txt"));
        assert_eq!(free_names(&dir, "noext").1, dir.join("noext"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
