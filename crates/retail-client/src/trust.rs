//! What the server changed and the user has to allow (the daemon's trust.rs),
//! worded and with its answers, the same for every program here.

use std::net::SocketAddr;
use std::time::Duration;

use retail_proto::Key;
use retail_proto::api::{StatusResponse, TrustAction, TrustAsk, TrustRequest, TrustStatus};

use crate::i18n::{tr, trf};
use crate::words::few;

#[derive(Clone, Debug, PartialEq)]
pub enum Do {
    Tell(TrustAction),
    /// Shows all of them, in the main app
    Look,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub label: &'static str,
    pub then: Do,
    /// What most will want
    pub main: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Question {
    pub title: &'static str,
    pub text: String,
    pub choices: Vec<Choice>,
}

pub fn answer(r: &TrustRequest, on: bool) -> TrustAction {
    TrustAction::Answer {
        device: r.node_key,
        ask: r.ask,
        on,
    }
}

pub fn question(r: &TrustRequest) -> Question {
    let choice = |label, on| Choice {
        label,
        then: Do::Tell(answer(r, on)),
        main: on,
    };
    Question {
        title: match r.ask {
            TrustAsk::Device => tr("Not the same device as before"),
            _ => tr("Changed by the server"),
        },
        text: match r.ask {
            TrustAsk::Device => trf(
                "{device} has the name or address of a device you had before, but is a different one. Allow it only if you set it up anew.",
                &[("device", &r.name)],
            ),
            TrustAsk::Route(net) => trf(
                "{device} wants to lead this device's connections to {net}. Allow it only if you set that up.",
                &[("device", &r.name), ("net", &net)],
            ),
            TrustAsk::Helper => tr("The server wants this device to pass on the network's connections and to open ports on the router. Allow it only if you chose that.").into(),
        },
        choices: vec![
            choice(tr("Don't allow"), false),
            choice(tr("Allow"), true),
        ],
    }
}

/// Something refused: the device, and what of it
pub fn refused(r: &TrustRequest) -> (String, String) {
    match r.ask {
        TrustAsk::Device => (r.name.clone(), tr("Blocked").into()),
        TrustAsk::Route(net) => (r.name.clone(), net.to_string()),
        TrustAsk::Helper => (tr("This device").into(), tr("Helper node").into()),
    }
}

/// The questions to put to the user in notices, each with a name of its own.
/// Many at once become one.
pub fn questions(t: &TrustStatus) -> Vec<(String, Question)> {
    if t.requests.len() <= 2 {
        let named = |r: &TrustRequest| {
            let key = format!("trust-{}-{:?}", r.node_key.to_base64(), r.ask);
            (key, question(r))
        };
        return t.requests.iter().map(named).collect();
    }
    let mut names: Vec<String> = t.requests.iter().map(|r| refused(r).0).collect();
    names.dedup();
    let q = Question {
        title: tr("Changed by the server"),
        text: trf(
            "Waiting for you to allow them: {names}",
            &[("names", &few(&names, 4))],
        ),
        choices: vec![Choice {
            label: tr("View"),
            then: Do::Look,
            main: true,
        }],
    };
    vec![("trust-many".into(), q)]
}

/// Whether the user is waited for
pub fn asks(s: &StatusResponse) -> bool {
    s.trust.as_ref().is_some_and(|t| !t.requests.is_empty())
}

pub fn blocked(s: &StatusResponse, device: &Key) -> bool {
    let refused = s.trust.iter().flat_map(|t| &t.refused);
    refused
        .into_iter()
        .any(|r| r.ask == TrustAsk::Device && r.node_key == *device)
}

pub fn act(addr: SocketAddr, action: &TrustAction) -> Result<StatusResponse, String> {
    let body = serde_json::to_string(action).unwrap_or_default();
    crate::local::call(addr, "POST", "/trust", Some(&body), Duration::from_secs(10))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_become_one() {
        let request = |n: u8| TrustRequest {
            node_key: Key([n; 32]),
            name: format!("n{n}"),
            ask: TrustAsk::Device,
        };
        let mut t = TrustStatus {
            requests: vec![request(1), request(2)],
            ..Default::default()
        };
        let q = questions(&t);
        assert_eq!(q.len(), 2);
        assert!(q[0].0 != q[1].0);
        let yes = q[0].1.choices.iter().find(|c| c.main).unwrap();
        assert_eq!(yes.then, Do::Tell(answer(&request(1), true)));
        t.requests.push(request(3));
        assert_eq!(questions(&t)[0].0, "trust-many");
        assert!(questions(&t)[0].1.text.contains("n1"));
    }
}
