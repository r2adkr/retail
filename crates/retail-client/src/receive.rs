//! Taking a file another device offers: from the daemon, which has it from the
//! sender (its files.rs), into a folder of the user, never over an existing
//! file.

use std::io::{BufRead, BufReader, Read};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use crate::i18n::tr;
use crate::{local, send};

/// Why a file was not saved
pub struct Refused {
    pub why: String,
    /// It was no longer offered when it was asked for
    pub gone: bool,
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

pub fn decline(api: SocketAddr, id: u64) -> Result<(), String> {
    local::post_blocking(api, &format!("/files/{id}/decline"), "{}")
}

/// Accepts the offer `id` of a file called `name` and streams it from the
/// daemon into `dir`, and has the sender told how it went. `on` hears how many
/// bytes came, of how many. `guest`: it comes from a device that is not one of
/// the administrator's own, as this one is.
pub fn receive(
    api: SocketAddr,
    id: u64,
    name: &str,
    guest: bool,
    dir: &Path,
    on: &mut dyn FnMut(u64, u64),
) -> Result<PathBuf, Refused> {
    let _awake = crate::awake::Awake::new();
    let result = save(api, id, name, guest, dir, on);
    match &result {
        Ok(_) => {
            let path = format!("/files/{id}/saved");
            let _ = local::post_blocking(api, &path, "{}");
        }
        Err(e) if e.gone => {}
        Err(_) => {
            let _ = decline(api, id);
        }
    }
    result
}

fn save(
    api: SocketAddr,
    id: u64,
    name: &str,
    guest: bool,
    dir: &Path,
    on: &mut dyn FnMut(u64, u64),
) -> Result<PathBuf, Refused> {
    // The daemon waits for a sender whose connection broke
    let s = local::open_post(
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
            why: local::api_error(&body, code),
            gone: code == 400,
        });
    }
    let length = length.ok_or("no length")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    // Better said now than once the disk is full
    if room(dir).is_some_and(|r| r < length) {
        return Err(no_space().into());
    }
    let (mut out, part, final_path) = {
        let _one = NAMES.lock().unwrap();
        let (part, path) = free_names(dir, name);
        let out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part)
            .map_err(|e| e.to_string())?;
        (out, part, path)
    };
    let copied = send::copy(&mut reader, &mut out, length, &mut |n| on(n, length));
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
        free_names(dir, name).1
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

/// Linux has no such mark, and what arrives may not be run there; Android's
/// app receives files its own way
#[cfg(not(any(target_os = "macos", windows)))]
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

/// The user's downloads folder, as their system has it
pub fn downloads() -> PathBuf {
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
