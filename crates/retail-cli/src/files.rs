//! `retail send` and `retail files`: what the apps do with files, for a
//! terminal and for devices without a desktop.

use std::collections::HashSet;
use std::io::{IsTerminal, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use retail_client::config::Config;
use retail_client::receive;
use retail_client::send::{self, Step};
use retail_client::words::file_name;
use retail_proto::api::{FileOffer, PeerStatus, StatusResponse};

use crate::Client;

#[derive(Subcommand)]
pub enum FilesCmd {
    /// Take files that are waiting: the ones given, or all of them
    Accept {
        /// Their numbers, as `retail files` lists them
        #[arg(conflicts_with = "wait")]
        ids: Vec<u64>,
        /// Save them in this folder instead of Downloads
        #[arg(long, value_name = "FOLDER")]
        to: Option<PathBuf>,
        /// Stay, and take every file 'My devices' send from now on
        #[arg(long)]
        wait: bool,
        /// With --wait: take files from every device that may send some
        #[arg(long, requires = "wait")]
        from_anyone: bool,
    },
    /// Refuse files that are waiting
    Decline {
        #[arg(required = true)]
        ids: Vec<u64>,
    },
    /// Have your tray app save files from 'My devices' without asking, in the
    /// network this device is in now
    Always {
        #[arg(value_name = "true|false", num_args = 0..=1, default_missing_value = "true", default_value = "true")]
        on: bool,
    },
}

/// How far a transfer is, in one line that is written over, if somebody looks
struct Line {
    shown: bool,
    last: Option<Instant>,
}

impl Line {
    fn new() -> Self {
        Line {
            shown: std::io::stderr().is_terminal(),
            last: None,
        }
    }

    fn bytes(&mut self, text: &str, done: u64, total: u64) {
        let due = (self.last).is_none_or(|t| t.elapsed() >= Duration::from_millis(200));
        if self.shown && due {
            self.last = Some(Instant::now());
            let percent = (done * 100).checked_div(total).unwrap_or(100);
            eprint!("\r\x1b[K{text} {percent}% of {}", size(total));
            let _ = std::io::stderr().flush();
        }
    }

    fn say(&mut self, text: &str) {
        self.clear();
        eprintln!("{text}");
    }

    fn clear(&mut self) {
        if self.shown && self.last.take().is_some() {
            eprint!("\r\x1b[K");
        }
    }
}

pub fn size(bytes: u64) -> String {
    let mut n = bytes as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if n < 1000.0 {
            let digits = usize::from(unit != "B" && n < 100.0);
            return format!("{n:.digits$} {unit}");
        }
        n /= 1000.0;
    }
    format!("{n:.1} TB")
}

/// The device meant, which can take files from this one
fn receiver<'a>(st: &'a StatusResponse, device: &str) -> Result<&'a PeerStatus> {
    let d = device.trim().to_ascii_lowercase();
    let short = |p: &PeerStatus| p.dns_name.split('.').next().unwrap_or("").to_string();
    // What only one device can have goes first: they name themselves
    let unique = st.peers.iter().find(|p| {
        p.ip.to_string() == d
            || p.node_key.to_string() == device.trim()
            || (!p.dns_name.is_empty() && (p.dns_name == d || short(p) == d))
    });
    let peer = match unique {
        Some(p) => p,
        None => {
            let called: Vec<_> = (st.peers.iter())
                .filter(|p| p.hostname.to_ascii_lowercase() == d)
                .collect();
            match called[..] {
                [] => bail!("no device {device} (see `retail status`)"),
                [p] => p,
                _ => bail!(
                    "several devices are called {device}; give the address of one: {}",
                    (called.iter().map(|p| p.ip.to_string()))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            }
        }
    };
    if peer.wireguard {
        bail!("{device} has only the WireGuard app, which takes no files");
    }
    if peer.refuses_files {
        bail!("{device} takes no files from this device: the network's groups do not allow it");
    }
    if !peer.online {
        bail!("{device} is not connected");
    }
    Ok(peer)
}

pub async fn send(client: &Client, device: String, paths: Vec<PathBuf>) -> Result<()> {
    // Said before the first one is on its way
    for p in &paths {
        std::fs::metadata(p).with_context(|| format!("{}", p.display()))?;
    }
    let st: StatusResponse = client.get("/status").await?;
    let ip = receiver(&st, &device)?.ip;
    let failed = tokio::task::spawn_blocking(move || {
        let _awake = retail_client::awake::Awake::new();
        let mut failed = 0;
        for path in paths {
            // `.` and `..` have no name of their own
            let path = match path.file_name() {
                Some(_) => path,
                None => path.canonicalize().unwrap_or(path),
            };
            let mut line = Line::new();
            let mut name = send::file_name(&path);
            let result = send::send_path(ip, &path, &mut |now, step| {
                name = now.to_string();
                match step {
                    Step::Compressing => line.say(&format!("compressing {name}")),
                    Step::Waiting => line.say(&format!("waiting for {device} to accept {name}")),
                    Step::Reconnecting => line.say("connection lost, trying to go on"),
                    Step::Sending { done, total } => {
                        line.bytes(&format!("sending {name}"), done, total);
                    }
                }
            });
            line.clear();
            let (text, bad) = send::outcome(&name, &device, &result);
            if bad {
                failed += 1;
                eprintln!("{text}");
            } else {
                println!("{text}");
            }
        }
        failed
    })
    .await?;
    if failed > 0 {
        crate::tell_agent();
        std::process::exit(1);
    }
    Ok(())
}

/// Offers of `st` that `accept` takes
fn wanted<'a>(st: &'a StatusResponse, ids: &[u64], own_only: bool) -> Result<Vec<&'a FileOffer>> {
    if let Some(id) = (ids.iter()).find(|id| !st.file_offers.iter().any(|o| o.id == **id)) {
        bail!("no file {id} is waiting (see `retail files`)");
    }
    Ok((st.file_offers.iter())
        .filter(|o| ids.is_empty() || ids.contains(&o.id))
        .filter(|o| !own_only || o.own)
        .collect())
}

/// Whether it was saved
fn take(api: SocketAddr, offer: &FileOffer, dir: &std::path::Path) -> bool {
    let mut line = Line::new();
    let name = file_name(&offer.name);
    let text = format!("receiving {name}");
    let got = receive::receive(
        api,
        offer.id,
        &offer.name,
        offer.guest,
        dir,
        &mut |n, total| {
            line.bytes(&text, n, total);
        },
    );
    line.clear();
    match got {
        Ok(path) => println!("saved {} (from {})", path.display(), offer.from),
        // The tray app or somebody else was faster, or the sender left
        Err(e) if e.gone => eprintln!("{name}: no longer offered"),
        Err(e) => {
            eprintln!("could not save {name}: {}", e.why);
            return false;
        }
    }
    true
}

pub async fn run(client: &Client, api: &str, cmd: Option<FilesCmd>) -> Result<()> {
    let st: StatusResponse = client.get("/status").await?;
    match cmd {
        None => {
            if st.file_offers.is_empty() {
                println!("no files are waiting");
            }
            for o in &st.file_offers {
                println!(
                    "{:<4} {:<40} {:>9}  from {}",
                    o.id,
                    file_name(&o.name),
                    size(o.size),
                    o.from
                );
            }
            if Config::load().takes_own_files(st.server.as_deref()) {
                println!(
                    "Your tray app saves files from 'My devices' without asking (`retail files always false`)."
                );
            }
        }
        Some(FilesCmd::Decline { ids }) => {
            wanted(&st, &ids, false)?;
            for id in ids {
                let path = format!("/files/{id}/decline");
                client.post::<(), serde_json::Value>(&path, None).await?;
            }
        }
        Some(FilesCmd::Always { on }) => {
            let server = st.server.context("this device is in no network")?;
            let now = Config::change(|c| c.take_own_files(&server, on));
            if now.takes_own_files(Some(&server)) {
                println!("files from 'My devices' are saved in Downloads without asking");
            } else {
                println!("the tray app asks about every file");
            }
        }
        Some(FilesCmd::Accept {
            ids,
            to,
            wait,
            from_anyone,
        }) => {
            let api: SocketAddr = api.parse().context("--api takes an address and port")?;
            let dir = to.unwrap_or_else(receive::downloads);
            if !wait {
                let offers: Vec<_> = wanted(&st, &ids, false)?.into_iter().cloned().collect();
                if offers.is_empty() {
                    bail!("no files are waiting");
                }
                let all = move || offers.iter().filter(|o| !take(api, o, &dir)).count();
                if tokio::task::spawn_blocking(all).await? > 0 {
                    crate::tell_agent();
                    std::process::exit(1);
                }
                return Ok(());
            }
            eprintln!("saving what arrives in {} (Ctrl+C ends it)", dir.display());
            let mut seen = HashSet::new();
            loop {
                // A daemon that restarts (an update) is waited for
                if let Ok(st) = client.get::<StatusResponse>("/status").await {
                    // It numbers its offers from 1 again
                    seen.retain(|id| st.file_offers.iter().any(|o| o.id == *id));
                    for offer in wanted(&st, &[], !from_anyone)? {
                        if seen.insert(offer.id) {
                            let (offer, dir) = (offer.clone(), dir.clone());
                            tokio::task::spawn_blocking(move || take(api, &offer, &dir));
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(peers: serde_json::Value, offers: serde_json::Value) -> StatusResponse {
        serde_json::from_value(serde_json::json!({
            "state": "running", "server": "https://home", "control_connected": true,
            "self_node": null, "last_error": null, "peers": peers, "file_offers": offers,
        }))
        .unwrap()
    }

    fn peer(host: &str, ip: &str, dns: &str, more: serde_json::Value) -> serde_json::Value {
        let mut p = serde_json::json!({
            "hostname": host, "ip": ip, "online": true, "endpoint": null, "candidates": [],
            "node_key": "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=",
            "last_handshake_secs": null, "tx_bytes": 0, "rx_bytes": 0, "dns_name": dns,
        });
        p.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        p
    }

    #[test]
    fn files_go_only_to_the_one_device_meant() {
        let none = serde_json::json!({});
        let st = status(
            serde_json::json!([
                peer("pc", "100.64.0.2", "pc.retail.internal", none.clone()),
                peer("pc", "100.64.0.3", "pc-2.retail.internal", none.clone()),
                peer("Mac", "100.64.0.4", "", none.clone()),
                peer("mac", "100.64.0.5", "", none),
                peer(
                    "phone",
                    "100.64.0.6",
                    "phone.retail.internal",
                    serde_json::json!({"wireguard": true})
                ),
                peer(
                    "nas",
                    "100.64.0.7",
                    "nas.retail.internal",
                    serde_json::json!({"refuses_files": true})
                ),
                peer(
                    "off",
                    "100.64.0.8",
                    "off.retail.internal",
                    serde_json::json!({"online": false})
                ),
            ]),
            serde_json::json!([]),
        );
        let to = |d: &str| receiver(&st, d).map(|p| p.ip.to_string());
        assert_eq!(to("PC").unwrap(), "100.64.0.2");
        assert_eq!(to("pc-2.retail.internal").unwrap(), "100.64.0.3");
        assert_eq!(to("100.64.0.4").unwrap(), "100.64.0.4");
        for refused in ["mac", "phone", "nas", "off", "nobody"] {
            assert!(to(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn waiting_takes_only_own_devices_files_unless_told() {
        let st = status(
            serde_json::json!([]),
            serde_json::json!([
                {"id": 1, "from": "pc", "name": "a", "size": 1, "own": true},
                {"id": 2, "from": "guest", "name": "b", "size": 1, "guest": true},
            ]),
        );
        let ids = |ids: &[u64], own| {
            let w = wanted(&st, ids, own)?;
            Ok::<_, anyhow::Error>(w.iter().map(|o| o.id).collect::<Vec<_>>())
        };
        assert_eq!(ids(&[], true).unwrap(), [1]);
        assert_eq!(ids(&[], false).unwrap(), [1, 2]);
        assert_eq!(ids(&[2], false).unwrap(), [2]);
        assert!(ids(&[3], false).is_err());
    }

    #[test]
    fn sizes_are_short() {
        let texts = [0, 999, 1500, 250_000_000, 3 * 10u64.pow(12)].map(size);
        assert_eq!(texts, ["0 B", "999 B", "1.5 KB", "250 MB", "3.0 TB"]);
    }
}
