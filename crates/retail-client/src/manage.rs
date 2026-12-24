//! Managing a network: the one hosted on this device, through its local API,
//! or one whose host lets this device manage it, through the web admin page
//! that host has at its address in the network. There WireGuard says who asks
//! and keeps what is said private, so the requests are plain HTTP.

use std::io::{ErrorKind, Write};
use std::net::{SocketAddr, SocketAddrV4, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use retail_proto::api::{ClientFiles, ServerStatus};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::i18n::tr;
use crate::local::{self, Stream};
use crate::server;

/// How long a status may take
const SOON: Duration = Duration::from_secs(5);
/// Programs for installers are tens of MiB, maybe over the internet
const LONG: Duration = Duration::from_secs(600);

/// Where a network is managed
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum At {
    /// On this device, by its retaild
    Here(SocketAddr),
    /// On the device that hosts it
    There(SocketAddrV4),
}

impl From<SocketAddr> for At {
    fn from(api: SocketAddr) -> At {
        At::Here(api)
    }
}

/// What the web admin page is given
#[derive(Deserialize)]
struct Page {
    server: ServerStatus,
    #[serde(default)]
    admins: Vec<i64>,
    #[serde(default)]
    clients: Vec<ClientFiles>,
}

/// The web page's name for a path of the local API
fn on_web(path: &str) -> String {
    match path.strip_prefix("/server").unwrap_or(path) {
        "/invite" => "/api/invites".into(),
        start_or_stop @ ("/start" | "/stop") => format!("/api/server{start_or_stop}"),
        rest => format!("/api{rest}"),
    }
}

fn silent() -> String {
    tr("The device with the server does not answer. Is it on, and are both connected?").into()
}

fn not_allowed() -> String {
    tr("This device may no longer manage that network.").into()
}

/// Says a request to the web page, whose answer is left to read. HTTP/1.0
/// has the answer end with the connection instead of coming in pieces.
fn open(
    at: SocketAddrV4,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> Result<Box<dyn Stream>, String> {
    let mut s = TcpStream::connect_timeout(&at.into(), SOON).map_err(|_| silent())?;
    s.set_read_timeout(Some(timeout)).ok();
    s.set_write_timeout(Some(timeout)).ok();
    let head = format!(
        "{method} {path} HTTP/1.0\r\nHost: {at}\r\nX-Retail-Web: 1\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    // A device that is not allowed is hung up on without a word
    let said = (s.write_all(head.as_bytes())).and_then(|()| s.write_all(body));
    match said.and_then(|()| s.peek(&mut [0])) {
        Ok(0) => Err(not_allowed()),
        Ok(_) => Ok(Box::new(s)),
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Err(silent()),
        Err(_) => Err(not_allowed()),
    }
}

fn ask<T: DeserializeOwned>(
    at: SocketAddrV4,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> Result<T, String> {
    local::answer(open(at, method, path, body, timeout)?).map_err(refused)
}

/// Its refusal of a device in the words for whoever manages from there
fn refused(e: String) -> String {
    if e == tr("Permission denied. Run as administrator (on Linux, join the retail group).") {
        return not_allowed();
    }
    e
}

impl At {
    fn page(at: SocketAddrV4) -> Result<Page, String> {
        ask(at, "GET", "/api/status", b"", SOON)
    }

    pub fn status(self) -> Result<ServerStatus, String> {
        match self {
            At::Here(api) => local::call(api, "GET", "/server", None, SOON),
            At::There(at) => {
                let p = At::page(at)?;
                Ok(ServerStatus {
                    admins: p.admins,
                    ..p.server
                })
            }
        }
    }

    /// The programs installers are made of there
    pub fn clients(self) -> Result<Vec<ClientFiles>, String> {
        match self {
            At::Here(api) => local::call(api, "GET", "/server/clients", None, SOON),
            At::There(at) => Ok(At::page(at)?.clients),
        }
    }

    /// Has `path`, as the local API calls it, done and gives its answer
    pub fn post<T: DeserializeOwned>(
        self,
        path: &str,
        body: &impl serde::Serialize,
        timeout: Duration,
    ) -> Result<T, String> {
        let body = serde_json::to_string(body).map_err(|e| e.to_string())?;
        match self {
            At::Here(api) => local::call(api, "POST", path, Some(&body), timeout),
            At::There(at) => ask(at, "POST", &on_web(path), body.as_bytes(), timeout),
        }
    }

    /// The same for a change, and how things are after it
    pub fn change(
        self,
        path: &str,
        body: &impl serde::Serialize,
        timeout: Duration,
    ) -> Result<ServerStatus, String> {
        match self {
            At::Here(_) => self.post(path, body, timeout),
            // The page only says that it was done
            At::There(_) => {
                let _: serde_json::Value = self.post(path, body, timeout)?;
                self.status()
            }
        }
    }

    /// Fetches the official programs for the system `variant`
    pub fn fetch(self, variant: &str) -> Result<(), String> {
        let path = format!("/server/clients/{variant}/fetch");
        let body = serde_json::json!({});
        self.post::<serde_json::Value>(&path, &body, LONG)
            .map(|_| ())
    }

    /// Gives the server a program for the system `variant` built elsewhere
    pub fn supply(self, variant: &str, file: &Path) -> Result<(), String> {
        let name = file.file_name().unwrap_or_default().to_string_lossy();
        let plain = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
        if name.is_empty() || !name.chars().all(plain) {
            return Err(format!("{name}: {}", tr("This is none of the programs.")));
        }
        let bytes = std::fs::read(file).map_err(|e| format!("{name}: {e}"))?;
        let path = format!("/server/clients/{variant}/{name}");
        let done: Result<serde_json::Value, String> = match self {
            At::Here(api) => local::connect(api, true, LONG)
                .and_then(|s| local::request_bytes(s, "POST", &path, &bytes)),
            At::There(at) => ask(at, "POST", &on_web(&path), &bytes, LONG),
        };
        done.map(|_| ()).map_err(|e| format!("{name}: {e}"))
    }

    /// Saves the installer of a named invite for `variant` in `dir`
    pub fn package(self, id: i64, variant: &str, dir: &Path) -> Result<PathBuf, String> {
        let s: Box<dyn Stream> = match self {
            At::Here(api) => {
                let path = format!("/server/invites/{id}/package/{variant}");
                let mut s = local::connect(api, true, LONG)?;
                local::say(&mut s, "POST", &path, b"")?;
                s
            }
            At::There(at) => {
                let path = format!("/download/{id}/{variant}");
                open(at, "GET", &path, b"", LONG)?
            }
        };
        server::save_answer(s, dir).map_err(refused)
    }

    /// Opens the web admin page, signed in
    pub fn open_web(self) -> Result<(), String> {
        match self {
            At::Here(api) => server::open_web(api),
            At::There(at) => {
                server::open_browser(&format!("http://{at}/"));
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    /// A host that gives `answers` one after the other, and the heads and
    /// bodies it was sent
    fn host(answers: Vec<String>) -> (SocketAddrV4, std::thread::JoinHandle<Vec<String>>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let SocketAddr::V4(at) = l.local_addr().unwrap() else {
            unreachable!()
        };
        let asked = std::thread::spawn(move || {
            let one = |answer: String| {
                let (mut s, _) = l.accept().unwrap();
                let mut got = Vec::new();
                let mut b = [0; 1];
                while !got.ends_with(b"\r\n\r\n") {
                    s.read_exact(&mut b).unwrap();
                    got.push(b[0]);
                }
                let head = String::from_utf8(got).unwrap();
                let n = head.split("Content-Length: ").nth(1).unwrap();
                let mut body = vec![0; n.lines().next().unwrap().parse().unwrap()];
                s.read_exact(&mut body).unwrap();
                s.write_all(answer.as_bytes()).unwrap();
                head + &String::from_utf8(body).unwrap()
            };
            answers.into_iter().map(one).collect()
        });
        (at, asked)
    }

    fn ok(body: serde_json::Value) -> String {
        format!("HTTP/1.0 200 OK\r\n\r\n{body}")
    }

    #[test]
    fn another_devices_server_is_asked_as_its_page_asks() {
        let status = serde_json::json!({"server": ServerStatus { running: true, ..Default::default() },
            "admins": [4], "clients": []});
        let (at, asked) = host(vec![ok(serde_json::json!({"ok": true})), ok(status)]);
        let body = serde_json::json!({"tags": ["a"]});
        let s = At::There(at)
            .change("/server/nodes/4/tags", &body, SOON)
            .unwrap();
        assert!(s.running);
        assert_eq!(s.admins, [4]);
        let asked = asked.join().unwrap();
        assert!(asked[0].starts_with("POST /api/nodes/4/tags HTTP/1.0\r\n"));
        assert!(asked[0].contains(&format!("\r\nHost: {at}\r\nX-Retail-Web: 1\r\n")));
        assert!(asked[0].ends_with(r#"{"tags":["a"]}"#));
        assert!(asked[1].starts_with("GET /api/status "));
    }

    #[test]
    fn paths_of_the_page() {
        for (here, there) in [
            ("/server/invite", "/api/invites"),
            ("/server/invites/3/code", "/api/invites/3/code"),
            ("/server/stop", "/api/server/stop"),
            ("/server/mesh-cidr", "/api/mesh-cidr"),
            ("/server/wireguard", "/api/wireguard"),
        ] {
            assert_eq!(on_web(here), there);
        }
    }

    #[test]
    fn an_installer_comes_from_the_page_and_a_refusal_is_said() {
        let _language = crate::i18n::tests::LANGUAGE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::i18n::set(crate::i18n::LangPref::En);
        let file =
            "HTTP/1.0 200 OK\r\nContent-Disposition: attachment; filename=\"a.exe\"\r\n\r\nMZ";
        let no = "HTTP/1.0 401 Unauthorized\r\n\r\n{\"error\":\"not allowed\"}";
        let (at, asked) = host(vec![file.into(), no.into()]);
        let dir = std::env::temp_dir().join(format!("retail-there-{}", std::process::id()));
        let got = At::There(at).package(7, "windows-x86_64", &dir).unwrap();
        assert_eq!(std::fs::read(&got).unwrap(), b"MZ");
        assert_eq!(got, dir.join("a.exe"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            At::There(at).status().unwrap_err(),
            "This device may no longer manage that network."
        );
        assert!(asked.join().unwrap()[0].starts_with("GET /download/7/windows-x86_64 "));
    }
}
