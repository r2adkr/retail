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

/// Lets the user choose a file or a folder and sends it. Returns at once.
pub fn choose_and_send(ip: Ipv4Addr, device: String) {
    let prompt = trf(
        "Choose a file or folder to send to {device}",
        &[("device", &device)],
    );
    #[cfg(target_os = "macos")]
    crate::mac::choose(&prompt, move |path| {
        std::thread::spawn(move || send_to(ip, device, path));
    });
    #[cfg(not(target_os = "macos"))]
    std::thread::spawn(move || {
        if let Some(path) = pick(&prompt) {
            send_to(ip, device, path);
        }
    });
}

fn file_name(path: &Path) -> String {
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

/// Sends a file, showing how it goes in a notice
fn send_to(ip: Ipv4Addr, device: String, path: PathBuf) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut name = file_name(&path);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let key = format!("send-{n}");
    // Kept until it is sent
    let mut zip = None;
    if path.is_dir() {
        show(
            &key,
            Body::Busy {
                text: trf("Compressing {name}…", &[("name", &name)]),
                done: 0,
                total: None,
            },
        );
        match Zip::new(&path, n) {
            Ok(z) => {
                name = file_name(&z.file);
                zip = Some(z);
            }
            Err(e) => {
                let text = trf(
                    "Could not send {name}: {error}",
                    &[("name", &name), ("error", &e)],
                );
                return show(
                    &key,
                    Body::Done {
                        text,
                        error: true,
                        file: None,
                    },
                );
            }
        }
    }
    let path = zip.as_ref().map_or(path.as_path(), |z| z.file.as_path());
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
    let (text, error) = match send(ip, path, &key, sending) {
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
    let name = file_name(path);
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

// --- Choosing a file or a folder, per system (macOS: mac.rs) ---

/// Neither program has a dialog that takes both, so it asks which first
#[cfg(all(unix, not(target_os = "macos")))]
fn pick(prompt: &str) -> Option<PathBuf> {
    let run = |program: &str, args: &[&str]| {
        let out = std::process::Command::new(program)
            .args(args)
            .output()
            .ok()?;
        let said = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Some((out.status.code(), said))
    };
    let (file, folder, cancel) = (tr("File"), tr("Folder"), tr("Cancel"));
    let title = format!("--title={prompt}");
    let ok = format!("--ok-label={file}");
    let extra = format!("--extra-button={folder}");
    let no = format!("--cancel-label={cancel}");
    let text = format!("--text={prompt}");
    let ask = ["--question", "--title=retail", &text, &ok, &extra, &no];
    let (code, path) = if let Some((code, said)) = run("zenity", &ask) {
        let mut args = vec!["--file-selection", title.as_str()];
        if said == folder {
            args.push("--directory");
        } else if code != Some(0) {
            return None;
        }
        run("zenity", &args)?
    } else {
        let ask = [
            "--yesnocancel",
            prompt,
            "--yes-label",
            file,
            "--no-label",
            folder,
        ];
        let kind = match run("kdialog", &ask)?.0 {
            Some(0) => "--getopenfilename",
            Some(1) => "--getexistingdirectory",
            _ => return None,
        };
        run("kdialog", &[kind, ".", "--title", prompt])?
    };
    (code == Some(0) && !path.is_empty()).then(|| PathBuf::from(path))
}

#[cfg(windows)]
fn pick(prompt: &str) -> Option<PathBuf> {
    win::choose(prompt)
}

#[cfg(windows)]
mod win {
    use super::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// The folder tree with the files in it: the file dialog cannot choose a
    /// folder. On a thread of its own, which COM is set up for here.
    pub fn choose(prompt: &str) -> Option<PathBuf> {
        use windows_sys::Win32::System::Com::CoTaskMemFree;
        use windows_sys::Win32::System::Ole::{OleInitialize, OleUninitialize};
        use windows_sys::Win32::UI::Shell::{
            BIF_BROWSEINCLUDEFILES, BIF_EDITBOX, BIF_NEWDIALOGSTYLE, BIF_NONEWFOLDERBUTTON,
            BROWSEINFOW, SHBrowseForFolderW, SHGetPathFromIDListEx,
        };
        let title = wide(prompt);
        let mut buf = vec![0u16; 4096];
        // SAFETY: zero is a valid BROWSEINFOW to fill in; the buffers outlive
        // the calls, and the list is freed once
        let ok = unsafe {
            if OleInitialize(std::ptr::null()) < 0 {
                return None;
            }
            let mut info: BROWSEINFOW = std::mem::zeroed();
            info.lpszTitle = title.as_ptr();
            info.ulFlags =
                BIF_NEWDIALOGSTYLE | BIF_EDITBOX | BIF_BROWSEINCLUDEFILES | BIF_NONEWFOLDERBUTTON;
            let list = SHBrowseForFolderW(&info);
            let ok = !list.is_null()
                && SHGetPathFromIDListEx(list, buf.as_mut_ptr(), buf.len() as u32, 0) != 0;
            CoTaskMemFree(list.cast());
            OleUninitialize();
            ok
        };
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        (ok && len > 0).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..len])))
    }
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
                let sent = send(Ipv4Addr::LOCALHOST, &path, "k", String::new());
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
