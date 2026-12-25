//! What the app's screen shows, worded here so that it says the same as the
//! programs for computers.

use retail_client::i18n::{tr, trf};
use retail_client::trust::{self, Do};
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
    "Always accept files from my devices",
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

/// How a file is taken, and how that ended. `from` is the sending device of a
/// file nobody was asked about: no question named it.
pub fn receiving(name: &str, from: Option<&str>) -> String {
    let name = words::file_name(name);
    match from {
        Some(device) => trf(
            "Receiving {name} from {device}…",
            &[("device", &device), ("name", &name)],
        ),
        None => trf("Receiving {name}…", &[("name", &name)]),
    }
}

pub fn saved(name: &str, from: Option<&str>) -> String {
    let name = words::file_name(name);
    match from {
        Some(device) => trf(
            "Saved {name} from {device} in Downloads.",
            &[("device", &device), ("name", &name)],
        ),
        None => trf("Saved {name} in Downloads.", &[("name", &name)]),
    }
}

pub fn not_saved(name: &str, error: &str) -> String {
    let name = words::file_name(name);
    trf(
        "Could not save {name}: {error}",
        &[("name", &name), ("error", &error)],
    )
}

/// Whose files are saved without asking: the devices by name, so that one put
/// into the group by mistake is seen
fn own_devices(s: &StatusResponse) -> String {
    let own = s.peers.iter().filter(|p| p.own);
    let names: Vec<&str> = own.map(|p| p.hostname.as_str()).collect();
    if names.is_empty() {
        tr("Saved in Downloads without asking.").to_string()
    } else {
        names.join(", ")
    }
}

/// The server's address without the scheme, as people know it
fn server_name(url: &str) -> &str {
    url.trim_start_matches("https://")
        .trim_start_matches("http://")
}

/// What the server changed, with the answers to it
fn asks(s: &StatusResponse) -> Vec<Value> {
    let Some(t) = &s.trust else {
        return Vec::new();
    };
    let all = t.requests.iter().map(trust::question);
    all.map(|q| {
        // The devices are on this very screen
        let answers = q.choices.iter().filter_map(|c| match &c.then {
            Do::Tell(action) => Some(json!({"label": c.label, "action": action, "main": c.main})),
            Do::Look => None,
        });
        json!({
            "title": q.title, "text": q.text,
            "answers": answers.collect::<Vec<_>>(),
        })
    })
    .collect()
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
                "files": p.online && p.takes_files(),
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
            let (name, size) = (words::file_name(&o.name), words::bytes(o.size));
            let mut text = trf(
                "{from} wants to send you {name} ({size}).",
                &[("from", &o.from), ("name", &name), ("size", &size)],
            );
            if o.guest {
                text += " ";
                text += tr("It is not one of your own devices.");
            }
            json!({
                "id": o.id,
                // What it is saved as; the others are shown
                "name": o.name,
                "title": trf("File from {device}", &[("device", &o.from)]),
                "own": o.own,
                "text": text,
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
        "me": s.self_node.as_ref().map(|n| {
            // Whether there may be others of the same person: not on a guest's
            let own = n.own != Some(false);
            json!({
                "name": n.hostname, "ip": n.ip.to_string(), "own": own,
                "ownDevices": own_devices(s),
            })
        }),
        // Which network this is: a setting may hold for some only
        "server": s.server.as_deref().unwrap_or_default(),
        "count": trf(
            "{online} of {total} connected",
            &[("online", &online), ("total", &s.peers.len())],
        ),
        "peers": peers,
        "asks": asks(s),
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

    #[test]
    fn what_the_server_changed_comes_with_its_answers() {
        use retail_proto::api::TrustAction;
        let mut s = status(json!([]));
        let key = retail_proto::Key([7; 32]);
        s.trust = serde_json::from_value(json!({"requests": [
            {"node_key": key, "name": "desk", "ask": {"route": "192.168.0.0/24"}},
        ]}))
        .unwrap();
        let v = &state(&s, &[])["asks"][0];
        let allow = &v["answers"][1];
        assert_eq!(allow["main"], true);
        // As it comes back from the app
        let action: TrustAction = serde_json::from_value(allow["action"].clone()).unwrap();
        assert!(matches!(action, TrustAction::Answer { device, on: true, .. } if device == key));
    }

    #[test]
    fn the_setting_names_the_devices_it_covers() {
        let peer = |name: &str, own: bool| {
            json!({
                "hostname": name, "ip": "100.64.0.2", "online": false, "own": own,
                "node_key": retail_proto::Key([7; 32]).to_string(), "endpoint": null,
                "candidates": [], "last_handshake_secs": null, "tx_bytes": 0, "rx_bytes": 0,
            })
        };
        let covered = |peers: Value| {
            let mut s = status(peers);
            s.self_node = serde_json::from_value(json!({
                "hostname": "phone", "ip": "100.64.0.9", "endpoints": [],
                "node_key": retail_proto::Key([9; 32]).to_string(),
            }))
            .unwrap();
            state(&s, &[])["me"]["ownDevices"].clone()
        };
        assert_eq!(
            covered(json!([
                peer("desk", true),
                peer("guest", false),
                peer("laptop", true)
            ])),
            "desk, laptop"
        );
        assert_eq!(
            covered(json!([peer("guest", false)])),
            tr("Saved in Downloads without asking.")
        );
    }

    #[test]
    fn the_app_knows_the_network_and_whose_file_it_is() {
        let mut s = status(json!([]));
        s.file_offers = serde_json::from_value(json!([
            {"id": 1, "from": "desk", "name": "a.txt", "size": 1, "own": true},
            {"id": 2, "from": "guest", "name": "b.txt", "size": 1, "guest": true},
        ]))
        .unwrap();
        let v = state(&s, &[]);
        assert_eq!(v["server"], "https://192.0.2.1:8443");
        assert_eq!(v["offers"][0]["own"], true);
        assert_eq!(v["offers"][1]["own"], false);
        let text = |n: usize| v["offers"][n]["text"].as_str().unwrap().to_string();
        assert!(!text(0).contains("own devices") && text(1).contains("own devices"));
        s.server = None;
        assert_eq!(state(&s, &[])["server"], "");
    }

    #[test]
    fn a_file_taken_unasked_names_its_device() {
        assert_eq!(
            receiving("a.txt", Some("desk")),
            "Receiving a.txt from desk…"
        );
        assert_eq!(
            saved("a.txt", Some("desk")),
            "Saved a.txt from desk in Downloads."
        );
        // The question did already
        assert_eq!(receiving("a.txt", None), "Receiving a.txt…");
        assert_eq!(saved("a.txt", None), "Saved a.txt in Downloads.");
        assert_eq!(not_saved("a.txt", "full"), "Could not save a.txt: full");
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
