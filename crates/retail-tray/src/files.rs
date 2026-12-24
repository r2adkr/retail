//! Sending files to other devices, and taking the ones they send (see the
//! daemon's files.rs). Sending connects straight to the other device's mesh
//! address. Offers, transfers and how they ended show in retail's own notice
//! windows (notice.rs); an accepted file goes into the user's Downloads,
//! never over an existing file. Files from the administrator's own devices
//! may be taken without asking (`Config::take_own_files`).

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use retail_client::send;
use retail_client::words::file_name;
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

fn offer_key(id: u64) -> String {
    format!("offer-{id}")
}

/// Shows each new offer once, or takes it at once if it comes from one of
/// the administrator's own devices and the user wants that (`take_own`). One
/// no longer offered (taken back, timed out, answered elsewhere) closes its
/// notice if it is still asking.
pub fn on_offers(api: SocketAddr, offers: &[FileOffer], take_own: bool) {
    let mut asked = ASKED.lock().unwrap();
    let New { gone, take, ask } = sort(asked.get_or_insert_with(HashSet::new), offers, take_own);
    for id in gone {
        post(UserEvent::Unasked(offer_key(id)));
    }
    for offer in take {
        std::thread::spawn(move || self::take(api, &offer));
    }
    for offer in ask {
        show(
            &offer_key(offer.id),
            Body::Offer {
                id: offer.id,
                from: offer.from,
                name: offer.name,
                size: offer.size,
                guest: offer.guest,
            },
        );
    }
}

/// What changed since the last look
#[derive(Default)]
struct New {
    gone: Vec<u64>,
    take: Vec<FileOffer>,
    ask: Vec<FileOffer>,
}

fn sort(seen: &mut HashSet<u64>, offers: &[FileOffer], take_own: bool) -> New {
    let mut new = New::default();
    // A restarted daemon numbers its offers from 1 again
    seen.retain(|id| {
        let still = offers.iter().any(|o| o.id == *id);
        if !still {
            new.gone.push(*id);
        }
        still
    });
    for offer in offers {
        if !seen.insert(offer.id) {
            continue;
        }
        let to = if take_own && offer.own {
            &mut new.take
        } else {
            &mut new.ask
        };
        to.push(offer.clone());
    }
    new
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

/// Takes the offer, showing how it goes in its notice. `guest`: it comes
/// from a device that is not one of the administrator's own, as this one is.
pub fn accept(api: SocketAddr, id: u64, name: &str, guest: bool) {
    let key = offer_key(id);
    let text = trf("Receiving {name}…", &[("name", &file_name(name))]);
    show(
        &key,
        Body::Busy {
            text: text.clone(),
            done: 0,
            total: None,
        },
    );
    let body = match receive(api, id, name, guest, &key, text) {
        Ok(path) => {
            let shown = path
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_default();
            Body::Done {
                text: trf(
                    "Saved {name} in Downloads.",
                    &[("name", &file_name(&shown))],
                ),
                error: false,
                file: Some(path),
            }
        }
        Err(e) => Body::Done {
            text: not_saved(name, &e),
            error: true,
            file: None,
        },
    };
    show(&key, body);
}

fn not_saved(name: &str, e: &Refused) -> String {
    let args: [(&str, &dyn std::fmt::Display); 2] = [("name", &file_name(name)), ("error", &e.why)];
    trf("Could not save {name}: {error}", &args)
}

/// Takes an offer nobody was asked about. Its notices name the device, since
/// no question did.
fn take(api: SocketAddr, offer: &FileOffer) {
    let key = offer_key(offer.id);
    let args: [(&str, &dyn std::fmt::Display); 2] =
        [("name", &file_name(&offer.name)), ("device", &offer.from)];
    let text = trf("Receiving {name} from {device}…", &args);
    let body = match receive(api, offer.id, &offer.name, offer.guest, &key, text) {
        Ok(path) => {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            Body::Done {
                text: trf(
                    "Saved {name} from {device} in Downloads.",
                    &[("name", &file_name(&name)), ("device", &offer.from)],
                ),
                error: false,
                file: Some(path),
            }
        }
        // Another signed-in user's tray app took it, or the sender left
        Err(e) if e.gone => return,
        Err(e) => Body::Done {
            text: not_saved(&offer.name, &e),
            error: true,
            file: None,
        },
    };
    show(&key, body);
}

pub fn decline(api: SocketAddr, id: u64) {
    let _ = retail_client::local::post_blocking(api, &format!("/files/{id}/decline"), "{}");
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
        if let Some(path) = retail_client::pick::pick(&prompt) {
            send_to(ip, device, path);
        }
    });
}

/// Sends a file or a folder, showing how it goes in a notice
fn send_to(ip: Ipv4Addr, device: String, path: PathBuf) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let key = format!("send-{}", NEXT.fetch_add(1, Ordering::Relaxed));
    let mut name = send::file_name(&path);
    let mut progress: Option<Progress> = None;
    let result = send::send_path(ip, &path, &mut |now, step| {
        name = now.to_string();
        let args: [(&str, &dyn std::fmt::Display); 2] = [("name", &now), ("device", &device)];
        let text = match step {
            send::Step::Compressing => trf("Compressing {name}…", &args),
            send::Step::Waiting => trf("Waiting for {device} to accept {name}…", &args),
            send::Step::Reconnecting => {
                progress = None;
                trf("Connection lost. Trying to go on sending {name}…", &args)
            }
            send::Step::Sending { done, total } => {
                let p = progress.get_or_insert_with(|| Progress {
                    key: &key,
                    text: trf("Sending {name} to {device}…", &args),
                    total,
                    last: Instant::now() - Duration::from_secs(1),
                });
                return p.update(done);
            }
        };
        show(
            &key,
            Body::Busy {
                text,
                done: 0,
                total: None,
            },
        );
    });
    let (text, error) = send::outcome(&name, &device, &result);
    show(
        &key,
        Body::Done {
            text,
            error,
            file: None,
        },
    );
}

/// Why a file was not saved
struct Refused {
    why: String,
    /// It was no longer offered when it was asked for
    gone: bool,
}

impl From<String> for Refused {
    fn from(why: String) -> Self {
        Refused { why, gone: false }
    }
}

impl From<&str> for Refused {
    fn from(why: &str) -> Self {
        why.to_string().into()
    }
}

/// Streams the accepted file from the daemon into Downloads, and has the
/// sender told how it went
fn receive(
    api: SocketAddr,
    id: u64,
    name: &str,
    guest: bool,
    key: &str,
    text: String,
) -> Result<PathBuf, Refused> {
    let _awake = retail_client::awake::Awake::new();
    let result = save(api, id, name, guest, key, text);
    match &result {
        Ok(_) => {
            let path = format!("/files/{id}/saved");
            let _ = retail_client::local::post_blocking(api, &path, "{}");
        }
        Err(e) if e.gone => {}
        Err(_) => decline(api, id),
    }
    result
}

fn save(
    api: SocketAddr,
    id: u64,
    name: &str,
    guest: bool,
    key: &str,
    text: String,
) -> Result<PathBuf, Refused> {
    // The daemon waits for a sender whose connection broke
    let s = retail_client::local::open_post(
        api,
        &format!("/files/{id}/accept"),
        retail_proto::FILE_PATIENCE + Duration::from_secs(60),
    )?;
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
        return Err(Refused {
            why: retail_client::local::api_error(&body, code),
            gone: code == 400,
        });
    }
    let length = length.ok_or("no length")?;
    let dir = downloads();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // Better said now than once the disk is full
    if room(&dir).is_some_and(|r| r < length) {
        return Err(no_space().into());
    }
    let (mut out, part, final_path) = {
        let _one = NAMES.lock().unwrap();
        let (part, path) = free_names(&dir, name);
        let out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part)
            .map_err(|e| e.to_string())?;
        (out, part, path)
    };
    let mut p = Progress {
        key,
        text,
        total: length,
        last: Instant::now() - Duration::from_secs(1),
    };
    let copied = send::copy(&mut reader, &mut out, length, &mut |n| p.update(n));
    drop(out);
    let failed = match copied {
        Ok(n) if n == length => None,
        Ok(_) | Err(send::Failed::Reading(_)) => Some(tr("the sender stopped").to_string()),
        Err(send::Failed::Writing(e)) => Some(not_written(&e)),
    };
    if let Some(why) = failed {
        let _ = std::fs::remove_file(&part);
        return Err(why.into());
    }
    if guest && let Err(e) = mark(&part) {
        eprintln!("retail: could not mark a received file: {e}");
    }
    let _one = NAMES.lock().unwrap();
    // Something else may have been saved under that name meanwhile
    let final_path = if final_path.exists() {
        free_names(&dir, name).1
    } else {
        final_path
    };
    if let Err(e) = std::fs::rename(&part, &final_path) {
        let _ = std::fs::remove_file(&part);
        return Err(e.to_string().into());
    }
    Ok(final_path)
}

/// Tells the system that a file came from elsewhere, as a browser does: it
/// then asks, or checks, before it opens a program
#[cfg(target_os = "macos")]
fn mark(file: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(file.as_os_str().as_bytes())?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let value = format!("0081;{:08x};retail;", now.map_or(0, |t| t.as_secs()));
    let name = c"com.apple.quarantine";
    // SAFETY: two strings that end with 0, and a value of the length given
    let failed = unsafe {
        let (path, name) = (path.as_ptr(), name.as_ptr());
        libc::setxattr(path, name, value.as_ptr().cast(), value.len(), 0, 0)
    };
    match failed {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// As above: the mark is a second stream of the file, where NTFS holds it
#[cfg(windows)]
fn mark(file: &Path) -> std::io::Result<()> {
    let mut stream = file.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    std::fs::write(stream, "[ZoneTransfer]\r\nZoneId=3\r\n")
}

/// Linux has no such mark, and what arrives may not be run there
#[cfg(target_os = "linux")]
fn mark(_: &Path) -> std::io::Result<()> {
    Ok(())
}

fn not_written(e: &std::io::Error) -> String {
    use std::io::ErrorKind::{QuotaExceeded, StorageFull};
    match e.kind() {
        StorageFull | QuotaExceeded => no_space(),
        _ => e.to_string(),
    }
}

fn no_space() -> String {
    tr("there is not enough space on this device").into()
}

/// How many bytes fit into `dir`, if the system says so
#[cfg(windows)]
fn room(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let dir: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let (mut free, none) = (0, std::ptr::null_mut());
    // SAFETY: a string that ends with 0, and a number to write to
    let ok = unsafe { GetDiskFreeSpaceExW(dir.as_ptr(), &mut free, none, none) };
    (ok != 0).then_some(free)
}

#[cfg(unix)]
fn room(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: all-zero is a valid value of this plain struct
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a string that ends with 0, and a struct to write to
    let ok = unsafe { libc::statvfs(path.as_ptr(), &mut s) } == 0;
    // Some network drives know no size
    #[allow(clippy::unnecessary_cast)] // Not the same type everywhere
    let free = (ok && s.f_blocks > 0).then(|| s.f_bavail as u64 * s.f_frsize as u64);
    #[cfg(target_os = "macos")]
    let free = free.map(|f| f.max(freed_when_needed(dir)));
    free
}

/// macOS deletes what it can get again (caches, files that are in iCloud) when
/// room is needed, and does not count that as free before
#[cfg(target_os = "macos")]
fn freed_when_needed(dir: &Path) -> u64 {
    use objc2_foundation::{
        NSNumber, NSURL, NSURLVolumeAvailableCapacityForImportantUsageKey as FREE,
    };
    let Some(url) = NSURL::from_directory_path(dir) else {
        return 0;
    };
    let mut free = None;
    // SAFETY: the key is a constant of the system, and what comes is checked
    // to be the number it stands for
    let got = unsafe { url.getResourceValue_forKey_error(&mut free, FREE) };
    let free = free.and_then(|f| f.downcast::<NSNumber>().ok());
    match (got, free) {
        (Ok(()), Some(f)) => f.as_i64().try_into().unwrap_or(0),
        _ => 0,
    }
}

/// Held while a name is chosen and taken: two files of the same name may
/// arrive at once
static NAMES: Mutex<()> = Mutex::new(());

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_room_there_is_is_known() {
        let dir = std::env::temp_dir();
        assert!(room(&dir).is_some_and(|r| r > 0));
        assert_eq!(room(&dir.join("retail-not-there")), None);
        #[cfg(target_os = "macos")]
        assert!(freed_when_needed(&dir) > 0);
    }

    #[test]
    fn only_own_devices_files_are_taken_unasked() {
        let offer = |id, own| FileOffer {
            id,
            from: "work-laptop".into(),
            name: "a.txt".into(),
            size: 1,
            own,
            guest: false,
        };
        let ids = |l: &[FileOffer]| l.iter().map(|o| o.id).collect::<Vec<_>>();
        let two = [offer(1, true), offer(2, false)];
        let mut seen = HashSet::new();
        let new = sort(&mut seen, &two, true);
        assert_eq!((ids(&new.take), ids(&new.ask)), (vec![1], vec![2]));
        let new = sort(&mut seen, &two, true);
        assert!(new.take.is_empty() && new.ask.is_empty(), "each only once");
        assert_eq!(sort(&mut seen, &two[1..], true).gone, [1]);
        let new = sort(&mut HashSet::new(), &two, false);
        assert_eq!((ids(&new.take), ids(&new.ask)), (vec![], vec![1, 2]));
    }

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn a_marked_file_keeps_its_mark_when_renamed() {
        let dir = std::env::temp_dir().join(format!("retail-mark-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (part, file) = (dir.join("a.zip.part"), dir.join("a.zip"));
        std::fs::write(&part, b"x").unwrap();
        mark(&part).unwrap();
        std::fs::rename(&part, &file).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"x");
        #[cfg(windows)]
        let (got, starts) = (
            std::fs::read(dir.join("a.zip:Zone.Identifier")).unwrap(),
            "[ZoneTransfer]",
        );
        #[cfg(target_os = "macos")]
        let (got, starts) = (
            std::process::Command::new("/usr/bin/xattr")
                .args(["-p", "com.apple.quarantine"])
                .arg(&file)
                .output()
                .unwrap()
                .stdout,
            "0081;",
        );
        let got = String::from_utf8(got).unwrap();
        assert!(got.starts_with(starts), "{got}");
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
