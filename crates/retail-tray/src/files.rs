//! Sending files to other devices, and taking the ones they send (see the
//! daemon's files.rs). Sending connects straight to the other device's mesh
//! address. Offers, transfers and how they ended show in retail's own notice
//! windows (notice.rs); an accepted file goes into the user's Downloads,
//! never over an existing file. Files from the administrator's own devices
//! may be taken without asking (`Config::take_own_files`).

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use retail_client::receive::{self, Refused};
use retail_client::send;
use retail_client::words::file_name;
use retail_proto::api::FileOffer;
use winit::event_loop::EventLoopProxy;

use crate::UserEvent;
use crate::i18n::trf;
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
    let body = match save(api, id, name, guest, &key, text) {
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
    let body = match save(api, offer.id, &offer.name, offer.guest, &key, text) {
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
    let _ = receive::decline(api, id);
}

/// Into Downloads, with the progress in the notice `key`
fn save(
    api: SocketAddr,
    id: u64,
    name: &str,
    guest: bool,
    key: &str,
    text: String,
) -> Result<PathBuf, Refused> {
    let mut progress = Progress {
        key,
        text,
        total: 0,
        last: Instant::now() - Duration::from_secs(1),
    };
    let dir = receive::downloads();
    receive::receive(api, id, name, guest, &dir, &mut |done, total| {
        progress.total = total;
        progress.update(done);
    })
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
