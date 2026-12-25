//! `retail trust`: what the network's server changed and the user has to allow
//! (see retail-daemon's trust.rs).

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use retail_client::trust::{question, refused};
use retail_proto::Key;
use retail_proto::api::{StatusResponse, TrustAction, TrustAsk, TrustRequest, TrustStatus};
use retail_proto::route::Ipv4Net;

use crate::Client;

#[derive(Subcommand)]
pub enum TrustCmd {
    /// Show what waits for you, and what you refused
    List,
    /// Connect to a device that has the name or address of another
    Allow { device: String },
    /// Do not connect to a device
    Block { device: String },
    /// Reach a network (192.168.0.0/24) through a device
    Route {
        device: String,
        net: Ipv4Net,
        #[arg(value_name = "true|false", num_args = 0..=1, default_missing_value = "true", default_value = "true")]
        on: bool,
    },
    /// Let this device pass on the network's connections, as its helper node
    Helper {
        #[arg(value_name = "true|false", num_args = 0..=1, default_missing_value = "true", default_value = "true")]
        on: bool,
    },
    /// Allow whatever the server changes, without asking. For a device with
    /// nobody at it.
    Open {
        #[arg(value_name = "true|false", num_args = 0..=1, default_missing_value = "true", default_value = "true")]
        on: bool,
    },
}

/// The device called `name`, or with that key
fn meant(st: &StatusResponse, t: &TrustStatus, name: &str) -> Result<Key> {
    let peers = st.peers.iter().map(|p| (p.node_key, &p.hostname));
    let asked = t.requests.iter().chain(&t.refused);
    let of = |all: &mut dyn Iterator<Item = (Key, &String)>| {
        let mut keys: Vec<Key> = all
            .filter(|(k, n)| n.eq_ignore_ascii_case(name) || k.to_base64() == name)
            .map(|(k, _)| k)
            .collect();
        keys.sort_by_key(|k| k.0);
        keys.dedup();
        keys
    };
    // What waits is meant first: another may have the same name
    let mut keys = of(&mut asked.map(|r| (r.node_key, &r.name)));
    if keys.is_empty() {
        keys = of(&mut peers.into_iter());
    }
    match keys[..] {
        [one] => Ok(one),
        [] => bail!("no device called {name} (see `retail trust`)"),
        _ => bail!(
            "several devices have the name {name}: use a key instead\n  {}",
            keys.iter()
                .map(Key::to_base64)
                .collect::<Vec<_>>()
                .join("\n  ")
        ),
    }
}

pub async fn trust(client: &Client, cmd: Option<TrustCmd>) -> Result<()> {
    let st: StatusResponse = client.get("/status").await?;
    let t = st.trust.clone().context("not in a network")?;
    let me = st.self_node.as_ref().map(|n| n.node_key);
    let answer = |device, ask, on| TrustAction::Answer { device, ask, on };
    let action = match cmd.unwrap_or(TrustCmd::List) {
        TrustCmd::List => {
            print!("{}", describe(&t));
            return Ok(());
        }
        TrustCmd::Allow { device } => answer(meant(&st, &t, &device)?, TrustAsk::Device, true),
        TrustCmd::Block { device } => answer(meant(&st, &t, &device)?, TrustAsk::Device, false),
        TrustCmd::Route { device, net, on } => {
            answer(meant(&st, &t, &device)?, TrustAsk::Route(net), on)
        }
        TrustCmd::Helper { on } => answer(me.context("not connected")?, TrustAsk::Helper, on),
        TrustCmd::Open { on } => TrustAction::Open { on },
    };
    let st: StatusResponse = client.post("/trust", Some(&action)).await?;
    print!("{}", describe(&st.trust.context("not in a network")?));
    Ok(())
}

/// One line for `retail status`
pub fn waiting(t: &TrustStatus) -> Option<String> {
    let n = t.requests.len();
    (n > 0).then(|| format!("waiting for you: {n} changed by the server (`retail trust`)"))
}

fn command(r: &TrustRequest) -> String {
    let name = &r.name;
    match r.ask {
        TrustAsk::Device => format!("retail trust allow {name}"),
        TrustAsk::Route(net) => format!("retail trust route {name} {net}"),
        TrustAsk::Helper => "retail trust helper".into(),
    }
}

fn describe(t: &TrustStatus) -> String {
    let mut out = String::new();
    if t.open {
        out += "Whatever the server changes is allowed (`retail trust open false` to be asked)\n";
    }
    for r in &t.requests {
        let no = match r.ask {
            TrustAsk::Device => format!("retail trust block {}", r.name),
            _ => format!("{} false", command(r)),
        };
        let (text, yes) = (question(r).text, command(r));
        out += &format!("{text}\n  yes: {yes}\n  no:  {no}\n");
    }
    for r in &t.refused {
        let (name, what) = refused(r);
        out += &format!("Refused: {name}, {what}   (allow: {})\n", command(r));
    }
    if out.is_empty() {
        out += "Nothing waits for you\n";
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_waits_is_meant_first() {
        let st = |peers| -> StatusResponse {
            serde_json::from_value(serde_json::json!({
                "state": "running", "server": null, "control_connected": true,
                "self_node": null, "peers": peers, "last_error": null, "prefs": {},
            }))
            .unwrap()
        };
        let request = |n: u8| TrustRequest {
            node_key: Key([n; 32]),
            name: "laptop".into(),
            ask: TrustAsk::Device,
        };
        let mut t = TrustStatus {
            requests: vec![request(1)],
            ..Default::default()
        };
        let st = st(serde_json::json!([]));
        assert_eq!(meant(&st, &t, "Laptop").unwrap(), Key([1; 32]));
        t.refused.push(request(2));
        assert!(meant(&st, &t, "laptop").is_err(), "which of them");
        let second = Key([2; 32]).to_base64();
        assert_eq!(meant(&st, &t, &second).unwrap(), Key([2; 32]));
        assert!(meant(&st, &t, "desk").is_err());
        assert!(describe(&t).contains("yes: retail trust allow laptop"));
    }
}
