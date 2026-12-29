//! retaild's local API, from a thread that may wait for it. The daemon words
//! its errors in English for logs and the CLI; the common ones are reworded
//! and translated here, the rest shown as they are.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use retail_proto::api::{ApiError, StatusResponse};

use crate::i18n::tr;

/// Where the daemon answers
pub fn address() -> SocketAddr {
    std::env::var("RETAIL_API")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            retail_proto::LOCAL_API_ADDR
                .parse()
                .expect("valid default address")
        })
}

/// The account this program runs as, where terminals open in one
pub fn user_id() -> Option<u32> {
    #[cfg(unix)]
    // SAFETY: geteuid has no preconditions
    return Some(unsafe { libc::geteuid() });
    #[cfg(not(unix))]
    None
}

/// Whether terminals open in the account this program runs as, which is then
/// the one that may allow them
pub fn is_mine(ssh: &retail_proto::api::SshStatus) -> bool {
    match &ssh.account_sid {
        Some(sid) => user_sid().as_ref() == Some(sid),
        None => ssh.account_id.is_some() && ssh.account_id == user_id(),
    }
}

/// The same as `user_id` on Windows
pub fn user_sid() -> Option<String> {
    #[cfg(windows)]
    {
        static SID: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        SID.get_or_init(|| own_sid().ok()).clone()
    }
    #[cfg(not(windows))]
    None
}

/// The account this runs as, `S-1-5-…`: names are not unique
#[cfg(windows)]
pub fn own_sid() -> std::io::Result<String> {
    use std::io::Error;
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // SAFETY: the buffer is aligned for TOKEN_USER and larger than one with
    // the longest SID (68 bytes); the text is read up to its zero, then freed
    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(Error::last_os_error());
        }
        let mut buf = [0u64; 32];
        let mut len = 0;
        let got = GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as u32,
            &mut len,
        );
        let failed = Error::last_os_error();
        CloseHandle(token);
        if got == 0 {
            return Err(failed);
        }
        let user = &*buf.as_ptr().cast::<TOKEN_USER>();
        let mut text = std::ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
            return Err(Error::last_os_error());
        }
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        Ok(sid)
    }
}

/// What went wrong: in the user's words, and all that is known of it
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Failure {
    pub text: String,
    /// In English, over several lines, without secrets. Only where it says
    /// more than `text`.
    pub detail: Option<String>,
}

impl From<String> for Failure {
    fn from(text: String) -> Self {
        Failure { text, detail: None }
    }
}

impl From<Failure> for String {
    fn from(f: Failure) -> Self {
        f.text
    }
}

/// A connection to the daemon: TCP, or on macOS its socket
pub trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

pub fn connect(
    addr: SocketAddr,
    verify: bool,
    timeout: Duration,
) -> Result<Box<dyn Stream>, String> {
    let unavailable = |_| tr("retaild is not running").to_string();
    #[cfg(target_os = "macos")]
    if let Some((stream, _)) =
        retail_proto::local::connect_macos(addr).map_err(|e| e.to_string())?
    {
        stream.set_read_timeout(Some(timeout)).ok();
        stream.set_write_timeout(Some(timeout)).ok();
        return Ok(Box::new(stream));
    }

    let stream =
        TcpStream::connect_timeout(&addr, Duration::from_millis(800)).map_err(unavailable)?;
    // Changes carry invite codes, passwords and backups, and their answers
    // are acted on. Check the listener before sending anything to it.
    if verify {
        retail_proto::local::check_listener(addr)?;
    }
    stream.set_read_timeout(Some(timeout)).ok();
    stream.set_write_timeout(Some(timeout)).ok();
    Ok(Box::new(stream))
}

/// A POST to the real daemon with no body, its answer left to read
pub fn open_post(
    addr: SocketAddr,
    path: &str,
    timeout: Duration,
) -> Result<impl Read + use<>, String> {
    let mut s = connect(addr, true, timeout)?;
    let token = retail_proto::local::read_token()
        .map(|t| {
            format!(
                "X-Retail-Token: {t}
"
            )
        })
        .unwrap_or_default();
    let req = format!(
        "POST {path} HTTP/1.1
Host: 127.0.0.1
X-Retail-Local: 1
{token}Connection: close
Content-Length: 0

"
    );
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    Ok(s)
}

/// For threads other than the poller
pub fn status_blocking(addr: SocketAddr) -> Result<retail_proto::api::StatusResponse, String> {
    call(addr, "GET", "/status", None, Duration::from_secs(3))
}

pub fn trusted_status(addr: SocketAddr) -> Result<StatusResponse, String> {
    let stream = connect(addr, true, Duration::from_secs(3))?;
    request(stream, "GET", "/status", None)
}

pub fn post_blocking(addr: SocketAddr, path: &str, body: &str) -> Result<(), String> {
    post_blocking_timeout(addr, path, body, Duration::from_secs(5))
}

pub fn post_blocking_timeout(
    addr: SocketAddr,
    path: &str,
    body: &str,
    timeout: Duration,
) -> Result<(), String> {
    call::<serde_json::Value>(addr, "POST", path, Some(body), timeout).map(|_| ())
}

pub fn call<T: serde::de::DeserializeOwned>(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout: Duration,
) -> Result<T, String> {
    Ok(try_call(addr, method, path, body, timeout)?)
}

/// `call`, with all that is known when it fails
pub fn try_call<T: serde::de::DeserializeOwned>(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout: Duration,
) -> Result<T, Failure> {
    let mut s = connect(addr, method != "GET", timeout)?;
    say(&mut s, method, path, body.unwrap_or("").as_bytes())?;
    try_answer(s)
}

pub fn request<T: serde::de::DeserializeOwned>(
    s: Box<dyn Stream>,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Result<T, String> {
    request_bytes(s, method, path, body.unwrap_or("").as_bytes())
}

/// The same with any body
pub fn request_bytes<T: serde::de::DeserializeOwned>(
    mut s: Box<dyn Stream>,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<T, String> {
    say(&mut s, method, path, body)?;
    answer(s)
}

/// Says a request to the daemon, whose answer is left to read
pub fn say(s: &mut dyn Write, method: &str, path: &str, body: &[u8]) -> Result<(), String> {
    // Read each time because the daemon writes a new token whenever it starts
    let token = (method != "GET")
        .then(retail_proto::local::read_token)
        .flatten()
        .map(|t| format!("X-Retail-Token: {t}\r\n"))
        .unwrap_or_default();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Retail-Local: 1\r\n{token}Connection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes())
        .and_then(|()| s.write_all(body))
        .map_err(|e| e.to_string())
}

/// A whole answer to a request
pub fn answer<T: serde::de::DeserializeOwned>(s: Box<dyn Stream>) -> Result<T, String> {
    Ok(try_answer(s)?)
}

fn try_answer<T: serde::de::DeserializeOwned>(s: Box<dyn Stream>) -> Result<T, Failure> {
    let mut raw = Vec::new();
    // Backups are the largest
    s.take(64 << 20)
        .read_to_end(&mut raw)
        .map_err(|e| e.to_string())?;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed response".to_string())?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let code: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| "malformed status line".to_string())?;
    let body = &raw[split + 4..];
    if (200..300).contains(&code) {
        serde_json::from_slice(body).map_err(|e| format!("bad status JSON: {e}").into())
    } else {
        Err(failure(body, code))
    }
}

/// The daemon's error in the user's language: a known message, else why
/// the server could not be reached (two lines), else as it came
pub fn api_error(body: &[u8], code: u16) -> String {
    failure(body, code).text
}

fn failure(body: &[u8], code: u16) -> Failure {
    let Ok(e) = serde_json::from_slice::<ApiError>(body) else {
        return format!("HTTP {code}").into();
    };
    // A rejected auth key or a damaged code carries no reason
    let text = match e.reason.and_then(crate::words::fail_reason) {
        Some((what, hint)) => format!("{what}\n{hint}"),
        None => friendly(e.error.clone()),
    };
    // An older daemon has only the error itself
    let detail = e.detail.or_else(|| (e.error != text).then_some(e.error));
    Failure { text, detail }
}

fn friendly(msg: String) -> String {
    let known: [(&str, &'static str); 20] = [
        (
            "invalid, used or expired auth key",
            "The invite code or auth key is wrong, already used, or expired.",
        ),
        (
            "too many attempts",
            "Too many attempts. Try again in a minute.",
        ),
        (
            "not a retail invite code",
            "This is not a retail invite code. Paste a code that starts with retail1.",
        ),
        (
            "the invite code is damaged",
            "The invite code is damaged. Copy and paste it again.",
        ),
        (
            "the invite code is incomplete",
            "Only part of the invite code came through. Copy and paste it again.",
        ),
        (
            "request timed out",
            "Could not reach the server. Check the server address and your network.",
        ),
        (
            "connecting to",
            "Could not reach the server. Check the server address and your network.",
        ),
        (
            "not allowed",
            "Permission denied. Run as administrator (on Linux, join the retail group).",
        ),
        ("the server is not running", "The server is not running."),
        ("the request is no longer there", "That request is over."),
        (
            "receiving terminals is off",
            "SSH is off on this computer. Turn it on first.",
        ),
        (
            "turned off or blocked in the meantime",
            "Something was turned off or blocked just now. Try again.",
        ),
        (
            "so SSH is off after a restart",
            "This holds now, but could not be saved. After a restart SSH is off. Is the disk full?",
        ),
        (
            "so it is undone after a restart",
            "This holds now, but could not be saved. After a restart it is as before. Is the disk full?",
        ),
        (
            "only that account can allow this",
            "Terminals open in another account, and only that account can allow this.",
        ),
        (
            "turn that off first",
            "Terminals open in another account now. Turn that off first.",
        ),
        (
            "no SSH server is installed",
            "Install the package openssh-server first.",
        ),
        ("receiving terminals needs systemd", "This needs systemd."),
        (
            "terminals need the token",
            "Sign in to this computer again first, then this works.",
        ),
        (
            "the service here is an older one",
            "Run this once in a terminal, then turn it on again: sudo retaild service register",
        ),
    ];
    known
        .iter()
        .find(|(k, _)| msg.contains(k))
        .map_or(msg, |(_, en)| tr(en).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_say_why_the_server_was_not_reached() {
        let _language = crate::i18n::tests::LANGUAGE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::i18n::set(crate::i18n::LangPref::En);
        let timeout = br#"{"error":"contacting https://vpn.example.com: connecting to 203.0.113.5:443 timed out","reason":"timeout"}"#;
        assert_eq!(
            api_error(timeout, 400),
            "No answer from the server\nThe network may block it, or the server is off"
        );
        // No reason: the known message
        let key =
            br#"{"error":"registration rejected (HTTP 401): invalid, used or expired auth key"}"#;
        assert_eq!(
            api_error(key, 400),
            "The invite code or auth key is wrong, already used, or expired."
        );
        assert_eq!(api_error(b"not json", 502), "HTTP 502");
        // What it was, word for word, goes along
        let older = failure(timeout, 400).detail.unwrap();
        assert!(older.ends_with("203.0.113.5:443 timed out"), "{older}");
        let all = failure(br#"{"error":"x","reason":"timeout","detail":"a\nb"}"#, 400);
        assert_eq!(all.detail.as_deref(), Some("a\nb"));
        assert_eq!(failure(br#"{"error":"odd"}"#, 400).detail, None);
    }
}
