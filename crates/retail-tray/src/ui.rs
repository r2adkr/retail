//! The popup: layout, drawing and hit-testing. All coordinates here are
//! logical pixels, and `render` scales to the device.

use std::time::{Duration, Instant};

use retail_proto::Key;
use retail_proto::api::{BackendState, PeerStatus, StatusResponse};
use tiny_skia::{Color, Pixmap, Rect};

use crate::draw::{Canvas, Theme, contains, mix, shade, with_alpha};
use crate::i18n::{tr, trf};
use crate::page::{ListWheel, Turn};
use crate::text::{Fonts, Weight};
use retail_client::words::{
    Tone, ago, conflict_text, duration, error_text, exit_in_use, path_line, status_line,
};
use retail_proto::quality::{self, Grade};

pub const WIDTH: f32 = 340.0;
const PAD: f32 = 16.0;
const HEADER_H: f32 = 72.0;
const FOOTER_H: f32 = 48.0;
const CARD_H: f32 = 64.0;
/// The exit node's row under this device's card
const EXIT_H: f32 = 44.0;
/// More than these are left to the devices' own menus
const MAX_EXITS: usize = 8;
const SECTION_H: f32 = 36.0;
const ROW_H: f32 = 52.0;
const MAX_ROWS: usize = 6;
const MESSAGE_H: f32 = 132.0;
const NOTE_H: f32 = 84.0;
const MENU_ITEM_H: f32 = 34.0;
const MENU_W: f32 = 200.0;
const BANNER_H: f32 = 66.0;
const FRAME_INTERVAL: Duration = Duration::from_millis(16);
const SWITCH_DURATION: Duration = Duration::from_millis(160);
const MENU_DURATION: Duration = Duration::from_millis(140);
const MENU_TRAVEL: f32 = 6.0;
const TOAST_DURATION: Duration = Duration::from_millis(1500);
const PENDING_DURATION: Duration = Duration::from_secs(8);
/// Handshakes older than this show in a device's row (keys renew every 120 s)
const STALE_HANDSHAKE: u64 = 180;

/// Windows 11 rounds the window itself (8 px, see `round_corners`). Elsewhere
/// the window is a plain rectangle.
pub const CORNER: f32 = if cfg!(windows) { 8.0 } else { 0.0 };

fn tone_color(tone: Tone, t: &Theme) -> Color {
    match tone {
        Tone::Good => t.accent,
        Tone::Fair => t.amber,
        Tone::Off => t.gray,
        Tone::Bad => t.red,
    }
}

#[derive(Clone)]
pub enum View {
    Loading,
    /// The local API could not be reached
    Offline,
    Status(Box<StatusResponse>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Toggle,
    Copy(String),
    /// The main app
    OpenApp,
    OpenSettings,
    /// The server dashboard (hosting a network here)
    OpenServer,
    /// End the connection and make it anew
    Reconnect,
    Quit,
    /// Open (or close) the "⋯" menu of the device with this node key
    Menu(Key),
    /// Use this exit node (node key, base64), or none ("")
    SetExit(String),
    /// Open (or close) the list of exit nodes
    Exits,
    /// A click that hit nothing, which closes an open menu
    Dismiss,
    /// Open (or close) the menu behind the gear at the bottom right
    Gear,
    /// Install the new release
    Update,
    /// Start retaild with administrator permission
    StartDaemon,
    /// Turn on a device that is off (hostname)
    Wake(String),
    /// Choose a file or a folder and send it to this device
    Send(std::net::Ipv4Addr, String),
    /// Open a terminal on this device
    Terminal(Key),
}

/// The daemon going away during an update, and coming back
#[derive(Clone, Default)]
pub struct DaemonWait {
    /// The last answer had an update installing
    pub installing: bool,
    /// Since when it has been gone after that
    pub since: Option<Instant>,
    /// Since when it is being started with administrator permission
    pub starting: Option<Instant>,
}

/// An update's restart usually takes a few seconds; Task Scheduler's
/// one-minute trigger is the slowest way back
const RESTART_WAIT: Duration = Duration::from_secs(75);
const START_WAIT: Duration = Duration::from_secs(30);

impl DaemonWait {
    /// Called with every answer (or its absence)
    pub fn seen(&mut self, s: Option<&StatusResponse>) {
        match s {
            Some(s) => {
                self.installing = s.update.installing;
                self.since = None;
                self.starting = None;
            }
            None if self.installing => {
                self.since.get_or_insert_with(Instant::now);
            }
            None => {}
        }
    }

    /// Restarting after an update, within the time that may take
    pub fn restarting(&self) -> bool {
        self.since.is_some_and(|t| t.elapsed() < RESTART_WAIT)
    }

    pub fn is_starting(&self) -> bool {
        self.starting.is_some_and(|t| t.elapsed() < START_WAIT)
    }

    /// Title, explanation, and the progress shown instead of the start button
    pub fn text(&self) -> (String, String, Option<f32>) {
        if self.is_starting() {
            return (
                tr("Starting retaild…").into(),
                tr("Waiting for retaild to answer.").into(),
                Some(0.5),
            );
        }
        if let Some(t) = self.since.filter(|_| self.restarting()) {
            let s = t.elapsed().as_secs_f32();
            // Most restarts are over within ten seconds; the bar slows down
            // as it nears the end rather than stopping full
            let f = 0.6 + 0.38 * (1.0 - (-s / 12.0).exp());
            return (
                tr("Restarting retail…").into(),
                trf(
                    "The update is installed. retail starts again in a moment ({n} s).",
                    &[("n", &(s as u64))],
                ),
                Some(f),
            );
        }
        let hint = if self.since.is_some() {
            tr("retail did not start again after the update. Start it here.")
        } else if cfg!(windows) {
            tr("Start it here, or run retaild.exe as administrator.")
        } else {
            tr("Start it here, or run it with sudo retaild.")
        };
        (tr("retaild is not running").into(), hint.into(), None)
    }
}

/// A thin bar `f` (0 to 1) full
pub fn progress_bar(c: &mut Canvas, t: &Theme, x: f32, y: f32, w: f32, f: f32) {
    c.fill_rrect(x, y, w, 4.0, 2.0, t.border);
    c.fill_rrect(x, y, (w * f.clamp(0.0, 1.0)).max(4.0), 4.0, 2.0, t.accent);
}

struct MenuItem {
    label: String,
    action: Action,
    /// Has a check mark
    chosen: bool,
}

impl MenuItem {
    fn new(label: &str, action: Action) -> Self {
        MenuItem {
            label: label.into(),
            action,
            chosen: false,
        }
    }
}

fn menu_height(items: &[MenuItem]) -> f32 {
    items.len() as f32 * MENU_ITEM_H + 8.0
}

/// Whether there is an exit node to choose, or one chosen
fn has_exits(s: &StatusResponse) -> bool {
    s.prefs.exit_node.is_some() || s.peers.iter().any(|p| p.exit_node)
}

#[derive(Clone, Copy, PartialEq)]
enum PopupMenu {
    Gear,
    Exits,
    Device(Key),
}

#[derive(Clone, Copy)]
struct Motion {
    from: f32,
    to: f32,
    started: Instant,
    duration: Duration,
}

impl Motion {
    fn value(self, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.started);
        let progress = (elapsed.as_secs_f32() / self.duration.as_secs_f32()).min(1.0);
        self.to + (self.from - self.to) * (1.0 - progress).powi(3)
    }
}

pub struct Ui {
    pub view: View,
    pub dark: bool,
    pub cursor: Option<(f32, f32)>,
    /// First visible device row
    pub scroll: usize,
    wheel: ListWheel,
    pub toast: Option<(String, Instant)>,
    /// Target state of a clicked toggle, shown until the daemon confirms it
    pub pending: Option<(bool, Instant)>,
    /// Leave the area outside the rounded corners transparent (PNG previews)
    pub transparent_corners: bool,
    /// Device whose "⋯" menu is open
    pub menu: Option<Key>,
    /// The gear menu is open
    pub gear: bool,
    /// The list of exit nodes is open
    pub exits: bool,
    /// Devices that were off when the popup opened
    last: Vec<Key>,
    pub daemon: DaemonWait,
    regions: Vec<(Rect, Action)>,
    animations: bool,
    switch_motion: Option<Motion>,
    menu_motion: Option<(PopupMenu, Instant)>,
    next_frame: Option<Instant>,
}

impl Ui {
    pub fn new(dark: bool) -> Self {
        Ui {
            view: View::Loading,
            dark,
            cursor: None,
            scroll: 0,
            wheel: ListWheel::default(),
            toast: None,
            pending: None,
            transparent_corners: false,
            menu: None,
            gear: false,
            exits: false,
            last: Vec::new(),
            daemon: DaemonWait::default(),
            regions: Vec::new(),
            animations: false,
            switch_motion: None,
            menu_motion: None,
            next_frame: None,
        }
    }

    pub fn set_animations(&mut self, enabled: bool) {
        self.animations = enabled;
        self.switch_motion = None;
        self.menu_motion = None;
        self.next_frame = None;
    }

    fn status(&self) -> Option<&StatusResponse> {
        match &self.view {
            View::Status(s) => Some(s),
            _ => None,
        }
    }

    pub fn is_running(&self) -> bool {
        self.status()
            .is_some_and(|s| s.state == BackendState::Running)
    }

    fn switch_position(&mut self, enabled: bool, now: Instant) -> f32 {
        let on = self.pending.map_or_else(|| self.is_running(), |(on, _)| on);
        let to = if on { 1.0 } else { 0.0 };
        let motion = match self.switch_motion.filter(|_| self.animations && enabled) {
            Some(motion) if motion.to == to => motion,
            previous => Motion {
                from: previous.map_or(to, |motion| motion.value(now)),
                to,
                started: now,
                duration: SWITCH_DURATION,
            },
        };
        self.switch_motion = Some(motion);
        self.sample_motion(motion, now)
    }

    fn menu_offset(&mut self, now: Instant) -> f32 {
        let menu = self
            .menu
            .map(PopupMenu::Device)
            .or(self.gear.then_some(PopupMenu::Gear))
            .or(self.exits.then_some(PopupMenu::Exits));
        let Some(menu) = menu.filter(|_| self.animations) else {
            self.menu_motion = None;
            return 0.0;
        };
        let started = match self.menu_motion {
            Some((open, started)) if open == menu => started,
            _ => now,
        };
        self.menu_motion = Some((menu, started));
        self.sample_motion(
            Motion {
                from: MENU_TRAVEL,
                to: 0.0,
                started,
                duration: MENU_DURATION,
            },
            now,
        )
    }

    fn sample_motion(&mut self, motion: Motion, now: Instant) -> f32 {
        let end = motion.started + motion.duration;
        if motion.from != motion.to && now < end {
            let frame = (now + FRAME_INTERVAL).min(end);
            self.next_frame = Some(self.next_frame.map_or(frame, |next| next.min(frame)));
        }
        motion.value(now)
    }

    pub fn height(&self) -> f32 {
        let body = match self.status() {
            Some(s) if s.state == BackendState::Stopped => CARD_H + 12.0 + NOTE_H,
            Some(s) if s.state != BackendState::NeedsLogin => {
                let rows = s.peers.len().clamp(1, MAX_ROWS) as f32;
                let error = match error_text(s).or_else(|| conflict_text(s)) {
                    Some((_, Some(_))) => 60.0,
                    Some(_) => 44.0,
                    None => 0.0,
                };
                let exits = if has_exits(s) { EXIT_H } else { 0.0 };
                CARD_H + exits + 12.0 + SECTION_H + rows * ROW_H + error + 8.0
            }
            Some(_) => MESSAGE_H,
            // Room for a hint over two lines
            None => MESSAGE_H + 18.0,
        };
        HEADER_H + self.banner_h() + body + FOOTER_H
    }

    /// The new-release banner under the header
    fn banner_h(&self) -> f32 {
        if self.status().is_some_and(|s| s.update.available) {
            BANNER_H
        } else {
            0.0
        }
    }

    pub fn needs_timer(&self) -> Option<Instant> {
        let toast = self.toast.as_ref().map(|(_, at)| *at + TOAST_DURATION);
        let pending = self.pending.map(|(_, at)| at + PENDING_DURATION);
        toast
            .into_iter()
            .chain(pending)
            .chain(self.next_frame)
            .min()
    }

    pub fn action_at(&self, x: f32, y: f32) -> Option<Action> {
        // The open menu is drawn last and sits on top, so check it first
        let hit = self
            .regions
            .iter()
            .rev()
            .find(|(r, _)| contains(r, x, y))
            .map(|(_, a)| a.clone());
        match hit {
            None if self.menu.is_some() || self.gear || self.exits => Some(Action::Dismiss),
            hit => hit,
        }
    }

    /// In a list too long to show whole, the devices that are off come last.
    /// Decided as the popup opens: a row must not move away under the pointer
    /// when a device comes or goes.
    pub fn arrange(&mut self) {
        let off = match self.status() {
            Some(s) if s.peers.len() > MAX_ROWS => (s.peers.iter())
                .filter(|p| !p.online)
                .map(|p| p.node_key)
                .collect(),
            _ => Vec::new(),
        };
        self.last = off;
        self.scroll = 0;
    }

    /// Scrolls the devices; true if they moved
    pub fn scroll_by(&mut self, turn: Turn) -> bool {
        let n = self.status().map_or(0, |s| s.peers.len());
        let last = n.saturating_sub(MAX_ROWS);
        self.wheel.turn(turn, &mut self.scroll, last) == Some(true)
    }

    fn hovered(&self, r: &Rect) -> bool {
        self.cursor.is_some_and(|(x, y)| contains(r, x, y))
    }

    pub fn render(&mut self, fonts: &Fonts, pix: &mut Pixmap, scale: f32, now: Instant) {
        if self
            .toast
            .as_ref()
            .is_some_and(|(_, at)| now >= *at + TOAST_DURATION)
        {
            self.toast = None;
        }
        if self
            .pending
            .is_some_and(|(_, at)| now >= at + PENDING_DURATION)
        {
            self.pending = None;
        }
        self.next_frame = None;
        let enabled = self
            .status()
            .is_some_and(|s| s.state != BackendState::NeedsLogin && s.server.is_some());
        let switch = self.switch_position(enabled, now);
        let menu_offset = self.menu_offset(now);
        let t = Theme::new(self.dark);
        let mut c = Canvas { pix, fonts, scale };
        self.regions.clear();
        let h = self.height();
        if self.transparent_corners {
            c.pix.fill(Color::TRANSPARENT);
            c.fill_rrect(0.0, 0.0, WIDTH, h, CORNER, t.bg);
        } else {
            c.fill_rect(0.0, 0.0, WIDTH, h, t.bg);
        }
        // Hairline border, visible on both themes and on platforms without a window shadow
        c.stroke_rrect(
            0.5,
            0.5,
            WIDTH - 1.0,
            h - 1.0,
            (CORNER - 0.5).max(0.0),
            t.border,
        );

        self.header(&mut c, &t, enabled, switch);
        let mut y = HEADER_H;
        if self.banner_h() > 0.0
            && let View::Status(s) = self.view.clone()
        {
            self.banner(&mut c, &t, &s, y);
            y += BANNER_H;
        }
        match self.view.clone() {
            View::Loading => {
                self.message(&mut c, &t, y, tr("Connecting to retaild…"), "", None);
            }
            View::Offline => {
                let (title, hint, bar) = self.daemon.text();
                match bar {
                    Some(f) => {
                        let below = self.message(&mut c, &t, y, &title, &hint, None);
                        progress_bar(&mut c, &t, PAD, below + 4.0, WIDTH - 2.0 * PAD, f);
                    }
                    None => {
                        self.message(
                            &mut c,
                            &t,
                            y,
                            &title,
                            &hint,
                            Some((tr("Start retaild"), Action::StartDaemon)),
                        );
                    }
                }
            }
            View::Status(s) if s.state == BackendState::NeedsLogin => {
                self.message(
                    &mut c,
                    &t,
                    y,
                    tr("This device hasn't logged in yet"),
                    tr("Connect with an invite code to join the network."),
                    Some((tr("Log in…"), Action::OpenSettings)),
                );
            }
            View::Status(s) if s.state == BackendState::Stopped => {
                y = self.device_card(&mut c, &t, &s, y + 4.0);
                c.text(
                    tr("The connection is off"),
                    PAD,
                    y + 36.0,
                    14.0,
                    Weight::Semibold,
                    t.text,
                    None,
                );
                c.text(
                    tr("Turn on retail to connect to your other devices."),
                    PAD,
                    y + 57.0,
                    12.5,
                    Weight::Regular,
                    t.dim,
                    Some(WIDTH - 2.0 * PAD),
                );
            }
            View::Status(s) => {
                y = self.device_card(&mut c, &t, &s, y + 4.0);
                let exits = has_exits(&s);
                if exits {
                    self.exit_row(&mut c, &t, &s, y);
                    y += EXIT_H;
                }
                let menu_y = y + 4.0 - menu_offset.min(4.0);
                y = self.devices(&mut c, &t, &s, y + 8.0, menu_offset);
                let (problem, color, fill) = match error_text(&s) {
                    Some(e) => (Some(e), t.red, t.red),
                    None => (conflict_text(&s), t.text, t.amber),
                };
                if let Some((err, hint)) = &problem {
                    let h = if hint.is_some() { 52.0 } else { 36.0 };
                    c.fill_rrect(
                        PAD,
                        y + 4.0,
                        WIDTH - 2.0 * PAD,
                        h,
                        8.0,
                        with_alpha(fill, 0.12),
                    );
                    c.text(
                        err,
                        PAD + 12.0,
                        y + 26.0,
                        12.0,
                        Weight::Regular,
                        color,
                        Some(WIDTH - 2.0 * PAD - 24.0),
                    );
                    if let Some(hint) = hint {
                        c.text(
                            hint,
                            PAD + 12.0,
                            y + 43.0,
                            11.5,
                            Weight::Regular,
                            t.dim,
                            Some(WIDTH - 2.0 * PAD - 24.0),
                        );
                    }
                }
                // Last, over the devices
                if exits && self.exits {
                    self.exit_menu(&mut c, &t, &s, menu_y);
                }
            }
        }
        self.footer(&mut c, &t, h, menu_offset);
    }

    fn banner(&mut self, c: &mut Canvas, t: &Theme, s: &StatusResponse, y: f32) {
        let (x, w) = (PAD, WIDTH - 2.0 * PAD);
        c.fill_rrect(
            x,
            y + 14.0,
            w,
            40.0,
            10.0,
            with_alpha(t.accent, if self.dark { 0.22 } else { 0.1 }),
        );
        let latest = s.update.latest.clone().unwrap_or_default();
        if s.update.installing {
            let text = trf("Installing retail {version}…", &[("version", &latest)]);
            c.text(
                &text,
                x + 12.0,
                y + 39.0,
                12.5,
                Weight::Semibold,
                t.text,
                Some(w - 24.0),
            );
            return;
        }
        let label = tr("Update");
        let bw = c.measure(label, 12.5, Weight::Semibold) + 24.0;
        let text = trf("retail {version} is available", &[("version", &latest)]);
        c.text(
            &text,
            x + 12.0,
            y + 39.0,
            12.5,
            Weight::Semibold,
            t.text,
            Some(w - 36.0 - bw),
        );
        let r = Rect::from_xywh(x + w - 8.0 - bw, y + 20.0, bw, 28.0).unwrap();
        let bg = if self.hovered(&r) {
            shade(t.accent, 1.1)
        } else {
            t.accent
        };
        c.fill_rrect(r.x(), r.y(), r.width(), r.height(), 7.0, bg);
        c.text(
            label,
            r.x() + 12.0,
            r.y() + 18.5,
            12.5,
            Weight::Semibold,
            Color::WHITE,
            None,
        );
        self.regions.push((r, Action::Update));
    }

    fn header(&mut self, c: &mut Canvas, t: &Theme, enabled: bool, switch: f32) {
        let (lx, ly) = (PAD, 22.0);
        let logo = if self.is_running() { t.accent } else { t.gray };
        c.fill_rrect(lx, ly, 28.0, 28.0, 8.0, logo);
        let nodes = [
            (lx + 8.0, ly + 9.0),
            (lx + 20.0, ly + 9.0),
            (lx + 14.0, ly + 20.0),
        ];
        for (a, b) in [(0, 1), (1, 2), (2, 0)] {
            c.line(nodes[a], nodes[b], 1.6, t.knob);
        }
        for (x, y) in nodes {
            c.circle(x, y, 2.8, t.knob);
        }

        c.text(
            "retail",
            lx + 40.0,
            35.0,
            16.0,
            Weight::Semibold,
            t.text,
            None,
        );
        let (label, color) = match &self.view {
            View::Loading => (tr("Starting…"), t.gray),
            View::Offline if self.daemon.restarting() => (tr("Restarting retail…"), t.amber),
            View::Offline => (tr("retaild is not running"), t.red),
            View::Status(s) => {
                let (label, tone) = status_line(s);
                (label, tone_color(tone, t))
            }
        };
        let label = match self.pending {
            Some((true, _)) if !self.is_running() => tr("Connecting…"),
            Some((false, _)) if self.is_running() => tr("Disconnecting…"),
            _ => label,
        };
        c.circle(lx + 44.0, 50.0, 3.5, color);
        c.text(
            label,
            lx + 52.0,
            54.5,
            12.0,
            Weight::Regular,
            t.dim,
            Some(WIDTH - lx - 52.0 - 80.0),
        );

        let (tw, th) = (46.0, 26.0);
        let (tx, ty) = (WIDTH - PAD - tw, 23.0);
        let r = Rect::from_xywh(tx - 6.0, ty - 6.0, tw + 12.0, th + 12.0).unwrap();
        let track = if !enabled {
            with_alpha(t.gray, 0.5)
        } else {
            mix(t.gray, t.accent, switch)
        };
        let track = if enabled && self.hovered(&r) {
            shade(track, if self.dark { 1.12 } else { 0.92 })
        } else {
            track
        };
        c.fill_rrect(tx, ty, tw, th, th / 2.0, track);
        let kx = tx + th / 2.0 + (tw - th) * switch;
        c.circle(kx, ty + th / 2.0, th / 2.0 - 3.0, t.knob);
        if enabled {
            self.regions.push((r, Action::Toggle));
        }
        c.hline(0.0, WIDTH, HEADER_H - 0.5, t.border);
    }

    fn device_card(&mut self, c: &mut Canvas, t: &Theme, s: &StatusResponse, y: f32) -> f32 {
        let Some(me) = &s.self_node else {
            return y;
        };
        let (x, w) = (PAD, WIDTH - 2.0 * PAD);
        let r = Rect::from_xywh(x, y + 8.0, w, CARD_H - 8.0).unwrap();
        let hover = self.hovered(&r);
        c.fill_rrect(
            x,
            y + 8.0,
            w,
            CARD_H - 8.0,
            10.0,
            if hover { t.hover } else { t.surface },
        );
        c.text(
            tr("This device"),
            x + 14.0,
            y + 27.0,
            10.0,
            Weight::Semibold,
            t.dim,
            None,
        );
        c.text(
            &me.hostname,
            x + 14.0,
            y + 47.0,
            14.0,
            Weight::Semibold,
            t.text,
            Some(w - 140.0),
        );
        let ip = me.ip.to_string();
        let ipw = c.measure(&ip, 13.0, Weight::Regular);
        c.text(
            &ip,
            x + w - 14.0 - ipw,
            y + 47.0,
            13.0,
            Weight::Regular,
            t.dim,
            None,
        );
        let corner = if hover {
            Some(tr("Click to copy").to_string())
        } else {
            s.connected_secs
                .filter(|_| s.state == BackendState::Running)
                .map(|n| trf("Connected for {time}", &[("time", &duration(n))]))
        };
        if let Some(corner) = corner {
            let hw = c.measure(&corner, 10.0, Weight::Regular);
            c.text(
                &corner,
                x + w - 14.0 - hw,
                y + 27.0,
                10.0,
                Weight::Regular,
                t.dim,
                None,
            );
        }
        self.regions.push((r, Action::Copy(ip)));
        y + CARD_H
    }

    fn devices(
        &mut self,
        c: &mut Canvas,
        t: &Theme,
        s: &StatusResponse,
        y: f32,
        menu_offset: f32,
    ) -> f32 {
        let online = s.peers.iter().filter(|p| p.online).count();
        c.text(
            tr("Devices"),
            PAD,
            y + 22.0,
            10.0,
            Weight::Semibold,
            t.dim,
            None,
        );
        let count = trf(
            "{online} of {total} connected",
            &[("online", &online), ("total", &s.peers.len())],
        );
        let cw = c.measure(&count, 11.0, Weight::Regular);
        c.text(
            &count,
            WIDTH - PAD - cw,
            y + 22.0,
            11.0,
            Weight::Regular,
            t.dim,
            None,
        );
        let mut y = y + SECTION_H;

        if s.peers.is_empty() {
            c.text(
                tr("No other devices yet."),
                PAD,
                y + 30.0,
                13.0,
                Weight::Regular,
                t.dim,
                None,
            );
            return y + ROW_H;
        }
        let mut peers: Vec<&PeerStatus> = s.peers.iter().collect();
        peers.sort_by_key(|p| self.last.contains(&p.node_key));
        let visible = peers.into_iter().skip(self.scroll).take(MAX_ROWS);
        let mut menu_at = None;
        for p in visible {
            let r = Rect::from_xywh(PAD - 8.0, y, WIDTH - 2.0 * PAD + 16.0, ROW_H).unwrap();
            if self.hovered(&r) {
                c.fill_rrect(
                    PAD - 8.0,
                    y + 2.0,
                    WIDTH - 2.0 * PAD + 16.0,
                    ROW_H - 4.0,
                    8.0,
                    t.hover,
                );
            }
            let relayed = p.path.as_deref() == Some("relay");
            let (path, tone) = path_line(s, p);
            let dot = tone_color(tone, t);
            // Still looking for a way: a ring, not a dot
            if p.online && p.endpoint.is_none() && !relayed {
                c.stroke_rrect_w(PAD + 0.5, y + ROW_H / 2.0 - 4.5, 9.0, 9.0, 4.5, 1.8, dot);
            } else {
                c.circle(PAD + 5.0, y + ROW_H / 2.0, 4.5, dot);
            }
            c.text(
                &p.hostname,
                PAD + 20.0,
                y + 23.0,
                14.0,
                Weight::Regular,
                t.text,
                Some(WIDTH - 2.0 * PAD - 120.0),
            );
            // WireGuard renews its keys every 2 minutes, so a fresh handshake
            // is not news (and its age, starting over, looked like reconnects);
            // an old one means the device has gone quiet
            let detail = match p.last_handshake_secs {
                Some(secs)
                    if secs > STALE_HANDSHAKE
                        && (p.endpoint.is_some() || (relayed && s.control_connected)) =>
                {
                    format!("{path} · {}", ago(secs))
                }
                _ => path,
            };
            let in_use = s.active_exit_node() == Some(p.node_key);
            let plain = !in_use;
            let (detail, detail_color) = match (in_use, p.online && p.exit_node) {
                (true, true) => (
                    trf("{detail} · used as exit node", &[("detail", &detail)]),
                    t.accent,
                ),
                (true, false) => (
                    tr("Exit node offline · internet blocked").to_string(),
                    t.red,
                ),
                (false, _) if p.exit_node => (
                    trf("{detail} · can be an exit node", &[("detail", &detail)]),
                    t.dim,
                ),
                _ => (detail, t.dim),
            };
            // A link that would make a game stutter says so, with its numbers
            let (detail, detail_color) = match quality::of(&p.rtt_history, quality::RECENT) {
                Some(q) if q.grade != Grade::Good && plain => {
                    let ms = q.jitter_ms.unwrap_or(0).to_string();
                    let pct = format!("{:.0}", q.loss_pct);
                    (
                        format!(
                            "{detail} · {}",
                            trf(
                                "Jitter {ms} ms · loss {pct}%",
                                &[("ms", &ms), ("pct", &pct)]
                            )
                        ),
                        if q.grade == Grade::Poor {
                            t.red
                        } else {
                            t.amber
                        },
                    )
                }
                _ => (detail, detail_color),
            };
            c.text(
                &detail,
                PAD + 20.0,
                y + 40.0,
                11.5,
                Weight::Regular,
                detail_color,
                Some(WIDTH - 2.0 * PAD - 120.0),
            );
            let ip = p.ip.to_string();
            let iw = c.measure(&ip, 12.5, Weight::Regular);
            c.text(
                &ip,
                WIDTH - PAD - 30.0 - iw,
                y + 31.0,
                12.5,
                Weight::Regular,
                t.dim,
                None,
            );
            self.regions.push((r, Action::Copy(ip)));
            let open = self.menu == Some(p.node_key);
            let b = Rect::from_xywh(WIDTH - PAD - 26.0, y + 12.0, 28.0, 28.0).unwrap();
            if open || self.hovered(&b) {
                c.fill_rrect(
                    b.x(),
                    b.y(),
                    b.width(),
                    b.height(),
                    7.0,
                    if self.dark { t.border } else { t.surface },
                );
            }
            for i in 0..3 {
                c.circle(
                    b.x() + 8.0 + i as f32 * 6.0,
                    b.y() + 14.0,
                    1.6,
                    if open { t.text } else { t.dim },
                );
            }
            self.regions.push((b, Action::Menu(p.node_key)));
            if open {
                menu_at = Some((p.clone(), y + 40.0));
            }
            y += ROW_H;
        }
        if let Some((p, top)) = menu_at {
            self.device_menu(c, t, s, &p, top, menu_offset);
        }
        if s.peers.len() > MAX_ROWS {
            let track_h = MAX_ROWS as f32 * ROW_H - 8.0;
            let frac = MAX_ROWS as f32 / s.peers.len() as f32;
            let top = y - MAX_ROWS as f32 * ROW_H
                + 4.0
                + track_h * (self.scroll as f32 / s.peers.len() as f32);
            c.fill_rrect(
                WIDTH - 5.0,
                top,
                3.0,
                track_h * frac,
                1.5,
                with_alpha(t.dim, 0.5),
            );
        }
        y
    }

    /// The "⋯" menu of a device, under its button (or above it near the bottom)
    fn device_menu(
        &mut self,
        c: &mut Canvas,
        t: &Theme,
        s: &StatusResponse,
        p: &PeerStatus,
        top: f32,
        offset: f32,
    ) {
        let mut items = vec![MenuItem::new(
            tr("Copy IP address"),
            Action::Copy(p.ip.to_string()),
        )];
        if !p.dns_name.is_empty() {
            items.push(MenuItem::new(
                tr("Copy name"),
                Action::Copy(p.dns_name.clone()),
            ));
        }
        if p.online && p.takes_files() {
            items.push(MenuItem::new(
                tr("Send a file or folder…"),
                Action::Send(p.ip, p.hostname.clone()),
            ));
        }
        if p.online && p.takes_ssh {
            items.push(MenuItem::new(
                tr("Open terminal"),
                Action::Terminal(p.node_key),
            ));
        }
        if !p.online && p.can_wake {
            items.push(MenuItem::new(
                tr("Wake up"),
                Action::Wake(p.hostname.clone()),
            ));
        }
        let in_use = s.prefs.exit_node == Some(p.node_key);
        if in_use {
            items.push(MenuItem::new(
                tr("Stop using exit node"),
                Action::SetExit(String::new()),
            ));
        } else if p.exit_node && p.online {
            items.push(MenuItem::new(
                tr("Use as exit node"),
                Action::SetExit(p.node_key.to_base64()),
            ));
        }
        let h = menu_height(&items);
        let y = if top + h > self.height() - FOOTER_H {
            top - 36.0 - h + offset
        } else {
            // Only the menu padding can overlap its opener as it moves down.
            top - offset.min(4.0)
        };
        self.menu_panel(c, t, y, items, Action::Menu(p.node_key));
    }

    /// An open menu at the right edge. A click on its padding does `opener`,
    /// which closes it.
    fn menu_panel(
        &mut self,
        c: &mut Canvas,
        t: &Theme,
        y: f32,
        items: Vec<MenuItem>,
        opener: Action,
    ) {
        let (x, h) = (WIDTH - PAD - MENU_W, menu_height(&items));
        c.fill_rrect(
            x,
            y + 2.0,
            MENU_W,
            h,
            10.0,
            with_alpha(Color::BLACK, if self.dark { 0.4 } else { 0.12 }),
        );
        c.fill_rrect(x, y, MENU_W, h, 10.0, t.bg);
        c.stroke_rrect(x + 0.5, y + 0.5, MENU_W - 1.0, h - 1.0, 10.0, t.border);
        self.regions
            .push((Rect::from_xywh(x, y, MENU_W, h).unwrap(), opener));
        let mut iy = y + 4.0;
        for item in items {
            let r = Rect::from_xywh(x + 4.0, iy, MENU_W - 8.0, MENU_ITEM_H).unwrap();
            if self.hovered(&r) {
                c.fill_rrect(r.x(), r.y(), r.width(), r.height(), 7.0, t.hover);
            }
            let color = if item.action == Action::Quit {
                t.red
            } else {
                t.text
            };
            c.text(
                &item.label,
                x + 14.0,
                iy + 22.0,
                13.0,
                Weight::Regular,
                color,
                Some(MENU_W - 28.0 - if item.chosen { 20.0 } else { 0.0 }),
            );
            if item.chosen {
                let (cx, cy) = (x + MENU_W - 24.0, iy + 17.0);
                c.line((cx - 5.0, cy), (cx - 1.5, cy + 3.5), 1.6, t.accent);
                c.line((cx - 1.5, cy + 3.5), (cx + 5.0, cy - 4.0), 1.6, t.accent);
            }
            self.regions.push((r, item.action));
            iy += MENU_ITEM_H;
        }
    }

    /// Which exit node the internet goes through, with the others a click away
    fn exit_row(&mut self, c: &mut Canvas, t: &Theme, s: &StatusResponse, y: f32) {
        let (x, w) = (PAD, WIDTH - 2.0 * PAD);
        let r = Rect::from_xywh(x, y + 8.0, w, EXIT_H - 8.0).unwrap();
        let lit = self.exits || self.hovered(&r);
        let fill = if lit { t.hover } else { t.surface };
        c.fill_rrect(x, y + 8.0, w, EXIT_H - 8.0, 10.0, fill);
        let label = tr("Exit node");
        c.text(
            label,
            x + 14.0,
            y + 30.5,
            12.5,
            Weight::Regular,
            t.dim,
            None,
        );
        let (value, color) = match exit_in_use(s) {
            // Chosen, but the internet does not go through it: the line at
            // the top says so
            None if s.prefs.exit_node.is_some() => {
                let chosen = (s.peers.iter()).find(|p| s.prefs.exit_node == Some(p.node_key));
                let name = chosen.map_or(tr("Offline").to_string(), |p| p.hostname.clone());
                (name, t.red)
            }
            None => (tr("Not used").to_string(), t.text),
            Some((name, false)) => (name, t.accent),
            Some((name, true)) if name.is_empty() => (tr("Offline").to_string(), t.red),
            Some((name, true)) => (format!("{name} · {}", tr("Offline")), t.red),
        };
        let room = w - 60.0 - c.measure(label, 12.5, Weight::Regular);
        let vw = c.measure(&value, 12.5, Weight::Semibold).min(room);
        c.text(
            &value,
            x + w - 32.0 - vw,
            y + 30.5,
            12.5,
            Weight::Semibold,
            color,
            Some(room),
        );
        let (cx, cy) = (x + w - 18.0, y + 26.0);
        c.line((cx - 4.0, cy - 2.0), (cx, cy + 2.0), 1.5, t.dim);
        c.line((cx, cy + 2.0), (cx + 4.0, cy - 2.0), 1.5, t.dim);
        self.regions.push((r, Action::Exits));
    }

    fn exit_menu(&mut self, c: &mut Canvas, t: &Theme, s: &StatusResponse, y: f32) {
        let used = s.prefs.exit_node;
        let mut items = vec![MenuItem {
            label: tr("Not used").into(),
            action: Action::SetExit(String::new()),
            chosen: used.is_none(),
        }];
        let offered = |p: &&PeerStatus| p.exit_node && p.online || used == Some(p.node_key);
        items.extend(
            (s.peers.iter().filter(offered))
                .take(MAX_EXITS)
                .map(|p| MenuItem {
                    label: p.hostname.clone(),
                    action: Action::SetExit(p.node_key.to_base64()),
                    chosen: used == Some(p.node_key),
                }),
        );
        self.menu_panel(c, t, y, items, Action::Exits);
    }

    #[allow(clippy::too_many_arguments)]
    /// A title, a wrapped explanation and maybe a button; returns where the
    /// space under the explanation starts
    fn message(
        &mut self,
        c: &mut Canvas,
        t: &Theme,
        y: f32,
        title: &str,
        body: &str,
        button: Option<(&str, Action)>,
    ) -> f32 {
        c.text(
            title,
            PAD,
            y + 34.0,
            15.0,
            Weight::Semibold,
            t.text,
            Some(WIDTH - 2.0 * PAD),
        );
        let below =
            crate::dashboard::paragraph(c, body, PAD, y + 56.0, WIDTH - 2.0 * PAD, 12.5, t.dim)
                + 20.0;
        if let Some((label, action)) = button {
            let y = below - 76.0;
            let bw = (c.measure(label, 13.0, Weight::Semibold) + 32.0).max(112.0);
            let bh = 34.0;
            let r = Rect::from_xywh(PAD, y + 76.0, bw, bh).unwrap();
            let bg = if self.hovered(&r) {
                shade(t.accent, 1.1)
            } else {
                t.accent
            };
            c.fill_rrect(PAD, y + 76.0, bw, bh, 8.0, bg);
            let lw = c.measure(label, 13.0, Weight::Semibold);
            c.text(
                label,
                PAD + (bw - lw) / 2.0,
                y + 76.0 + bh / 2.0 + 4.5,
                13.0,
                Weight::Semibold,
                Color::WHITE,
                None,
            );
            self.regions.push((r, action));
        }
        below
    }

    fn footer(&mut self, c: &mut Canvas, t: &Theme, h: f32, menu_offset: f32) {
        let y = h - FOOTER_H;
        c.hline(0.0, WIDTH, y + 0.5, t.border);
        let left = match (&self.toast, self.status().and_then(|s| s.server.as_deref())) {
            (Some((msg, _)), _) => msg.clone(),
            (None, Some(server)) => server.split("://").nth(1).unwrap_or(server).to_string(),
            (None, None) => String::new(),
        };
        let color = if self.toast.is_some() {
            t.accent
        } else {
            t.dim
        };
        c.text(
            &left,
            PAD,
            y + 29.0,
            12.0,
            Weight::Regular,
            color,
            Some(WIDTH - 2.0 * PAD - 48.0),
        );

        let b = Rect::from_xywh(WIDTH - PAD - 30.0, y + 9.0, 30.0, 30.0).unwrap();
        if self.gear || self.hovered(&b) {
            c.fill_rrect(
                b.x(),
                b.y(),
                b.width(),
                b.height(),
                8.0,
                if self.dark { t.border } else { t.surface },
            );
        }
        c.gear(
            b.x() + 15.0,
            b.y() + 15.0,
            8.5,
            if self.gear { t.text } else { t.dim },
        );
        self.regions.push((b, Action::Gear));
        if self.gear {
            self.gear_menu(c, t, y + menu_offset);
        }
    }

    /// Opens upwards from the gear
    fn gear_menu(&mut self, c: &mut Canvas, t: &Theme, footer_y: f32) {
        let mut items = Vec::new();
        // 32-bit ARM has no main app
        if !cfg!(target_arch = "arm") {
            items.push(MenuItem::new(tr("Open retail"), Action::OpenApp));
        }
        items.push(MenuItem::new(tr("Manage server"), Action::OpenServer));
        items.push(MenuItem::new(tr("Settings"), Action::OpenSettings));
        if self.is_running() {
            items.push(MenuItem::new(tr("Reconnect"), Action::Reconnect));
        }
        items.push(MenuItem::new(tr("Quit"), Action::Quit));
        let y = footer_y - menu_height(&items) + 4.0;
        self.menu_panel(c, t, y, items, Action::Gear);
    }
}
