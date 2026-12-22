//! retail's own notices, in a small window at the edge of the screen
//! instead of the system's notifications: about files (an offer to accept
//! or decline, a transfer under way, and how it ended; `files.rs` posts
//! them through the event loop) and about a device's path dropping to the
//! relay and coming back (`pathwatch.rs`). One window per notice, stacked.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use tiny_skia::{Color, Pixmap, Rect};

use crate::draw::{Canvas, Theme, contains, shade};
use crate::i18n::{tr, trf};
use crate::text::{Fonts, Weight};
use retail_client::words::bytes;

pub const WIDTH: f32 = 360.0;
const PAD: f32 = 16.0;
const LOGO: f32 = 32.0;
const TEXT_X: f32 = PAD + LOGO + 12.0;
const TEXT_PX: f32 = 13.0;
const LINE_H: f32 = 18.0;
const BUTTON_H: f32 = 32.0;
/// How long a finished transfer's notice stays
const DONE_FOR: Duration = Duration::from_secs(8);
/// How long a path notice stays
const PATH_FOR: Duration = Duration::from_secs(12);

#[derive(Clone, Debug)]
pub enum Body {
    /// Another device wants to send a file
    Offer {
        id: u64,
        from: String,
        name: String,
        size: u64,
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
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Accept(u64, String),
    Decline(u64),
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
        };
        n.set(body);
        n
    }

    pub fn set(&mut self, body: Body) {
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
            Body::Done { .. } => Some(Instant::now() + DONE_FOR),
            Body::Path { .. } => Some(Instant::now() + PATH_FOR),
            _ => None,
        };
        self.body = body;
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
            _ => "retail".into(),
        }
    }

    fn text(&self) -> String {
        match &self.body {
            Body::Offer { name, size, .. } => format!("{name} · {}", bytes(*size)),
            Body::Busy { text, .. }
            | Body::Done { text, .. }
            | Body::Path { text, .. }
            | Body::Advice { text, .. } => text.clone(),
        }
    }

    fn lines(&self, fonts: &Fonts) -> Vec<String> {
        wrap(fonts, &self.text(), WIDTH - TEXT_X - PAD - 20.0)
            .into_iter()
            .take(4)
            .collect()
    }

    fn has_buttons(&self) -> bool {
        matches!(
            self.body,
            Body::Offer { .. } | Body::Done { file: Some(_), .. }
        )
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
        (h + PAD).max(PAD * 2.0 + LOGO)
    }

    pub fn action_at(&self, x: f32, y: f32) -> Option<Action> {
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
            Body::Offer { id, name, .. } => {
                let bw = (WIDTH - TEXT_X - PAD - 8.0) / 2.0;
                let by = y + 12.0;
                let (id, name) = (*id, name.clone());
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
                    Action::Accept(id, name),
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
            Body::Done { .. } | Body::Path { .. } | Body::Advice { .. } => {}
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
        let (bg, fg) = if primary {
            (t.accent, Color::WHITE)
        } else {
            (t.surface, t.text)
        };
        let bg = if self.hovered(&r) {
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

/// `text` in lines no wider than `w` at the notice's text size
fn wrap(fonts: &Fonts, text: &str, w: f32) -> Vec<String> {
    let fits = |s: &str| fonts.measure(s, TEXT_PX, Weight::Regular) <= w;
    let mut lines = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        cur.push(ch);
        if fits(&cur) {
            continue;
        }
        let cut = cur.rfind(' ').filter(|&i| i > 0);
        let rest = match cut {
            Some(i) => {
                let rest = cur[i + 1..].to_string();
                cur.truncate(i);
                rest
            }
            None => {
                cur.pop();
                ch.to_string()
            }
        };
        lines.push(std::mem::take(&mut cur));
        cur = rest;
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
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
            },
            false,
        );
        let h = n.height(&fonts);
        let mut pix = Pixmap::new(WIDTH as u32, h as u32).unwrap();
        n.render(&fonts, &mut pix, 1.0);
        assert!(n.expires.is_none());
        let accept = n.action_at(WIDTH - PAD - 10.0, h - PAD - 10.0);
        assert_eq!(accept, Some(Action::Accept(7, "photo.jpg".into())));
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
}
