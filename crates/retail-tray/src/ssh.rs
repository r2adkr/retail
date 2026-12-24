//! Other devices asking for a terminal on this one (see the daemon's ssh.rs):
//! each is put to the user in a notice, and an open terminal is told. Only to
//! the account terminals open in, which is the only one that may allow them.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use retail_client::local::user_id;
use retail_proto::Key;
use retail_proto::api::{SshAction, SshAnswer, SshDeviceRequest, SshSession, SshStatus};

use crate::i18n::tr;
use crate::notice::Body;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Answer {
    /// This time
    Allow,
    Always,
    /// Not this time
    No,
    /// Never
    Block,
}

#[derive(Debug)]
pub enum Event {
    /// The notice with this key
    Show(String, Body),
    Close(String),
}

/// What was there at the last look
#[derive(Default)]
pub struct Watch {
    asked: HashSet<u64>,
    /// Not known yet: a terminal open since before this program is no news
    seen: Option<HashSet<u64>>,
    /// When a device's terminals were last told of
    told: HashMap<Key, Instant>,
}

/// Those that were closed again before they were seen are told of once in
/// this time: a script may open one every minute
const BRIEF: Duration = Duration::from_secs(600);

/// The notice's key when something did not work
pub const PROBLEM: &str = "ssh-problem";

fn request_key(id: u64) -> String {
    format!("ssh-request-{id}")
}

/// One for each device: a script may open many in a row
pub fn terminal_key(device: &Key) -> String {
    format!("ssh-open-{}", device.to_base64())
}

impl Watch {
    pub fn update(&mut self, s: Option<&SshStatus>) -> Vec<Event> {
        // Neither has one on Windows, where no terminals open
        let mine = s.filter(|s| s.account_id.is_some() && s.account_id == user_id());
        self.look(mine, Instant::now())
    }

    /// The answer to this request did not arrive: it is put to the user again
    pub fn ask_again(&mut self, id: u64) {
        self.asked.remove(&id);
    }

    fn look(&mut self, s: Option<&SshStatus>, at: Instant) -> Vec<Event> {
        let (requests, sessions) = s.map_or((&[][..], &[][..]), |s| (&s.requests, &s.sessions));
        let recent = s.map_or(&[][..], |s| &s.recent);
        let mut events = Vec::new();
        self.asked.retain(|id| {
            let still = requests.iter().any(|r| r.id == *id);
            if !still {
                events.push(Event::Close(request_key(*id)));
            }
            still
        });
        for r in requests {
            if self.asked.insert(r.id) {
                let body = Body::Request {
                    id: r.id,
                    device: r.node_key,
                    name: r.name.clone(),
                    renamed: r.renamed,
                    guest: r.guest,
                };
                events.push(Event::Show(request_key(r.id), body));
            }
        }
        let now: HashSet<u64> = sessions.iter().chain(recent).map(|t| t.id).collect();
        let seen = self.seen.replace(now);
        let news = |t: &SshSession| seen.as_ref().is_some_and(|s| !s.contains(&t.id));
        let mut shown = HashSet::new();
        for t in sessions.iter().chain(recent).filter(|t| news(t)) {
            let device = t.node_key;
            let open = sessions.iter().filter(|o| o.node_key == device && news(o));
            let ids: Vec<u64> = open.map(|o| o.id).collect();
            let lately = |told: &Instant| at.duration_since(*told) < BRIEF;
            let brief = ids.is_empty() && self.told.get(&device).is_some_and(lately);
            if !shown.insert(device) || brief {
                continue;
            }
            self.told.insert(device, at);
            let name = t.name.clone();
            events.push(Event::Show(
                terminal_key(&device),
                Body::Terminal { name, ids },
            ));
        }
        events
    }
}

fn post(api: SocketAddr, path: &str, body: &impl serde::Serialize) -> Option<Body> {
    let body = serde_json::to_string(body).unwrap_or_default();
    let failed = retail_client::local::post_blocking(api, path, &body).err()?;
    Some(Body::Done {
        text: failed,
        error: true,
        file: None,
    })
}

/// What to say if it did not work
pub fn answer(api: SocketAddr, id: u64, device: Key, answer: Answer) -> Option<Body> {
    if answer == Answer::Block {
        return act(api, device, SshAction::Block);
    }
    let req = SshAnswer {
        allow: matches!(answer, Answer::Allow | Answer::Always),
        always: answer == Answer::Always,
        node_key: device,
    };
    post(api, &format!("/ssh/requests/{id}"), &req)
}

/// Closes these terminals
pub fn end(api: SocketAddr, ids: Vec<u64>) -> Option<Body> {
    let end = |id| post(api, &format!("/ssh/sessions/{id}/end"), &());
    // Each, also after one that did not close
    ids.into_iter().filter_map(end).fold(None, |_, e| Some(e))
}

fn act(api: SocketAddr, device: Key, action: SshAction) -> Option<Body> {
    let device = device.to_base64();
    post(api, "/ssh/devices", &SshDeviceRequest { device, action })
}

/// Opens a terminal on another device, or says why not
pub fn open(device: &Key) -> Option<Body> {
    let why = retail_client::terminal::open(device).err()?;
    Some(Body::Advice {
        title: tr("The terminal did not open").into(),
        text: why,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use retail_proto::api::SshRequest;

    fn status(asking: &[u64], open: &[u64]) -> SshStatus {
        let (node_key, name) = (Key([3; 32]), "laptop".to_string());
        SshStatus {
            on: true,
            requests: (asking.iter())
                .map(|&id| SshRequest {
                    id,
                    node_key,
                    name: name.clone(),
                    renamed: false,
                    guest: false,
                })
                .collect(),
            sessions: (open.iter())
                .map(|&id| SshSession {
                    id,
                    node_key,
                    name: name.clone(),
                    secs: 1,
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn each_request_and_terminal_is_told_once() {
        let mut w = Watch::default();
        let mut keys = |s: &SshStatus| -> Vec<String> {
            (w.look(Some(s), Instant::now()).into_iter())
                .map(|e| match e {
                    Event::Show(k, _) => format!("+{k}"),
                    Event::Close(k) => format!("-{k}"),
                })
                .collect()
        };
        assert_eq!(keys(&status(&[1], &[7])), ["+ssh-request-1"]);
        assert!(keys(&status(&[1], &[7])).is_empty());
        let told = keys(&status(&[2], &[7, 8]));
        assert_eq!(told[..2], ["-ssh-request-1", "+ssh-request-2"]);
        assert!(told.len() == 3 && told[2].starts_with("+ssh-open-"));
        assert_eq!(keys(&status(&[], &[8])), ["-ssh-request-2"]);
        assert!(keys(&status(&[], &[])).is_empty());
    }

    #[test]
    fn a_request_whose_answer_got_lost_is_put_again() {
        let mut w = Watch::default();
        let look = |w: &mut Watch| w.look(Some(&status(&[1], &[])), Instant::now()).len();
        assert_eq!((look(&mut w), look(&mut w)), (1, 0));
        w.ask_again(1);
        assert_eq!((look(&mut w), look(&mut w)), (1, 0));
    }

    #[test]
    fn each_terminal_is_closed_whatever_the_others_do() {
        let api = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = api.local_addr().unwrap();
        let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = asked.clone();
        // Answers none of them
        std::thread::spawn(move || {
            for _ in api.incoming() {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        assert!(matches!(
            end(addr, vec![1, 2, 3]),
            Some(Body::Done { error: true, .. })
        ));
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    /// "Disconnect" is about what the notice tells
    #[test]
    fn a_notice_is_about_the_new_terminals() {
        let mut w = Watch::default();
        w.look(Some(&status(&[], &[7])), Instant::now());
        let told = w.look(Some(&status(&[], &[7, 8, 9])), Instant::now());
        let [Event::Show(_, Body::Terminal { ids, .. })] = &told[..] else {
            panic!("{told:?}");
        };
        assert_eq!(ids, &[8, 9]);
    }

    /// The tray app looks every five seconds, and a command takes less
    #[test]
    fn a_terminal_closed_before_it_was_seen_is_told_of() {
        let mut w = Watch::default();
        let start = Instant::now();
        let mut closed = |id: u64, minute: u64| -> Vec<bool> {
            let mut s = status(&[], &[]);
            s.recent = status(&[], &[id]).sessions;
            let at = start + Duration::from_secs(60 * minute);
            (w.look(Some(&s), at).into_iter())
                .map(|e| match e {
                    Event::Show(_, Body::Terminal { ids, .. }) => ids.is_empty(),
                    _ => false,
                })
                .collect()
        };
        assert!(closed(1, 0).is_empty(), "since before this program");
        assert_eq!(closed(2, 0), [true]);
        assert!(closed(2, 0).is_empty(), "once");
        assert!(closed(3, 1).is_empty(), "a script");
        assert_eq!(closed(4, 11), [true]);
        // Seen open, closing is no news
        let mut w = Watch::default();
        w.look(Some(&status(&[], &[])), start);
        assert_eq!(w.look(Some(&status(&[], &[5])), start).len(), 1);
        let mut s = status(&[], &[]);
        s.recent = status(&[], &[5]).sessions;
        assert!(w.look(Some(&s), start).is_empty());
    }

    #[test]
    fn another_account_is_not_asked() {
        let mut w = Watch::default();
        let mut s = status(&[1], &[]);
        s.account_id = Some(u32::MAX);
        assert!(w.update(Some(&s)).is_empty());
        s.account_id = user_id();
        assert_eq!(w.update(Some(&s)).len(), usize::from(cfg!(unix)));
        // Turned off, or the account changed: nothing to answer any more
        assert_eq!(w.update(None).len(), usize::from(cfg!(unix)));
    }
}
