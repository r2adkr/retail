//! retail's own notices, in a small window at the edge of the screen
//! instead of the system's notifications: about files (an offer to accept
//! or decline, a transfer under way, and how it ended; `files.rs` posts
//! them through the event loop) and about a device's path dropping to the
//! relay and coming back (`pathwatch.rs`), and about terminals other devices
//! open here (`ssh.rs`). One window per notice, stacked.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use tiny_skia::{Color, Pixmap, Rect};

use crate::draw::{Canvas, Theme, contains, shade, with_alpha};
use crate::i18n::{tr, trf};
use crate::ssh::Answer;
use crate::text::{Fonts, Weight};
use retail_client::trust::{Do, Question};
use retail_client::words::{bytes, file_name};
use retail_proto::Key;
#[cfg(test)]
use retail_proto::api::PathReason;
use retail_proto::api::SshRequest;

pub const WIDTH: f32 = 360.0;
const PAD: f32 = 16.0;
const LOGO: f32 = 32.0;
const TEXT_X: f32 = PAD + LOGO + 12.0;
const TEXT_PX: f32 = 13.0;
const LINE_H: f32 = 18.0;
/// The code to compare
const CODE_H: f32 = 40.0;
const BUTTON_H: f32 = 32.0;
/// How long the notice of a transfer that worked stays
const DONE_FOR: Duration = Duration::from_secs(8);
/// How long a path notice stays
const PATH_FOR: Duration = Duration::from_secs(12);
/// How long its buttons do nothing after it came up, moved or changed: a
/// click under way then was meant for something else
const SETTLE: Duration = Duration::from_millis(700);

#[derive(Clone, Debug)]
pub enum Body {
    /// Another device wants to send a file
    Offer {
        id: u64,
        from: String,
        name: String,
        size: u64,
        /// It is not one of the administrator's own devices, as this one is
        guest: bool,
    },
    /// Waiting for an answer, or sending/receiving (`total` once known)
    Busy {
        text: String,
        done: u64,
        total: Option<u64>,
    },
    /// How it ended; a received file can be shown in its folder
    Done {
        text: String,
        error: bool,
        file: Option<PathBuf>,
    },
    /// The way to a device changed: to the relay (`slow`) or back to direct
    Path {
        device: String,
        text: String,
        slow: bool,
    },
    /// What the user can do about something; stays until it is over
    Advice { title: String, text: String },
    /// Another device wants to open a terminal here
    Request {
        request: SshRequest,
        /// One's own devices are asked about only once
        always_own: bool,
    },
    /// About which devices this one connects to
    Trust(Question),
    /// Another device opened one
    Terminal {
        name: String,
        /// Those it tells of that are still open
        ids: Vec<u64>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// The offer, its file's name, and whether a guest's device sends it
    Accept(u64, String, bool),
    Decline(u64),
    Answer(u64, Key, Answer),
    Trust(Do),
    /// Those the notice told of
    EndTerminals(Vec<u64>),
    Show(PathBuf),
    Close,
}

pub struct Notice {
    pub key: String,
    pub body: Body,
    pub dark: bool,
    pub cursor: Option<(f32, f32)>,
    /// When it closes by itself
    pub expires: Option<Instant>,
    /// When the bytes began to move, and a recent (time, bytes) for the speed
    since: Option<Instant>,
    recent: Option<(Instant, u64)>,
    /// Bytes per second, smoothed
    pub rate: f64,
    regions: Vec<(Rect, Action)>,
    /// Where it is, and when its buttons begin to work
    place: Option<(f64, f64, f64)>,
    settled: Instant,
}

impl Notice {
    pub fn new(key: String, body: Body, dark: bool) -> Self {
        let mut n = Notice {
            key,
            body: body.clone(),
            dark,
            cursor: None,
            expires: None,
            since: None,
            recent: None,
            rate: 0.0,
            regions: Vec::new(),
            place: None,
            settled: Instant::now(),
        };
        n.set(body);
        n.settle();
        n
    }

    fn settle(&mut self) {
        if self.has_buttons() {
            self.settled = Instant::now() + SETTLE;
        }
    }

    /// To compare with the one on the other device
    fn code(&self) -> Option<&str> {
        match &self.body {
            Body::Request { request, .. } => request.code.as_deref(),
            _ => None,
        }
    }

    /// What its buttons are about
    fn about(&self) -> (String, String, Option<Key>, Option<u64>) {
        let (device, file) = match &self.body {
            Body::Request { request, .. } => (Some(request.node_key), None),
            Body::Offer { id, .. } => (None, Some(*id)),
            _ => (None, None),
        };
        let text = self.text() + self.code().unwrap_or_default();
        (self.title(), text, device, file)
    }

    pub fn set(&mut self, mut body: Body) {
        // Another terminal of a device whose notice is still there
        if let (Body::Terminal { ids, .. }, Body::Terminal { ids: before, .. }) =
            (&mut body, &self.body)
        {
            let more = before.iter().filter(|id| !ids.contains(id)).copied();
            let more: Vec<u64> = more.collect();
            ids.extend(more);
        }
        if let Body::Busy {
            done,
            total: Some(_),
            ..
        } = body
        {
            let now = Instant::now();
            self.since.get_or_insert(now);
            if let Some((at, before)) = self.recent {
                let secs = now.duration_since(at).as_secs_f64();
                if secs >= 0.5 {
                    let r = done.saturating_sub(before) as f64 / secs;
                    self.rate = if self.rate == 0.0 {
                        r
                    } else {
                        self.rate * 0.6 + r * 0.4
                    };
                    self.recent = Some((now, done));
                }
            } else {
                self.recent = Some((now, done));
            }
        }
        self.expires = match body {
            // What went wrong stays until it was seen: nobody may be here
            Body::Done { error: false, .. } | Body::Terminal { .. } => {
                Some(Instant::now() + DONE_FOR)
            }
            Body::Path { .. } => Some(Instant::now() + PATH_FOR),
            _ => None,
        };
        let before = self.about();
        self.body = body;
        if self.about() != before {
            self.settle();
        }
    }

    /// Shown at this place, with this height
    pub fn placed(&mut self, x: f64, y: f64, h: f64) {
        if self.place.replace((x, y, h)) != Some((x, y, h)) {
            self.settled = Instant::now() + SETTLE;
        }
    }

    /// When its buttons begin to work, if they do not yet
    pub fn settles(&self) -> Option<Instant> {
        (self.settled > Instant::now()).then_some(self.settled)
    }

    /// These terminals are open now. Whether that ended all this told of.
    pub fn still_open(&mut self, open: impl Fn(u64) -> bool) -> bool {
        let Body::Terminal { ids, .. } = &mut self.body else {
            return false;
        };
        let was = !ids.is_empty();
        ids.retain(|id| open(*id));
        was && ids.is_empty()
    }

    /// The pointer over it keeps it open
    pub fn hold(&mut self) {
        if let Some(e) = &mut self.expires {
            *e = (*e).max(Instant::now() + Duration::from_secs(3));
        }
    }

    fn title(&self) -> String {
        match &self.body {
            Body::Offer { from, .. } => trf("File from {device}", &[("device", from)]),
            Body::Path { device, .. } => trf("Connection to {device}", &[("device", device)]),
            Body::Advice { title, .. } => title.clone(),
            Body::Request { .. } => tr("Terminal request (SSH)").into(),
            Body::Trust(q) => q.title.into(),
            Body::Terminal { ids, .. } if !ids.is_empty() => tr("Terminal open (SSH)").into(),
            Body::Terminal { .. } => tr("Terminal closed (SSH)").into(),
            _ => "retail".into(),
        }
    }

    fn text(&self) -> String {
        match &self.body {
            Body::Offer {
                name, size, guest, ..
            } => {
                let mut text = format!("{} · {}", file_name(name), bytes(*size));
                if *guest {
                    text += ". ";
                    text += tr("It is not one of your own devices.");
                }
                text
            }
            Body::Busy { text, .. }
            | Body::Done { text, .. }
            | Body::Path { text, .. }
            | Body::Advice { text, .. }
            | Body::Trust(Question { text, .. }) => text.clone(),
            Body::Request {
                request,
                always_own,
            } => retail_client::words::terminal_request(request, *always_own),
            Body::Terminal { name, ids } => trf(
                if ids.is_empty() {
                    "{device} had a terminal open on this computer. It is closed now."
                } else {
                    "{device} opened a terminal on this computer."
                },
                &[("device", name)],
            ),
        }
    }

    fn lines(&self, fonts: &Fonts) -> Vec<String> {
        crate::text::wrap(fonts, &self.text(), TEXT_PX, WIDTH - TEXT_X - PAD - 20.0)
            .into_iter()
            // Enough for the longest request with the longest name, whose last
            // words matter
            .take(16)
            .collect()
    }

    /// Whether it waits for an answer
    pub fn asks(&self) -> bool {
        matches!(
            self.body,
            Body::Offer { .. } | Body::Request { .. } | Body::Trust(_)
        )
    }

    fn has_buttons(&self) -> bool {
        match &self.body {
            Body::Done { file, .. } => file.is_some(),
            Body::Terminal { ids, .. } => !ids.is_empty(),
            Body::Trust(q) => !q.choices.is_empty(),
            _ => self.asks(),
        }
    }

    pub fn height(&self, fonts: &Fonts) -> f32 {
        let lines = self.lines(fonts).len().max(1) as f32;
        let mut h = PAD + 20.0 + lines * LINE_H;
        if let Body::Busy { total, .. } = self.body {
            h += 14.0;
            if total.is_some() {
                h += 18.0;
            }
        }
        if self.has_buttons() {
            h += 12.0 + BUTTON_H;
        }
        if self.code().is_some() {
            h += CODE_H;
        }
        let second_row = match &self.body {
            Body::Request { request, .. } => !request.outdated,
            Body::Trust(q) => q.choices.len() > 2,
            _ => false,
        };
        if second_row {
            h += 8.0 + BUTTON_H;
        }
        (h + PAD).max(PAD * 2.0 + LOGO)
    }

    pub fn action_at(&self, x: f32, y: f32) -> Option<Action> {
        if self.settles().is_some() {
            return None;
        }
        self.regions
            .iter()
            .find(|(r, _)| contains(r, x, y))
            .map(|(_, a)| a.clone())
    }

    fn hovered(&self, r: &Rect) -> bool {
        self.cursor.is_some_and(|(x, y)| contains(r, x, y))
    }

    pub fn render(&mut self, fonts: &Fonts, pix: &mut Pixmap, scale: f32) {
        let t = Theme::new(self.dark);
        let h = self.height(fonts);
        let lines = self.lines(fonts);
        self.regions.clear();
        let mut c = Canvas { pix, fonts, scale };
        c.fill_rect(0.0, 0.0, WIDTH, h, t.bg);
        c.stroke_rrect(0.5, 0.5, WIDTH - 1.0, h - 1.0, 10.0, t.border);
        crate::setup::logo(&mut c, PAD, PAD, LOGO, true);

        // Close
        let close = Rect::from_xywh(WIDTH - PAD - 20.0, PAD - 4.0, 24.0, 24.0).unwrap();
        if self.hovered(&close) {
            c.fill_rrect(close.x(), close.y(), 24.0, 24.0, 6.0, t.hover);
        }
        let (cx, cy) = (close.x() + 12.0, close.y() + 12.0);
        c.line((cx - 4.5, cy - 4.5), (cx + 4.5, cy + 4.5), 1.4, t.dim);
        c.line((cx + 4.5, cy - 4.5), (cx - 4.5, cy + 4.5), 1.4, t.dim);
        self.regions.push((close, Action::Close));

        c.text(
            &self.title(),
            TEXT_X,
            PAD + 13.0,
            13.5,
            Weight::Semibold,
            t.text,
            Some(WIDTH - TEXT_X - PAD - 28.0),
        );
        let color = match self.body {
            Body::Done { error: true, .. } => t.red,
            Body::Path { slow: true, .. } => t.amber,
            _ => t.dim,
        };
        let mut y = PAD + 20.0;
        for line in &lines {
            c.text(
                line,
                TEXT_X,
                y + 13.0,
                TEXT_PX,
                Weight::Regular,
                color,
                None,
            );
            y += LINE_H;
        }
        if let Some(code) = self.code() {
            let (px, w) = (26.0, Weight::Semibold);
            c.text(code, TEXT_X, y + 31.0, px, w, t.text, None);
            y += CODE_H;
        }

        match &self.body {
            Body::Busy { done, total, .. } => {
                let w = WIDTH - TEXT_X - PAD;
                y += 6.0;
                c.fill_rrect(TEXT_X, y, w, 4.0, 2.0, t.surface);
                match total {
                    Some(total) if *total > 0 => {
                        let f = (*done as f32 / *total as f32).clamp(0.0, 1.0);
                        c.fill_rrect(TEXT_X, y, (w * f).max(4.0), 4.0, 2.0, t.accent);
                        let pct = format!("{}%", (f * 100.0).floor());
                        let line = gauge(*done, *total, self.rate);
                        c.text(&line, TEXT_X, y + 22.0, 12.0, Weight::Regular, t.dim, None);
                        let pw = c.measure(&pct, 12.0, Weight::Semibold);
                        c.text(
                            &pct,
                            TEXT_X + w - pw,
                            y + 22.0,
                            12.0,
                            Weight::Semibold,
                            t.text,
                            None,
                        );
                    }
                    // Waiting for an answer: no amount yet
                    _ => c.fill_rrect(TEXT_X, y, w * 0.25, 4.0, 2.0, t.gray),
                }
            }
            Body::Offer {
                id, name, guest, ..
            } => {
                let bw = (WIDTH - TEXT_X - PAD - 8.0) / 2.0;
                let by = y + 12.0;
                let (id, name, guest) = (*id, name.clone(), *guest);
                self.button(
                    &mut c,
                    &t,
                    tr("Decline"),
                    TEXT_X,
                    by,
                    bw,
                    false,
                    Action::Decline(id),
                );
                self.button(
                    &mut c,
                    &t,
                    tr("Accept"),
                    TEXT_X + bw + 8.0,
                    by,
                    bw,
                    true,
                    Action::Accept(id, name, guest),
                );
            }
            Body::Done {
                file: Some(file), ..
            } => {
                let label = tr("Show in folder");
                let bw = c.measure(label, 13.0, Weight::Semibold) + 28.0;
                let file = file.clone();
                self.button(
                    &mut c,
                    &t,
                    label,
                    TEXT_X,
                    y + 12.0,
                    bw,
                    false,
                    Action::Show(file),
                );
            }
            Body::Request { request, .. } => {
                let (id, device) = (request.id, request.node_key);
                let shown = if request.outdated { 2 } else { 4 };
                let answers = [
                    (tr("Block"), Answer::Block),
                    (tr("Don't allow"), Answer::No),
                    (tr("Always allow"), Answer::Always),
                    (tr("Allow"), Answer::Allow),
                ];
                let bw = (WIDTH - TEXT_X - PAD - 8.0) / 2.0;
                for (i, (label, answer)) in answers.into_iter().take(shown).enumerate() {
                    let x = TEXT_X + (i % 2) as f32 * (bw + 8.0);
                    let y = y + (i / 2) as f32 * (BUTTON_H + 8.0);
                    let (main, what) =
                        (answer == Answer::Allow, Action::Answer(id, device, answer));
                    self.button(&mut c, &t, label, x, y + 12.0, bw, main, what);
                }
            }
            Body::Trust(q) => {
                let choices = q.choices.clone();
                let half = (WIDTH - TEXT_X - PAD - 8.0) / 2.0;
                let odd = choices.len() % 2;
                for (i, choice) in choices.into_iter().enumerate() {
                    // One left over takes the whole of the first row
                    let (x, bw) = match (i, odd) {
                        (0, 1) => (TEXT_X, 2.0 * half + 8.0),
                        _ => (TEXT_X + ((i + odd) % 2) as f32 * (half + 8.0), half),
                    };
                    let y = y + 12.0 + ((i + odd) / 2) as f32 * (BUTTON_H + 8.0);
                    let what = Action::Trust(choice.then);
                    self.button(&mut c, &t, choice.label, x, y, bw, choice.main, what);
                }
            }
            Body::Terminal { ids, .. } if !ids.is_empty() => {
                let (label, what) = (tr("Disconnect"), Action::EndTerminals(ids.clone()));
                let bw = c.measure(label, 13.0, Weight::Semibold) + 28.0;
                self.button(&mut c, &t, label, TEXT_X, y + 12.0, bw, false, what);
            }
            Body::Done { .. } | Body::Path { .. } | Body::Advice { .. } | Body::Terminal { .. } => {
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn button(
        &mut self,
        c: &mut Canvas,
        t: &Theme,
        label: &str,
        x: f32,
        y: f32,
        w: f32,
        primary: bool,
        action: Action,
    ) {
        let r = Rect::from_xywh(x, y, w, BUTTON_H).unwrap();
        let ready = self.settles().is_none();
        let (bg, fg) = match primary {
            true if ready => (t.accent, Color::WHITE),
            // Looks like it does nothing while it does nothing
            true => (with_alpha(t.accent, 0.5), Color::WHITE),
            false if ready => (t.surface, t.text),
            false => (t.surface, t.dim),
        };
        let bg = if ready && self.hovered(&r) {
            shade(bg, if self.dark || primary { 1.12 } else { 0.95 })
        } else {
            bg
        };
        c.fill_rrect(x, y, w, BUTTON_H, 8.0, bg);
        let tw = c.measure(label, 13.0, Weight::Semibold);
        c.text(
            label,
            x + (w - tw) / 2.0,
            y + 21.0,
            13.0,
            Weight::Semibold,
            fg,
            None,
        );
        self.regions.push((r, action));
    }
}

/// "412 MB / 1.0 GB · 45 MB/s · 23 s left"
fn gauge(done: u64, total: u64, rate: f64) -> String {
    let mut s = format!("{} / {}", bytes(done), bytes(total));
    if rate >= 1.0 {
        s.push_str(&format!(" · {}/s", bytes(rate as u64)));
        let left = (total.saturating_sub(done) as f64 / rate).ceil() as u64;
        let left = if left >= 3600 {
            format!("{}h {}m", left / 3600, left % 3600 / 60)
        } else if left >= 60 {
            format!("{}m {}s", left / 60, left % 60)
        } else {
            format!("{left}s")
        };
        s.push_str(&format!(" · {}", trf("{time} left", &[("time", &left)])));
    }
    s
}

/// Opens the folder holding `file`, with it selected where the system can
pub fn show_in_folder(file: &std::path::Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", file.display()))
            .spawn();
    }
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open")
        .arg("-R")
        .arg(file)
        .spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    if let Some(dir) = file.parent() {
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offers_answer_with_their_own_id() {
        let fonts = Fonts::load().unwrap();
        let mut n = Notice::new(
            "offer-7".into(),
            Body::Offer {
                id: 7,
                from: "laptop".into(),
                name: "photo.jpg".into(),
                size: 2_000_000,
                guest: true,
            },
            false,
        );
        let h = n.height(&fonts);
        let mut pix = Pixmap::new(WIDTH as u32, h as u32).unwrap();
        n.render(&fonts, &mut pix, 1.0);
        assert!(n.expires.is_none());
        n.settled = Instant::now();
        let accept = n.action_at(WIDTH - PAD - 10.0, h - PAD - 10.0);
        assert_eq!(accept, Some(Action::Accept(7, "photo.jpg".into(), true)));
        assert_eq!(
            n.action_at(TEXT_X + 10.0, h - PAD - 10.0),
            Some(Action::Decline(7))
        );
        n.set(Body::Done {
            text: "done".into(),
            error: false,
            file: None,
        });
        assert!(n.expires.is_some());
    }

    fn asks(id: u64, node_key: Key, code: Option<&str>) -> Body {
        Body::Request {
            request: SshRequest {
                id,
                node_key,
                name: "laptop".into(),
                renamed: true,
                guest: false,
                path: None,
                code: code.map(str::to_string),
                outdated: false,
            },
            always_own: false,
        }
    }

    #[test]
    fn a_request_for_a_terminal_has_four_answers() {
        let fonts = Fonts::load().unwrap();
        let device = Key([5; 32]);
        let mut n = Notice::new("ssh-request-3".into(), asks(3, device, None), false);
        assert!(n.asks() && n.expires.is_none());
        let h = n.height(&fonts);
        let mut pix = Pixmap::new(WIDTH as u32, h as u32).unwrap();
        n.render(&fonts, &mut pix, 1.0);
        n.settled = Instant::now();
        let at = |x: f32, up: f32| n.action_at(x, h - PAD - 10.0 - up);
        let answer = |a| Some(Action::Answer(3, device, a));
        let (left, right, up) = (TEXT_X + 10.0, WIDTH - PAD - 10.0, BUTTON_H + 8.0);
        assert_eq!(at(left, up), answer(Answer::Block));
        assert_eq!(at(right, up), answer(Answer::No));
        assert_eq!(at(left, 0.0), answer(Answer::Always));
        assert_eq!(at(right, 0.0), answer(Answer::Allow));
        // One that slides under a pointer about to click
        let allow = |n: &Notice| n.action_at(WIDTH - PAD - 10.0, h - PAD - 10.0);
        n.placed(1.0, 2.0, 3.0);
        assert_eq!(allow(&n), None);
        n.settled = Instant::now();
        n.placed(1.0, 2.0, 3.0);
        assert!(allow(&n).is_some(), "it did not move");
        n.placed(1.0, 9.0, 3.0);
        assert!(allow(&n).is_none() && n.settles().is_some());
        // The same device asks again, or another one does
        n.settled = Instant::now();
        n.set(asks(4, device, None));
        assert!(n.settles().is_none(), "nothing has changed");
        n.set(asks(5, Key([6; 32]), None));
        assert!(n.settles().is_some());
        // Another code is to be compared anew
        n.set(asks(5, Key([6; 32]), Some("7K3 M9P")));
        n.settled = Instant::now();
        n.set(asks(6, Key([6; 32]), Some("7K3 M9Q")));
        assert!(n.settles().is_some());
        assert!(n.height(&fonts) > h);
    }

    #[test]
    fn without_a_code_there_is_nothing_to_allow() {
        let fonts = Fonts::load().unwrap();
        let mut body = asks(3, Key([5; 32]), None);
        if let Body::Request { request, .. } = &mut body {
            request.outdated = true;
        }
        let mut n = Notice::new("ssh-request-3".into(), body, false);
        let h = n.height(&fonts);
        let mut pix = Pixmap::new(WIDTH as u32, h as u32).unwrap();
        n.render(&fonts, &mut pix, 1.0);
        let answers = n.regions.iter().filter_map(|(_, a)| match a {
            Action::Answer(.., a) => Some(*a),
            _ => None,
        });
        assert!(answers.eq([Answer::Block, Answer::No]));
    }

    /// What it says of a guest's device comes last, and is not cut off
    #[test]
    fn a_request_says_that_the_device_is_a_guest_s() {
        let fonts = Fonts::load().unwrap();
        let last = |renamed, guest, code: Option<&str>, outdated| {
            let body = Body::Request {
                request: SshRequest {
                    id: 1,
                    node_key: Key([5; 32]),
                    name: "a-name-as-long-as-a-name-can-be-in-this-network-63-characters-x".into(),
                    renamed,
                    guest,
                    path: Some(PathReason::PunchFailed),
                    code: code.map(str::to_string),
                    outdated,
                },
                always_own: true,
            };
            let n = Notice::new("ssh-request-1".into(), body, false);
            let said = tr("It is not one of your own devices.");
            assert_eq!(n.text().contains(said), guest);
            // All of it, wherever this system's font breaks the lines
            let whole = |t: &str| t.replace([' ', '\n'], "");
            assert_eq!(whole(&n.lines(&fonts).concat()), whole(&n.text()));
        };
        for (renamed, guest) in [(false, false), (false, true), (true, false), (true, true)] {
            last(renamed, guest, None, false);
            last(renamed, guest, Some("7K3 M9P"), false);
            last(renamed, guest, None, true);
        }
    }

    #[test]
    fn a_closed_terminal_has_nothing_to_disconnect() {
        let fonts = Fonts::load().unwrap();
        let body = |id| Body::Terminal {
            name: "laptop".into(),
            ids: vec![id],
        };
        let mut n = Notice::new("ssh-open".into(), body(7), false);
        assert!(n.settles().is_some());
        // Another one while it is there: the same button, for both
        n.settled = Instant::now();
        n.set(body(8));
        assert!(n.settles().is_none());
        let h = n.height(&fonts);
        let mut pix = Pixmap::new(WIDTH as u32, h as u32).unwrap();
        let mut find = |n: &mut Notice| {
            n.render(&fonts, &mut pix, 1.0);
            (n.regions.iter()).find_map(|(_, a)| match a {
                Action::EndTerminals(ids) => Some(ids.clone()),
                _ => None,
            })
        };
        assert_eq!(find(&mut n), Some(vec![8, 7]));
        assert!(!n.still_open(|id| id == 8));
        assert_eq!(find(&mut n), Some(vec![8]));
        assert!(n.still_open(|_| false) && !n.still_open(|_| false));
        assert!(find(&mut n).is_none() && n.expires.is_some());
    }
}
