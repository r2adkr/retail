//! Files on their way to other devices. They belong to the app, not to its
//! window: closing the window lets a transfer finish (see main.rs).

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{App, AppContext, Context, Entity, Global};
use retail_client::send::{self, Step};
use retail_client::server;

/// How often a running transfer's progress is drawn
const REDRAW: Duration = Duration::from_millis(100);

#[derive(Clone)]
pub struct Send {
    pub id: usize,
    pub device: String,
    /// As it is sent: a folder's zip has another name than the folder
    pub name: String,
    pub state: State,
}

#[derive(Clone)]
pub enum State {
    Queued,
    Running(Step, Instant),
    /// How it went in a sentence, and whether it failed
    Done(String, bool),
}

impl Send {
    pub fn running(&self) -> bool {
        !matches!(self.state, State::Done(..))
    }
}

/// The installer of an invite, saved for the person joining. Here because it
/// can take minutes, and is finished without the window too.
pub enum Installer {
    Saving,
    Saved(PathBuf),
    Failed(String),
}

#[derive(Default)]
pub struct Sends {
    pub list: Vec<Send>,
    pub installer: Option<Installer>,
    /// A transfer ended that no window was open to show
    pub untold: bool,
    next: usize,
}

struct Shared(Entity<Sends>);
impl Global for Shared {}

impl Sends {
    pub fn init(cx: &mut App) {
        let sends = cx.new(|_| Sends::default());
        cx.set_global(Shared(sends));
    }

    /// Saves the installer of invite `id` for one system to Downloads
    pub fn save(&mut self, id: i64, variant: &'static str, cx: &mut Context<Self>) {
        if matches!(self.installer, Some(Installer::Saving)) {
            return;
        }
        self.installer = Some(Installer::Saving);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let saved = cx
                .background_executor()
                .spawn(async move {
                    server::package(crate::view::api(), id, variant, &server::downloads_dir())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.installer = Some(match saved {
                    Ok(path) => Installer::Saved(path),
                    Err(e) => Installer::Failed(e),
                });
                cx.notify();
            });
        })
        .detach();
    }

    pub fn global(cx: &App) -> Entity<Sends> {
        cx.global::<Shared>().0.clone()
    }

    pub fn running(&self) -> bool {
        self.list.iter().any(Send::running) || matches!(self.installer, Some(Installer::Saving))
    }

    pub fn clear_done(&mut self, cx: &mut Context<Self>) {
        self.list.retain(Send::running);
        cx.notify();
    }

    /// Sends `paths` to a device, one after the other: it asks its user about
    /// each and takes only a few questions at a time
    pub fn start(
        &mut self,
        ip: Ipv4Addr,
        device: String,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let mut jobs = Vec::new();
        for path in paths {
            let send = Send {
                id: self.next,
                device: device.clone(),
                name: send::file_name(&path),
                state: State::Queued,
            };
            self.next += 1;
            jobs.push((path, Arc::new(Mutex::new(send.clone()))));
            self.list.push(send);
        }
        let shown: Vec<_> = jobs.iter().map(|(_, s)| s.clone()).collect();
        std::thread::spawn(move || {
            for (path, shared) in jobs {
                // A panic while sending must not leave it "sending" for good
                let result = std::panic::catch_unwind(|| {
                    let mut began = None;
                    send::send_path(ip, &path, &mut |name, step| {
                        // The time left is counted from the first byte
                        let since = match step {
                            Step::Sending { .. } => *began.get_or_insert_with(Instant::now),
                            _ => Instant::now(),
                        };
                        let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
                        s.name = name.to_string();
                        s.state = State::Running(step, since);
                    })
                })
                .unwrap_or_else(|_| Err("panic".into()));
                let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
                let (text, failed) = send::outcome(&s.name, &device, &result);
                s.state = State::Done(text, failed);
            }
        });
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(REDRAW).await;
                let now: Vec<Send> = shown
                    .iter()
                    .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()).clone())
                    .collect();
                let running = now.iter().any(Send::running);
                let kept = this.update(cx, |this, cx| {
                    this.untold |= cx.windows().is_empty() && now.iter().any(|s| !s.running());
                    for s in now {
                        if let Some(old) = this.list.iter_mut().find(|o| o.id == s.id) {
                            *old = s;
                        }
                    }
                    cx.notify();
                });
                if !running || kept.is_err() {
                    return;
                }
            }
        })
        .detach();
        cx.notify();
    }
}
