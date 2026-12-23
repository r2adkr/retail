//! What the app's screen shows, worded here so that it says the same as the
//! programs for computers.

use retail_client::i18n::{tr, trf};
use retail_client::words::{self, Tone};
use retail_proto::api::{BackendState, StatusResponse};
use serde_json::{Value, json};

/// A file on its way, or just arrived
#[derive(Clone, Debug)]
pub struct Transfer {
    pub id: u64,
    pub text: String,
    pub done: u64,
    pub total: u64,
    pub finished: bool,
    pub failed: bool,
}

/// The fixed texts of the app, which it looks up by their English
pub const LABELS: &[&str] = &[
    "Accept",
    "Address",
    "Android did not allow the VPN. Press Connect and allow it.",
    "Back",
    "Cancel",
    "Clear",
    "Connect",
    "Connect first to send files.",
    "Connect with an invite code to join the network.",
    "Connecting…",
    "Connection",
    "Current",
    "Decline",
    "Devices",
    "Disconnect",
    "Exit node",
    "Files from other devices",
    "From the network's administrator. It starts with retail1.",
    "Invite code",
    "Join",
    "Join a network",
    "Log out",
    "Name",
    "Network",
    "No other devices yet.",
    "None",
    "Paste",
    "Remove from list",
    "Received",
    "Send files…",
    "Send to a device",
    "Sent",
    "Settings",
    "Stop using exit node",
    "Switch",
    "This device",
    "This phone's name",
    "Transfers",
    "Update",
    "Use as exit node",
    "Wake up",
];

pub fn labels() -> Value {
    LABELS
        .iter()
        .map(|&en| (en.to_string(), Value::from(tr(en))))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn tone(t: Tone) -> &'static str {
    match t {
        Tone::Good => "good",
        Tone::Fair => "fair",
        Tone::Off => "off",
        Tone::Bad => "bad",
    }
}

fn lines((what, hint): (String, Option<String>)) -> Value {
    json!([what, hint.unwrap_or_default()])
}

/// The server's address without the scheme, as people know it
fn server_name(url: &str) -> &str {
    url.trim_start_matches("https://")
        .trim_start_matches("http://")
}

pub fn state(s: &StatusResponse, transfers: &[Transfer]) -> Value {
    let (line, line_tone) = words::status_line(s);
    let exit = s.active_exit_node();
    let peers: Vec<Value> = s
        .peers
        .iter()
        .map(|p| {
            let (path, path_tone) = words::path_line(s, p);
            let used = exit == Some(p.node_key);
            let line = match p.rtt_ms {
                Some(ms) if p.online => format!("{path} · {ms} ms"),
                _ => path,
            };
            let path = line.clone();
            let line = if used {
                trf("{detail} · used as exit node", &[("detail", &line)])
            } else {
                line
            };
            json!({
                "key": p.node_key.to_string(),
                "name": p.hostname,
                "ip": p.ip.to_string(),
                "path": path,
                "line": line,
                "tone": tone(path_tone),
                "why": words::path_reason(p),
                "online": p.online,
                "exit": p.exit_node,
                "exitUsed": used,
                "canWake": p.can_wake && !p.online,
                "files": p.online && !p.wireguard,
                "sent": words::bytes(p.total_tx_bytes.unwrap_or(p.tx_bytes)),
                "received": words::bytes(p.total_rx_bytes.unwrap_or(p.rx_bytes)),
            })
        })
        .collect();
    let servers: Vec<Value> = s
        .servers
        .iter()
        .map(|v| json!({"server": v.server, "name": server_name(&v.server), "current": v.current}))
        .collect();
    let offers: Vec<Value> = s
        .file_offers
        .iter()
        .map(|o| {
            let size = words::bytes(o.size);
            json!({
                "id": o.id,
                "name": o.name,
                "text": trf(
                    "{from} wants to send you {name} ({size}).",
                    &[("from", &o.from), ("name", &o.name), ("size", &size)],
                ),
            })
        })
        .collect();
    let transfers: Vec<Value> = transfers
        .iter()
        .map(|t| {
            json!({
                "id": t.id, "text": t.text, "done": t.done, "total": t.total,
                "finished": t.finished, "failed": t.failed,
            })
        })
        .collect();
    let online = s.peers.iter().filter(|p| p.online).count();
    json!({
        "joined": s.state != BackendState::NeedsLogin,
        "running": s.state == BackendState::Running,
        "line": line,
        "tone": tone(line_tone),
        // Not the first seconds: the app draws again when anything changes
        "since": s.connected_secs.filter(|secs| *secs >= 60).map(|secs| {
            trf("Connected for {time}", &[("time", &words::duration(secs))])
        }),
        "error": words::error_text(s).map(lines),
        "conflict": words::conflict_text(s).map(lines),
        "me": s.self_node.as_ref().map(|n| json!({"name": n.hostname, "ip": n.ip.to_string()})),
        "count": trf(
            "{online} of {total} connected",
            &[("online", &online), ("total", &s.peers.len())],
        ),
        "peers": peers,
        "exitUsed": exit.is_some(),
        "servers": servers,
        "offers": offers,
        "transfers": transfers,
        "version": s.update.current,
        "update": s.update.latest.as_ref().filter(|_| s.update.available).map(|v| {
            trf("retail {version} is available", &[("version", v)])
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(peers: Value) -> StatusResponse {
        serde_json::from_value(json!({
            "state": "running",
            "server": "https://192.0.2.1:8443",
            "control_connected": true,
            "self_node": null,
            "peers": peers,
            "last_error": null,
        }))
        .unwrap()
    }

    #[test]
    fn a_device_is_worded_with_its_path() {
        let key = retail_proto::Key([7; 32]).to_string();
        let s = status(json!([{
            "hostname": "desk", "ip": "100.64.0.2", "node_key": key, "online": true,
            "endpoint": "192.0.2.7:41641", "candidates": [], "last_handshake_secs": 1,
            "tx_bytes": 0, "rx_bytes": 2048, "exit_node": true, "rtt_ms": 12,
        }]));
        let v = state(&s, &[]);
        assert_eq!(v["running"], true);
        let p = &v["peers"][0];
        assert_eq!(p["line"], format!("{} · 12 ms", tr("Direct")));
        assert_eq!(p["tone"], "good");
        assert_eq!(p["received"], "2.0 KB");
        assert_eq!((&p["files"], &p["canWake"]), (&json!(true), &json!(false)));
        assert_eq!(p["key"], key);
    }

    /// The app asks for texts by their English: one it does not find here
    /// would show in English everywhere
    #[test]
    fn the_app_finds_every_text() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/app/java/dev/retail");
        let mut asked = 0;
        for f in std::fs::read_dir(dir).unwrap() {
            let java = std::fs::read_to_string(f.unwrap().path()).unwrap();
            for (at, call) in java.match_indices("t(\"") {
                if java[..at].ends_with(|c: char| c.is_alphanumeric()) {
                    continue;
                }
                let en = java[at + call.len()..].split('"').next().unwrap();
                asked += 1;
                assert!(LABELS.contains(&en), "{en:?} is not in LABELS");
            }
        }
        assert!(asked > 20, "{asked}");
    }
}
