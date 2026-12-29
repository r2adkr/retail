use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use retail_proto::api::{
    BackendState, PeerStatus, PortState, SavedServer, SshStatus, SshUnavailable, StatusResponse,
};
use tiny_skia::{Color, Pixmap, Rect};

use crate::config::ThemePref;
use crate::draw::{Canvas, Theme, contains, shade, with_alpha};
use crate::i18n::{LangPref, tr, trf};
use crate::input::TextInput;
use crate::page::{ListWheel, Page, Turn};
use crate::text::{Fonts, Weight};
use crate::ui::View;
use retail_client::words::{self, bytes, date, duration, path_reason, server_label};

pub const WIDTH: f32 = 440.0;
const PAD: f32 = 24.0;
const FIELD_H: f32 = 36.0;
const BUTTON_H: f32 = 34.0;
/// The line under the first field
const HINT_H: f32 = 18.0;

pub const SERVER: usize = 0;
pub const AUTH_KEY: usize = 1;
pub const DEVICE: usize = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Tab {
    #[default]
    General,
    /// Usage and how each device is reached
    Info,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SettingsAction {
    /// Shows or hides the full error under the message
    FoldError,
    CopyError,
    Tab(Tab),
    Focus(usize),
    Connect,
    /// Shows the saved servers
    StartChange,
    /// Leaves the server list or the form
    Cancel,
    /// Shows the form for joining another server
    AddServer,
    SwitchServer(String),
    /// Opens or closes the ⋯ menu of the n-th saved server
    ServerMenu(usize),
    ForgetServer(String),
    Logout,
    Theme(ThemePref),
    Lang(LangPref),
    /// Opens or closes the language list
    LangMenu,
    AdvertiseExit(bool),
    OpenRouterPort(bool),
    RelayForOthers(bool),
    SteadyWifi(bool),
    TakeOwnFiles(bool),
    /// Let other devices ask for a terminal here
    Ssh(bool),
    /// Let one's own in unasked
    SshAlwaysOwn(bool),
    /// Mbit/s, 0 for none
    UploadLimit(u32),
    CheckUpdate,
    InstallUpdate,
    AutoUpdate(bool),
    /// Starts retaild with administrator permission
    StartDaemon,
}

/// What clicking the upload limit steps through, in Mbit/s (0: none)
const UPLOAD_STEPS: [u32; 9] = [0, 5, 10, 20, 50, 100, 200, 500, 1000];
/// The About card: version, then the update row and the automatic-update toggle
const ABOUT_H: f32 = 60.0 + 64.0 + 60.0;
const ROW_H: f32 = 50.0;
/// What a row with a switch has beside its text
const SWITCH_W: f32 = 100.0;
/// Saved servers shown at once; more scroll
const MAX_ROWS: usize = 4;
/// The usage card: totals, time connected, this connection, memory
const USAGE_H: f32 = 212.0;
/// The line under the usage card
const USAGE_HINT_H: f32 = 26.0;
const PEER_ROW_H: f32 = 50.0;
/// Devices shown at once on the Info tab; more scroll
const MAX_PEERS: usize = 6;

#[derive(Clone, Copy, PartialEq)]
enum Style {
    Primary,
    Secondary,
    Danger,
}

/// The lists that scroll
#[derive(PartialEq)]
enum List {
    Servers,
    Peers,
}

pub struct Settings {
    pub tab: Tab,
    /// The first device shown on the Info tab, when there are more than fit
    pub peer_scroll: usize,
    pub view: View,
    pub dark: bool,
    pub theme: ThemePref,
    pub lang: LangPref,
    /// `Config::own_files_from`
    pub own_files_from: BTreeSet<String>,
    /// The language list is showing
    pub lang_open: bool,
    pub cursor: Option<(f32, f32)>,
    pub inputs: [TextInput; 3],
    pub focus: Option<usize>,
    /// Showing the saved servers while logged in ("Change server")
    pub changing: bool,
    /// Showing the form for joining another server
    pub adding: bool,
    /// The saved server whose ⋯ menu is open
    pub server_menu: Option<usize>,
    /// The first saved server shown, when there are more than fit
    pub server_scroll: usize,
    /// A login or logout is in flight
    pub busy: Option<Instant>,
    /// "Check now" is waiting for the release list
    pub checking: Option<Instant>,
    /// Result line under the server card: (text, is_error)
    pub message: Option<(String, bool)>,
    /// Why a switch about terminals did not work, told under it, and how the
    /// switches stood when that was first shown
    ssh_error: Option<(String, Option<(bool, bool)>)>,
    /// The two above in lines that fit (see `lay_out`), and whether a line
    /// is the first of what is told
    message_lines: Vec<(bool, String)>,
    /// A message, and the full error it stands for
    detail: Option<(String, String)>,
    pub error_open: bool,
    pub error_copied: bool,
    error_lines: Vec<(bool, String)>,
    ssh_lines: Vec<(bool, String)>,
    /// First click on "Log out" arms it, and a second click within 4 s confirms
    pub confirm_logout: Option<Instant>,
    /// Whether the daemon is coming back from an update, or being started
    pub daemon: crate::ui::DaemonWait,
    pub page: Page,
    wheel: ListWheel,
    regions: Vec<(Rect, SettingsAction)>,
}

impl Settings {
    pub fn new(dark: bool, theme: ThemePref, lang: LangPref) -> Self {
        Settings {
            tab: Tab::General,
            peer_scroll: 0,
            view: View::Loading,
            dark,
            theme,
            lang,
            own_files_from: BTreeSet::new(),
            lang_open: false,
            cursor: None,
            inputs: [
                TextInput::new("retail1.…", false),
                TextInput::new("rtl-auth-…", true),
                TextInput::new("This computer's name", false),
            ],
            focus: None,
            changing: false,
            adding: false,
            server_menu: None,
            server_scroll: 0,
            busy: None,
            checking: None,
            message: None,
            ssh_error: None,
            message_lines: Vec::new(),
            detail: None,
            error_open: false,
            error_copied: false,
            error_lines: Vec::new(),
            ssh_lines: Vec::new(),
            confirm_logout: None,
            daemon: Default::default(),
            page: Page::new(),
            wheel: ListWheel::default(),
            regions: Vec::new(),
        }
    }

    fn status(&self) -> Option<&StatusResponse> {
        match &self.view {
            View::Status(s) => Some(s),
            _ => None,
        }
    }

    pub fn logged_in(&self) -> bool {
        self.status()
            .is_some_and(|s| s.state != BackendState::NeedsLogin)
    }

    /// Servers joined before, the current one included
    pub fn servers(&self) -> &[SavedServer] {
        self.status().map_or(&[], |s| &s.servers)
    }

    /// Says why something failed
    pub fn failed(&mut self, e: retail_client::local::Failure) {
        self.detail = e.detail.map(|d| (e.text.clone(), d));
        (self.error_open, self.error_copied) = (false, false);
        self.message = Some((e.text, true));
    }

    /// The full error behind the message shown, if there is more to it
    pub fn full_error(&self) -> Option<&str> {
        let (of, detail) = self.detail.as_ref()?;
        (self.message.as_ref()?.0 == *of).then_some(detail)
    }

    pub fn show_form(&self) -> bool {
        matches!(self.view, View::Status(_))
            && (self.adding || (!self.logged_in() && self.servers().is_empty()))
    }

    /// The pointer is at `at` on the page, or not in the window
    pub fn point(&mut self, at: Option<(f32, f32)>) {
        let before = self.list();
        self.cursor = at;
        if self.list() != before {
            self.wheel.reset();
        }
    }

    /// The list under the pointer
    fn list(&self) -> Option<List> {
        match self.cursor? {
            (x, y) if self.over_server_list(x, y) => Some(List::Servers),
            (x, y) if self.over_peer_list(x, y) => Some(List::Peers),
            _ => None,
        }
    }

    /// Scrolls the list under the pointer, or else the page, when the window
    /// is shorter than it; true if anything moved
    pub fn scroll(&mut self, turn: Turn) -> bool {
        let (servers, peers) = (self.servers().len(), self.peers().len());
        let moved = match self.list() {
            Some(List::Servers) => {
                let last = servers.saturating_sub(MAX_ROWS);
                let moved = self.wheel.turn(turn, &mut self.server_scroll, last);
                if moved == Some(true) {
                    self.server_menu = None;
                }
                moved
            }
            Some(List::Peers) => {
                let last = peers.saturating_sub(MAX_PEERS);
                self.wheel.turn(turn, &mut self.peer_scroll, last)
            }
            None => None,
        };
        let height = self.height();
        moved.unwrap_or_else(|| self.page.scroll_by(turn.px, height, &mut self.cursor))
    }

    /// Whether (x, y) is over the saved servers
    fn over_server_list(&self, x: f32, y: f32) -> bool {
        let top = 76.0 + 14.0 + 8.0;
        let bottom = top + self.servers().len().min(MAX_ROWS) as f32 * ROW_H;
        self.tab == Tab::General
            && self.show_list()
            && (PAD..=WIDTH - PAD).contains(&x)
            && (top..=bottom).contains(&y)
    }

    /// The other devices, while connected
    fn peers(&self) -> &[PeerStatus] {
        self.status()
            .filter(|s| s.state == BackendState::Running)
            .map_or(&[], |s| &s.peers)
    }

    /// The Info tab has data once connected
    fn connected(&self) -> bool {
        self.status()
            .is_some_and(|s| s.state == BackendState::Running)
    }

    /// The top of the device list on the Info tab
    fn peers_top(&self) -> f32 {
        76.0 + 14.0 + USAGE_H + USAGE_HINT_H + 40.0 + 14.0
    }

    fn over_peer_list(&self, x: f32, y: f32) -> bool {
        let top = self.peers_top();
        let bottom = top + 8.0 + self.peers().len().min(MAX_PEERS) as f32 * PEER_ROW_H;
        self.tab == Tab::Info && (PAD..=WIDTH - PAD).contains(&x) && (top..=bottom).contains(&y)
    }

    /// The saved servers, to switch between
    pub fn show_list(&self) -> bool {
        matches!(self.view, View::Status(_))
            && !self.show_form()
            && (self.changing || !self.logged_in())
    }

    pub fn is_busy(&self) -> bool {
        self.busy
            .is_some_and(|t| t.elapsed() < Duration::from_secs(45))
    }

    pub fn is_checking(&self) -> bool {
        self.checking
            .is_some_and(|t| t.elapsed() < Duration::from_secs(45))
    }

    /// A server address instead of an invite code also needs its auth key
    fn with_auth_key(&self) -> bool {
        let first = self.inputs[SERVER].trimmed();
        first.starts_with("https://") || first.starts_with("http://")
    }

    /// The form's fields in order, the auth key only when it is needed
    pub fn form_fields(&self) -> &'static [usize] {
        if self.with_auth_key() {
            &[SERVER, AUTH_KEY, DEVICE]
        } else {
            &[SERVER, DEVICE]
        }
    }

    pub fn logout_armed(&self) -> bool {
        self.confirm_logout
            .is_some_and(|t| t.elapsed() < Duration::from_secs(4))
    }

    /// Pre-fills the device name from the current registration
    pub fn prefill(&mut self) {
        if self.inputs[DEVICE].value.is_empty()
            && let Some(me) = self.status().and_then(|s| s.self_node.clone())
        {
            self.inputs[DEVICE].set(&me.hostname);
        }
    }

    /// The about card has the update rows only while retaild answers
    fn about_h(&self) -> f32 {
        if matches!(self.view, View::Status(_)) {
            ABOUT_H
        } else {
            60.0
        }
    }

    fn card_h(&self) -> f32 {
        match &self.view {
            View::Status(_) if self.show_form() => {
                16.0 + self.form_fields().len() as f32 * (20.0 + FIELD_H + 14.0)
                    + HINT_H
                    + BUTTON_H
                    + 18.0
            }
            View::Status(_) if self.show_list() => {
                8.0 + self.servers().len().min(MAX_ROWS) as f32 * ROW_H + 14.0 + BUTTON_H + 18.0
            }
            View::Status(_) => 16.0 + 2.0 * 50.0 + BUTTON_H + 26.0,
            // Room for the start button, or for the progress bar
            View::Offline if self.daemon.text().2.is_some() => 92.0 + 16.0,
            View::Offline => 92.0 + 48.0,
            _ => 92.0,
        }
    }

    /// The "this device" section (exit-node offer) shows once logged in
    fn show_network(&self) -> bool {
        self.logged_in() && !self.show_form() && !self.show_list()
    }

    /// The server this device is registered with
    pub fn server(&self) -> Option<String> {
        self.status().and_then(|s| s.server.clone())
    }

    /// Whether there may be other devices of the same person: not on a
    /// guest's, where a setting about them would do nothing
    fn has_own(&self) -> bool {
        let me = self.status().and_then(|s| s.self_node.as_ref());
        me.is_none_or(|me| me.own != Some(false)) && self.server().is_some()
    }

    /// Terminals on this device, where they can be opened at all
    fn ssh(&self) -> Option<&SshStatus> {
        let ssh = self.status()?.ssh.as_ref()?;
        (ssh.unavailable != Some(SshUnavailable::System)).then_some(ssh)
    }

    pub fn ssh_failed(&mut self, why: Option<String>) {
        self.ssh_error = why.map(|why| (why, None));
    }

    /// With a new status: an error is about switches that have been changed
    /// since, elsewhere say, no longer
    pub fn ssh_error_seen(&mut self) {
        let now = self.ssh().map(|s| (s.on, s.always_own));
        if let Some((_, at)) = &mut self.ssh_error {
            match *at {
                None => *at = now,
                then if then != now => self.ssh_error = None,
                _ => {}
            }
        }
    }

    /// Whether to show the switch for one's own devices, under that for all
    fn has_ssh_own(&self) -> bool {
        self.has_own() && self.ssh().is_some_and(|s| s.on)
    }

    /// The "this device" card
    fn network_h(&self) -> f32 {
        let rows = [self.has_own(), self.ssh().is_some(), self.has_ssh_own()];
        let ssh_error = match self.ssh_lines.len() {
            _ if self.ssh().is_none() => 0.0,
            0 => 0.0,
            n => 10.0 + n as f32 * 16.0,
        };
        332.0 + 64.0 * rows.into_iter().filter(|r| *r).count() as f32 + ssh_error
    }

    /// Breaks what it has to tell into lines, which its height depends on
    pub fn lay_out(&mut self, fonts: &Fonts) {
        let lines = |text: &str, px: f32, w: f32| -> Vec<(bool, String)> {
            (text.lines().enumerate())
                .flat_map(|(i, line)| {
                    let parts = crate::text::wrap(fonts, line, px, w);
                    parts.into_iter().map(move |p| (i == 0, p))
                })
                .collect()
        };
        let w = WIDTH - 2.0 * PAD;
        let message = self.message.as_ref().map_or("", |(m, _)| m);
        self.message_lines = lines(message, 12.5, w - 8.0);
        let full = self.full_error().filter(|_| self.error_open);
        self.error_lines = lines(full.unwrap_or_default(), 11.0, w - 8.0);
        let ssh = self.ssh_error.as_ref().map_or("", |(why, _)| why);
        self.ssh_lines = lines(ssh, 12.0, w - 32.0);
    }

    pub fn view_height(&self) -> f32 {
        self.page.view_height(self.height())
    }

    /// Draws the page scrolled into `pix` (the window's content)
    pub fn render_view(&mut self, fonts: &Fonts, pix: &mut Pixmap, scale: f32) {
        let height = self.height();
        self.page.scroll_by(0.0, height, &mut self.cursor);
        let Some(mut page) = self.page.whole(pix, height, scale) else {
            return self.render(fonts, pix, scale);
        };
        self.render(fonts, &mut page, scale);
        let mut c = Canvas { pix, fonts, scale };
        self.page
            .show(&page, height, &mut c, &Theme::new(self.dark));
    }

    pub fn height(&self) -> f32 {
        if self.tab == Tab::Info {
            if !self.connected() {
                return 76.0 + 14.0 + 60.0 + 24.0;
            }
            let rows = self.peers().len().min(MAX_PEERS);
            let list = if rows == 0 {
                60.0
            } else {
                16.0 + rows as f32 * PEER_ROW_H
            };
            return self.peers_top() + list + 24.0;
        }
        // Mirrors `render`: title, then the sections (label 14 + content),
        // 40 between sections, 24 bottom padding
        let message = match self.message_lines.len() {
            0 => 0.0,
            n => 30.0 + 18.0 * (n - 1) as f32,
        };
        let message = match self.full_error() {
            Some(_) => message + 28.0 + 16.0 * self.error_lines.len() as f32,
            None => message,
        };
        let network = if self.show_network() {
            40.0 + 14.0 + self.network_h()
        } else {
            0.0
        };
        76.0 + (14.0 + self.card_h() + message)
            + network
            + 40.0
            + (14.0 + 44.0)
            + 40.0
            + (14.0 + 44.0)
            + 40.0
            + (14.0 + self.about_h())
            + 24.0
    }

    pub fn action_at(&self, x: f32, y: f32) -> Option<SettingsAction> {
        // Last drawn is on top (the open language list)
        self.regions
            .iter()
            .rev()
            .find(|(r, _)| contains(r, x, y))
            .map(|(_, a)| a.clone())
    }

    fn hovered(&self, r: &Rect) -> bool {
        self.cursor.is_some_and(|(x, y)| contains(r, x, y))
    }

    pub fn render(&mut self, fonts: &Fonts, pix: &mut Pixmap, scale: f32) {
        let t = Theme::new(self.dark);
        let mut c = Canvas { pix, fonts, scale };
        self.regions.clear();
        self.lay_out(fonts);
        let h = self.height();
        c.fill_rect(0.0, 0.0, WIDTH, h, t.bg);

        c.text(
            tr("Settings"),
            PAD,
            44.0,
            20.0,
            Weight::Semibold,
            t.text,
            None,
        );
        self.tabs(&mut c, &t);
        if self.tab == Tab::Info {
            self.info(&mut c, &t);
            return;
        }
        let mut y = 76.0;

        section(&mut c, &t, tr("Connection"), y);
        y += 14.0;
        let card_h = self.card_h();
        c.fill_rrect(PAD, y, WIDTH - 2.0 * PAD, card_h, 12.0, t.surface);
        let inner_x = PAD + 16.0;
        let inner_w = WIDTH - 2.0 * PAD - 32.0;
        match self.view.clone() {
            View::Loading => {
                c.text(
                    tr("Connecting to retaild…"),
                    inner_x,
                    y + 36.0,
                    13.5,
                    Weight::Regular,
                    t.dim,
                    None,
                );
            }
            View::Offline => {
                let (title, hint, bar) = self.daemon.text();
                c.text(
                    &title,
                    inner_x,
                    y + 36.0,
                    14.0,
                    Weight::Semibold,
                    t.text,
                    None,
                );
                c.text(
                    &hint,
                    inner_x,
                    y + 60.0,
                    12.5,
                    Weight::Regular,
                    t.dim,
                    Some(inner_w),
                );
                match bar {
                    Some(f) => crate::ui::progress_bar(&mut c, &t, inner_x, y + 84.0, inner_w, f),
                    None => {
                        let label = tr("Start retaild");
                        let bw = c.measure(label, 13.0, Weight::Semibold) + 28.0;
                        let busy = self.daemon.is_starting();
                        self.button(
                            &mut c,
                            &t,
                            label,
                            inner_x,
                            y + 80.0,
                            bw,
                            Style::Primary,
                            !busy,
                            SettingsAction::StartDaemon,
                        );
                    }
                }
            }
            View::Status(_) if self.show_form() => {
                self.form(&mut c, &t, inner_x, y + 16.0, inner_w)
            }
            View::Status(_) if self.show_list() => self.server_list(&mut c, &t, y),
            View::Status(s) => self.account(&mut c, &t, &s, inner_x, y + 16.0, inner_w),
        }
        y += card_h;
        if let Some((_, error)) = &self.message {
            let color = if *error { t.red } else { t.accent };
            // After the first come hints
            for (i, (first, line)) in self.message_lines.iter().enumerate() {
                let color = if *first { color } else { t.dim };
                let y0 = y + if i == 0 { 22.0 } else { 10.0 };
                c.text(line, PAD + 4.0, y0, 12.5, Weight::Regular, color, None);
                y += if i == 0 { 30.0 } else { 18.0 };
            }
            if self.full_error().is_some() {
                let mut x = PAD + 4.0;
                let fold = if self.error_open {
                    tr("Hide full error")
                } else {
                    tr("Show full error")
                };
                let copy = if self.error_copied {
                    tr("Copied")
                } else {
                    tr("Copy")
                };
                let links = [
                    (fold, SettingsAction::FoldError),
                    (copy, SettingsAction::CopyError),
                ];
                for (label, action) in links {
                    let lw = c.measure(label, 12.5, Weight::Semibold);
                    c.text(label, x, y + 14.0, 12.5, Weight::Semibold, t.accent, None);
                    let r = Rect::from_xywh(x - 4.0, y - 2.0, lw + 8.0, 24.0).unwrap();
                    self.regions.push((r, action));
                    x += lw + 18.0;
                }
                y += 28.0;
                for (_, line) in &self.error_lines {
                    let x = PAD + 4.0;
                    c.text(line, x, y + 10.0, 11.0, Weight::Regular, t.dim, None);
                    y += 16.0;
                }
            }
        }

        if self.show_network()
            && let View::Status(s) = self.view.clone()
        {
            y += 40.0;
            section(&mut c, &t, tr("This device"), y);
            y += 14.0;
            self.network(&mut c, &t, &s, y);
            y += self.network_h();
        }

        y += 40.0;
        section(&mut c, &t, tr("Appearance"), y);
        y += 14.0;
        let themes = [ThemePref::System, ThemePref::Light, ThemePref::Dark]
            .map(|p| (p == self.theme, theme_label(p), SettingsAction::Theme(p)));
        self.segmented(&mut c, &t, y, &themes);
        y += 44.0;

        y += 40.0;
        section(&mut c, &t, tr("Language"), y);
        y += 14.0;
        let lang_y = y;
        self.dropdown(&mut c, &t, y);
        y += 44.0;

        y += 40.0;
        section(&mut c, &t, tr("About"), y);
        y += 14.0;
        c.fill_rrect(PAD, y, WIDTH - 2.0 * PAD, self.about_h(), 12.0, t.surface);
        c.text(
            &format!("retail {}", env!("CARGO_PKG_VERSION")),
            inner_x,
            y + 26.0,
            13.5,
            Weight::Semibold,
            t.text,
            None,
        );
        let daemon = match &self.view {
            View::Status(s) => match s.state {
                BackendState::Running => tr("retaild running · connected"),
                BackendState::Stopped => tr("retaild running · disconnected"),
                BackendState::NeedsLogin => tr("retaild running · login needed"),
            },
            View::Offline if self.daemon.restarting() => tr("Restarting retail…"),
            View::Offline => tr("retaild is not running"),
            View::Loading => tr("Checking retaild…"),
        };
        c.text(
            daemon,
            inner_x,
            y + 45.0,
            12.0,
            Weight::Regular,
            t.dim,
            Some(inner_w),
        );
        if let View::Status(s) = self.view.clone() {
            self.updates(&mut c, &t, &s, y + 60.0);
        }

        if self.lang_open {
            self.lang_list(&mut c, &t, lang_y);
        }
        if let Some(i) = self.server_menu
            && self.show_list()
        {
            self.server_popover(&mut c, &t, i);
        }
    }

    /// General | Info, at the right of the title
    fn tabs(&mut self, c: &mut Canvas, t: &Theme) {
        let tabs = [(Tab::General, tr("General")), (Tab::Info, tr("Info"))];
        let seg = tabs
            .iter()
            .map(|(_, l)| c.measure(l, 12.5, Weight::Semibold))
            .fold(0.0, f32::max)
            + 28.0;
        // Beside the title, clear of the window buttons at the top right
        let (h, y) = (32.0, 22.0);
        let x = PAD + c.measure(tr("Settings"), 20.0, Weight::Semibold) + 16.0;
        c.fill_rrect(x, y, seg * tabs.len() as f32 + 8.0, h, 9.0, t.surface);
        for (i, (tab, label)) in tabs.into_iter().enumerate() {
            let sx = x + 4.0 + i as f32 * seg;
            let r = Rect::from_xywh(sx, y + 4.0, seg, h - 8.0).unwrap();
            let selected = tab == self.tab;
            if selected {
                c.fill_rrect(
                    sx,
                    y + 4.0,
                    seg,
                    h - 8.0,
                    6.0,
                    if self.dark { t.hover } else { t.bg },
                );
            } else if self.hovered(&r) {
                c.fill_rrect(sx, y + 4.0, seg, h - 8.0, 6.0, with_alpha(t.hover, 0.6));
            }
            let weight = if selected {
                Weight::Semibold
            } else {
                Weight::Regular
            };
            let lw = c.measure(label, 12.5, weight);
            c.text(
                label,
                sx + (seg - lw) / 2.0,
                y + 20.5,
                12.5,
                weight,
                if selected { t.text } else { t.dim },
                None,
            );
            self.regions.push((r, SettingsAction::Tab(tab)));
        }
    }

    /// Traffic and memory, then each device's path and why
    fn info(&mut self, c: &mut Canvas, t: &Theme) {
        let (x, w) = (PAD, WIDTH - 2.0 * PAD);
        let (ix, iw) = (x + 16.0, w - 32.0);
        let mut y = 76.0;
        section(c, t, tr("Usage"), y);
        y += 14.0;
        let Some(s) = self.status().filter(|_| self.connected()).cloned() else {
            c.fill_rrect(x, y, w, 60.0, 12.0, t.surface);
            c.text(
                tr("Connect to see usage and paths."),
                ix,
                y + 35.0,
                13.0,
                Weight::Regular,
                t.dim,
                Some(iw),
            );
            return;
        };
        c.fill_rrect(x, y, w, USAGE_H, 12.0, t.surface);
        let tx: u64 = s.peers.iter().map(|p| p.tx_bytes).sum();
        let rx: u64 = s.peers.iter().map(|p| p.rx_bytes).sum();
        let col = iw / 2.0;
        // An older retaild counts only this connection
        let total = s.usage_total;
        label_value(
            c,
            t,
            tr("Total sent"),
            &bytes(total.map_or(tx, |u| u.tx_bytes)),
            ix,
            y + 8.0,
            col - 8.0,
        );
        label_value(
            c,
            t,
            tr("Total received"),
            &bytes(total.map_or(rx, |u| u.rx_bytes)),
            ix + col,
            y + 8.0,
            col,
        );
        let time = |secs: Option<u64>| secs.map_or_else(|| "—".to_string(), duration);
        label_value(
            c,
            t,
            tr("Total connected"),
            &time(total.map(|u| u.connected_secs)),
            ix,
            y + 58.0,
            col - 8.0,
        );
        label_value(
            c,
            t,
            tr("Connected this time"),
            &time(s.connected_secs),
            ix + col,
            y + 58.0,
            col,
        );
        let now = format!("↑ {}  ↓ {}", bytes(tx), bytes(rx));
        label_value(c, t, tr("This connection"), &now, ix, y + 108.0, col - 8.0);
        let count = |kind: &str| {
            s.peers
                .iter()
                .filter(|p| p.path.as_deref().is_some_and(|v| v.starts_with(kind)))
                .count()
        };
        let paths = trf(
            "Direct {d} · Relay {r}",
            &[("d", &count("direct")), ("r", &count("relay"))],
        );
        label_value(c, t, tr("Paths"), &paths, ix + col, y + 108.0, col);
        let memory = s.memory_peak.map_or_else(|| "—".to_string(), bytes);
        label_value(c, t, tr("Memory peak"), &memory, ix, y + 158.0, col - 8.0);
        y += USAGE_H;
        if let Some(u) = total {
            let hint = trf(
                "Totals and each device's usage since {date}.",
                &[("date", &date(u.since))],
            );
            c.text(
                &hint,
                x + 4.0,
                y + 18.0,
                11.5,
                Weight::Regular,
                t.dim,
                Some(w - 8.0),
            );
        }
        y += USAGE_HINT_H;

        y += 40.0;
        section(c, t, tr("By device"), y);
        y += 14.0;
        let peers = &s.peers;
        if peers.is_empty() {
            c.fill_rrect(x, y, w, 60.0, 12.0, t.surface);
            c.text(
                tr("No other devices yet."),
                ix,
                y + 35.0,
                13.0,
                Weight::Regular,
                t.dim,
                Some(iw),
            );
            return;
        }
        self.peer_scroll = self.peer_scroll.min(peers.len().saturating_sub(MAX_PEERS));
        let rows = peers.len().min(MAX_PEERS);
        let card_h = 16.0 + rows as f32 * PEER_ROW_H;
        c.fill_rrect(x, y, w, card_h, 12.0, t.surface);
        let top = y;
        y += 8.0;
        let right = x + w - 16.0;
        for (i, p) in peers
            .iter()
            .enumerate()
            .skip(self.peer_scroll)
            .take(MAX_PEERS)
        {
            if i > self.peer_scroll {
                c.hline(ix, right, y, t.border);
            }
            let (badge, color) = match p.path.as_deref() {
                Some(v) if v.starts_with("direct") => (tr("Direct").to_string(), t.accent),
                Some(_) => match &p.relay_via {
                    Some(via) => (trf("Via {name}", &[("name", via)]), t.amber),
                    None => (tr("Relay").to_string(), t.amber),
                },
                None if !p.online => (tr("Offline").to_string(), t.dim),
                None => (tr("Connecting").to_string(), t.dim),
            };
            let traffic = format!(
                "↑ {}  ↓ {}",
                bytes(p.total_tx_bytes.unwrap_or(p.tx_bytes)),
                bytes(p.total_rx_bytes.unwrap_or(p.rx_bytes))
            );
            let badge = match p.rtt_ms {
                Some(ms) => format!("{ms} ms · {badge}"),
                None => badge.to_string(),
            };
            let bw = c.measure(&badge, 12.5, Weight::Semibold);
            let tw = c.measure(&traffic, 11.5, Weight::Regular);
            let graph = if p.rtt_history.is_empty() {
                0.0
            } else {
                GRAPH_W + 12.0
            };
            if graph > 0.0 {
                rtt_graph(c, t, &p.rtt_history, right - bw - graph, y + 8.0);
            }
            let name = if p.dns_name.is_empty() {
                p.hostname.as_str()
            } else {
                p.dns_name.trim_end_matches(".retail.internal")
            };
            c.text(
                name,
                ix,
                y + 21.0,
                13.5,
                Weight::Semibold,
                t.text,
                Some(iw - bw - graph - 12.0),
            );
            c.text(
                &badge,
                right - bw,
                y + 21.0,
                12.5,
                Weight::Semibold,
                color,
                None,
            );
            // The last minute's loss and jitter, in amber or red when they
            // would show in a stream or a game
            let (detail, detail_color) =
                match retail_proto::quality::of(&p.rtt_history, retail_proto::quality::RECENT) {
                    Some(q) => {
                        let quality = trf(
                            "Jitter {ms} ms · loss {pct}%",
                            &[
                                ("ms", &q.jitter_ms.unwrap_or(0).to_string()),
                                ("pct", &format!("{:.0}", q.loss_pct)),
                            ],
                        );
                        let color = match q.grade {
                            retail_proto::quality::Grade::Good => t.dim,
                            retail_proto::quality::Grade::Fair => t.amber,
                            retail_proto::quality::Grade::Poor => t.red,
                        };
                        // A bad line leads with the numbers, which a
                        // narrow row must not cut off
                        let reason = path_reason(p);
                        let text = match (reason.is_empty(), q.grade) {
                            (true, _) => quality,
                            (false, retail_proto::quality::Grade::Good) => {
                                format!("{reason} · {quality}")
                            }
                            (false, _) => format!("{quality} · {reason}"),
                        };
                        (text, color)
                    }
                    None => (path_reason(p).to_string(), t.dim),
                };
            c.text(
                &detail,
                ix,
                y + 38.0,
                11.5,
                Weight::Regular,
                detail_color,
                Some(iw - tw - 12.0),
            );
            c.text(
                &traffic,
                right - tw,
                y + 38.0,
                11.5,
                Weight::Regular,
                t.dim,
                None,
            );
            y += PEER_ROW_H;
        }
        if peers.len() > MAX_PEERS {
            let track_h = card_h - 16.0;
            let thumb_h = (track_h * MAX_PEERS as f32 / peers.len() as f32).max(24.0);
            let max = (peers.len() - MAX_PEERS) as f32;
            let ty = top + 8.0 + (track_h - thumb_h) * self.peer_scroll as f32 / max;
            c.fill_rrect(x + w - 7.0, ty, 3.0, thumb_h, 1.5, with_alpha(t.dim, 0.5));
        }
    }

    /// Saved servers: a click switches, ⋯ removes; + joins another
    fn server_list(&mut self, c: &mut Canvas, t: &Theme, card_y: f32) {
        let (x, w) = (PAD, WIDTH - 2.0 * PAD);
        let busy = self.is_busy();
        let servers = self.servers().to_vec();
        // The list may have shrunk since it was scrolled
        self.server_scroll = self
            .server_scroll
            .min(servers.len().saturating_sub(MAX_ROWS));
        let first = self.server_scroll;
        let mut y = card_y + 8.0;
        for (i, srv) in servers.iter().enumerate().skip(first).take(MAX_ROWS) {
            let row = Rect::from_xywh(x + 6.0, y, w - 12.0, ROW_H).unwrap();
            let more = Rect::from_xywh(x + w - 50.0, y + 8.0, 38.0, ROW_H - 16.0).unwrap();
            let open = self.server_menu == Some(i);
            if !srv.current && !busy && self.hovered(&row) && !self.hovered(&more) {
                c.fill_rrect(row.x(), row.y(), row.width(), row.height(), 8.0, t.hover);
            }
            c.circle(
                x + 20.0,
                y + ROW_H / 2.0,
                4.0,
                if srv.current { t.accent } else { t.gray },
            );
            let weight = if srv.current {
                Weight::Semibold
            } else {
                Weight::Regular
            };
            c.text(
                &server_label(&srv.server),
                x + 34.0,
                y + 21.0,
                13.5,
                weight,
                t.text,
                Some(w - 100.0),
            );
            let ip = srv.ip.map(|ip| ip.to_string()).unwrap_or_default();
            let sub = if srv.current {
                format!("{ip} · {}", tr("Current"))
            } else {
                ip
            };
            c.text(
                &sub,
                x + 34.0,
                y + 38.0,
                11.5,
                Weight::Regular,
                t.dim,
                Some(w - 100.0),
            );
            if open || self.hovered(&more) {
                c.fill_rrect(
                    more.x(),
                    more.y(),
                    more.width(),
                    more.height(),
                    6.0,
                    t.hover,
                );
            }
            let dy = y + ROW_H / 2.0;
            for k in -1..=1 {
                c.circle(
                    more.x() + more.width() / 2.0 + k as f32 * 5.0,
                    dy,
                    1.6,
                    t.dim,
                );
            }
            if !srv.current && !busy {
                self.regions
                    .push((row, SettingsAction::SwitchServer(srv.server.clone())));
            }
            self.regions.push((more, SettingsAction::ServerMenu(i)));
            y += ROW_H;
        }
        if servers.len() > MAX_ROWS {
            // Scroll bar along the right edge of the list
            let track_h = MAX_ROWS as f32 * ROW_H - 8.0;
            let thumb_h = (track_h * MAX_ROWS as f32 / servers.len() as f32).max(24.0);
            let max = (servers.len() - MAX_ROWS) as f32;
            let ty = card_y + 12.0 + (track_h - thumb_h) * first as f32 / max;
            c.fill_rrect(x + w - 7.0, ty, 3.0, thumb_h, 1.5, with_alpha(t.dim, 0.5));
        }
        y += 14.0;
        let ix = x + 16.0;
        let add = format!("+  {}", tr("Add server"));
        let aw = c.measure(&add, 13.0, Weight::Semibold) + 32.0;
        self.button(
            c,
            t,
            &add,
            ix,
            y,
            aw,
            Style::Secondary,
            !busy,
            SettingsAction::AddServer,
        );
        if self.logged_in() {
            let done = tr("Done");
            let dw = c.measure(done, 13.0, Weight::Semibold).max(56.0) + 32.0;
            self.button(
                c,
                t,
                done,
                x + w - 16.0 - dw,
                y,
                dw,
                Style::Secondary,
                true,
                SettingsAction::Cancel,
            );
        }
    }

    /// The ⋯ menu of a saved server, under its button
    fn server_popover(&mut self, c: &mut Canvas, t: &Theme, i: usize) {
        let Some(srv) = self.servers().get(i).cloned() else {
            return;
        };
        let card_y = 76.0 + 14.0;
        let label = if srv.current {
            tr("Log out and remove")
        } else {
            tr("Remove from list")
        };
        let w = c.measure(label, 13.0, Weight::Regular) + 40.0;
        let row = i.saturating_sub(self.server_scroll) as f32;
        let (x, y) = (
            WIDTH - PAD - 12.0 - w,
            card_y + 8.0 + (row + 1.0) * ROW_H - 6.0,
        );
        let h = 36.0 + 8.0;
        c.fill_rrect(
            x - 1.0,
            y + 1.0,
            w + 2.0,
            h + 3.0,
            11.0,
            with_alpha(Color::BLACK, if self.dark { 0.45 } else { 0.12 }),
        );
        c.fill_rrect(x, y, w, h, 10.0, if self.dark { t.surface } else { t.bg });
        c.stroke_rrect(x + 0.5, y + 0.5, w - 1.0, h - 1.0, 10.0, t.border);
        let r = Rect::from_xywh(x + 4.0, y + 4.0, w - 8.0, 36.0).unwrap();
        if self.hovered(&r) {
            c.fill_rrect(r.x(), r.y(), r.width(), r.height(), 7.0, t.hover);
        }
        c.text(
            label,
            x + 16.0,
            y + 27.0,
            13.0,
            Weight::Regular,
            t.red,
            None,
        );
        self.regions.push((
            Rect::from_xywh(x, y, w, h).unwrap(),
            SettingsAction::ServerMenu(i),
        ));
        self.regions
            .push((r, SettingsAction::ForgetServer(srv.server)));
    }

    /// The closed picker: the current language and a chevron
    fn dropdown(&mut self, c: &mut Canvas, t: &Theme, y: f32) {
        let (x, w) = (PAD, WIDTH - 2.0 * PAD);
        let r = Rect::from_xywh(x, y, w, 40.0).unwrap();
        let bg = if self.hovered(&r) || self.lang_open {
            t.hover
        } else {
            t.surface
        };
        c.fill_rrect(x, y, w, 40.0, 10.0, bg);
        if self.lang_open {
            c.stroke_rrect_w(x + 0.75, y + 0.75, w - 1.5, 38.5, 10.0, 1.5, t.accent);
        }
        c.text(
            self.lang.label(),
            x + 16.0,
            y + 25.0,
            13.5,
            Weight::Regular,
            t.text,
            Some(w - 56.0),
        );
        let (cx, cy) = (x + w - 22.0, y + 20.0);
        let (dx, dy) = if self.lang_open {
            (5.0, -2.5)
        } else {
            (5.0, 2.5)
        };
        c.line((cx - dx, cy - dy), (cx, cy + dy), 1.6, t.dim);
        c.line((cx, cy + dy), (cx + dx, cy - dy), 1.6, t.dim);
        self.regions.push((r, SettingsAction::LangMenu));
    }

    /// The open list, drawn over the page above the picker since the window
    /// has little room below it
    fn lang_list(&mut self, c: &mut Canvas, t: &Theme, picker_y: f32) {
        const ITEM_H: f32 = 34.0;
        let (x, w) = (PAD, WIDTH - 2.0 * PAD);
        let h = LangPref::ALL.len() as f32 * ITEM_H + 8.0;
        let y = picker_y - 6.0 - h;
        // A soft shadow, then the card
        c.fill_rrect(
            x - 1.0,
            y + 1.0,
            w + 2.0,
            h + 3.0,
            12.0,
            with_alpha(Color::BLACK, if self.dark { 0.45 } else { 0.12 }),
        );
        c.fill_rrect(x, y, w, h, 11.0, if self.dark { t.surface } else { t.bg });
        c.stroke_rrect(x + 0.5, y + 0.5, w - 1.0, h - 1.0, 11.0, t.border);
        // The whole card catches clicks, so a click between items doesn't fall through
        self.regions.push((
            Rect::from_xywh(x, y, w, h).unwrap(),
            SettingsAction::LangMenu,
        ));
        for (i, pref) in LangPref::ALL.into_iter().enumerate() {
            let iy = y + 4.0 + i as f32 * ITEM_H;
            let r = Rect::from_xywh(x + 4.0, iy, w - 8.0, ITEM_H).unwrap();
            if self.hovered(&r) {
                c.fill_rrect(x + 4.0, iy, w - 8.0, ITEM_H, 7.0, t.hover);
            }
            let selected = pref == self.lang;
            let weight = if selected {
                Weight::Semibold
            } else {
                Weight::Regular
            };
            c.text(
                pref.label(),
                x + 16.0,
                iy + 22.0,
                13.5,
                weight,
                t.text,
                Some(w - 60.0),
            );
            if selected {
                let (cx, cy) = (x + w - 26.0, iy + ITEM_H / 2.0);
                c.line((cx - 5.0, cy), (cx - 1.5, cy + 3.5), 1.8, t.accent);
                c.line((cx - 1.5, cy + 3.5), (cx + 5.0, cy - 3.5), 1.8, t.accent);
            }
            self.regions.push((r, SettingsAction::Lang(pref)));
        }
    }

    /// New releases: where things stand, a button, and the automatic toggle
    fn updates(&mut self, c: &mut Canvas, t: &Theme, s: &StatusResponse, y: f32) {
        let (x, w) = (PAD, WIDTH - 2.0 * PAD);
        let ix = x + 16.0;
        c.hline(ix, x + w - 16.0, y, t.border);
        let u = &s.update;
        let staged = u.installing.then_some(u.stage).flatten();
        let (line, sub, tone) = words::update(u);
        let color = match tone {
            words::Tone::Off => t.dim,
            words::Tone::Bad => t.red,
            _ if u.available && !u.installing => t.accent,
            _ => t.text,
        };
        let busy = self.is_checking() || u.installing;
        let (label, style, action) = if u.available {
            (
                tr("Update now"),
                Style::Primary,
                SettingsAction::InstallUpdate,
            )
        } else if self.is_checking() {
            (
                tr("Checking…"),
                Style::Secondary,
                SettingsAction::CheckUpdate,
            )
        } else {
            (
                tr("Check now"),
                Style::Secondary,
                SettingsAction::CheckUpdate,
            )
        };
        let bw = c.measure(label, 13.0, Weight::Semibold) + 28.0;
        c.text(
            &line,
            ix,
            y + 27.0,
            13.5,
            Weight::Regular,
            color,
            Some(w - 48.0 - bw),
        );
        c.text(
            &sub,
            ix,
            y + 45.0,
            11.5,
            Weight::Regular,
            t.dim,
            Some(w - 48.0 - bw),
        );
        if let Some(stage) = staged {
            crate::ui::progress_bar(
                c,
                t,
                ix,
                y + 53.0,
                w - 48.0 - bw,
                words::stage_fraction(stage, u.done_bytes, u.total_bytes),
            );
        }
        if u.supported {
            self.button(
                c,
                t,
                label,
                x + w - 16.0 - bw,
                y + 15.0,
                bw,
                style,
                !busy,
                action,
            );
        }

        let y = y + 64.0;
        c.hline(ix, x + w - 16.0, y, t.border);
        c.text(
            tr("Install updates automatically"),
            ix,
            y + 26.0,
            13.5,
            Weight::Regular,
            t.text,
            Some(w - 100.0),
        );
        c.text(
            tr("Otherwise retail lets you know when one is out."),
            ix,
            y + 44.0,
            11.5,
            Weight::Regular,
            t.dim,
            Some(w - 100.0),
        );
        let on = s.prefs.auto_update;
        let (tw, th) = (42.0, 24.0);
        let (tx, ty) = (x + w - 16.0 - tw, y + 18.0);
        let r = Rect::from_xywh(tx - 6.0, ty - 6.0, tw + 12.0, th + 12.0).unwrap();
        let track = if on { t.accent } else { t.gray };
        let track = if self.hovered(&r) {
            shade(track, if self.dark { 1.12 } else { 0.92 })
        } else {
            track
        };
        let track = if u.supported {
            track
        } else {
            with_alpha(track, 0.5)
        };
        c.fill_rrect(tx, ty, tw, th, th / 2.0, track);
        let kx = if on {
            tx + tw - th / 2.0
        } else {
            tx + th / 2.0
        };
        c.circle(kx, ty + th / 2.0, th / 2.0 - 3.0, t.knob);
        if u.supported {
            self.regions.push((r, SettingsAction::AutoUpdate(!on)));
        }
    }

    fn network(&mut self, c: &mut Canvas, t: &Theme, s: &StatusResponse, y: f32) {
        let (x, w) = (PAD, WIDTH - 2.0 * PAD);
        c.fill_rrect(x, y, w, self.network_h(), 12.0, t.surface);
        let ix = x + 16.0;
        c.text(
            tr("Offer as exit node"),
            ix,
            y + 32.0,
            13.5,
            Weight::Regular,
            t.text,
            None,
        );
        c.text(
            tr("Other devices can reach the internet through this one."),
            ix,
            y + 50.0,
            11.5,
            Weight::Regular,
            t.dim,
            Some(w - 100.0),
        );
        let on = s.prefs.advertise_exit_node;
        let (tw, th) = (42.0, 24.0);
        let (tx, ty) = (x + w - 16.0 - tw, y + 22.0);
        let r = Rect::from_xywh(tx - 6.0, ty - 6.0, tw + 12.0, th + 12.0).unwrap();
        let track = if on { t.accent } else { t.gray };
        let track = if self.hovered(&r) {
            shade(track, if self.dark { 1.12 } else { 0.92 })
        } else {
            track
        };
        c.fill_rrect(tx, ty, tw, th, th / 2.0, track);
        let kx = if on {
            tx + tw - th / 2.0
        } else {
            tx + th / 2.0
        };
        c.circle(kx, ty + th / 2.0, th / 2.0 - 3.0, t.knob);
        self.regions.push((r, SettingsAction::AdvertiseExit(!on)));

        let y = y + 76.0;
        c.hline(ix, x + w - 16.0, y, t.border);
        c.text(
            tr("Open a router port"),
            ix,
            y + 26.0,
            13.5,
            Weight::Regular,
            t.text,
            Some(w - 100.0),
        );
        let on = s.prefs.open_router_port;
        let (sub, color) = match s.router_port.as_ref().filter(|_| on) {
            Some(PortState::Opened { method, port }) => (
                trf(
                    "Opened with {method} · UDP {port}",
                    &[("method", method), ("port", port)],
                ),
                t.text,
            ),
            Some(PortState::Unavailable { port }) => (
                trf(
                    "Refused: turn on UPnP or forward UDP {port}",
                    &[("port", port)],
                ),
                t.amber,
            ),
            None => (
                tr("Devices elsewhere connect directly, not via the relay.").to_string(),
                t.dim,
            ),
        };
        c.text(
            &sub,
            ix,
            y + 44.0,
            11.5,
            Weight::Regular,
            color,
            Some(w - 100.0),
        );
        let (tw, th) = (42.0, 24.0);
        let (tx, ty) = (x + w - 16.0 - tw, y + 18.0);
        let r = Rect::from_xywh(tx - 6.0, ty - 6.0, tw + 12.0, th + 12.0).unwrap();
        let track = if on { t.accent } else { t.gray };
        let track = if self.hovered(&r) {
            shade(track, if self.dark { 1.12 } else { 0.92 })
        } else {
            track
        };
        c.fill_rrect(tx, ty, tw, th, th / 2.0, track);
        let kx = if on {
            tx + tw - th / 2.0
        } else {
            tx + th / 2.0
        };
        c.circle(kx, ty + th / 2.0, th / 2.0 - 3.0, t.knob);
        self.regions.push((r, SettingsAction::OpenRouterPort(!on)));

        let y = y + 64.0;
        c.hline(ix, x + w - 16.0, y, t.border);
        c.text(
            tr("Upload limit"),
            ix,
            y + 26.0,
            13.5,
            Weight::Regular,
            t.text,
            Some(w - 140.0),
        );
        let sub = tr("Keeps games quick during downloads.");
        c.text(
            sub,
            ix,
            y + 44.0,
            11.5,
            Weight::Regular,
            t.dim,
            Some(w - 140.0),
        );
        let now = s.prefs.upload_limit_mbit.unwrap_or(0);
        let label = if now == 0 {
            tr("None").to_string()
        } else {
            format!("{now} Mbit/s")
        };
        let next = UPLOAD_STEPS.iter().copied().find(|&m| m > now).unwrap_or(0);
        let bw = c.measure(&label, 13.0, Weight::Semibold).max(64.0) + 28.0;
        self.button(
            c,
            t,
            &label,
            x + w - 16.0 - bw,
            y + 14.0,
            bw,
            Style::Secondary,
            true,
            SettingsAction::UploadLimit(next),
        );

        let relay = (
            tr("Relay for others"),
            tr("Devices that cannot connect directly go through this one."),
        );
        let on = s.prefs.relay_for_others;
        let y = y + 64.0;
        self.switch_row(c, t, y, relay, on, SettingsAction::RelayForOthers(!on));

        let mut y = y + 64.0;
        if self.has_own() {
            let which = words::own_devices(s);
            let files = (tr("Always accept files from my devices"), which.as_str());
            let on = self
                .server()
                .is_some_and(|s| self.own_files_from.contains(&s));
            self.switch_row(c, t, y, files, on, SettingsAction::TakeOwnFiles(!on));
            y += 64.0;
        }
        if let Some(ssh) = self.ssh() {
            let (on, about) = (ssh.on, words::ssh(ssh));
            let row = (tr("Receive terminals (SSH)"), about.as_str());
            self.switch_row(c, t, y, row, on, SettingsAction::Ssh(!on));
            y += 64.0;
        }
        if self.has_ssh_own() {
            let on = self.ssh().is_some_and(|s| s.always_own);
            let own = (
                tr("Always allow SSH from my devices"),
                tr("Each is asked about only the first time."),
            );
            self.switch_row(c, t, y, own, on, SettingsAction::SshAlwaysOwn(!on));
            y += 64.0;
        }
        if self.ssh().is_some() && !self.ssh_lines.is_empty() {
            for (i, (first, line)) in self.ssh_lines.iter().enumerate() {
                let color = if *first { t.red } else { t.dim };
                let y0 = y + 8.0 + i as f32 * 16.0;
                c.text(line, ix, y0, 12.0, Weight::Regular, color, None);
            }
            y += 10.0 + self.ssh_lines.len() as f32 * 16.0;
        }
        let steady = (tr("Smoother streaming"), words::smoother_streaming());
        let on = s.prefs.steady_wifi;
        self.switch_row(c, t, y, steady, on, SettingsAction::SteadyWifi(!on));
    }

    /// A row of the "this device" card: a name, a line about it, a switch
    fn switch_row(
        &mut self,
        c: &mut Canvas,
        t: &Theme,
        y: f32,
        (name, about): (&str, &str),
        on: bool,
        action: SettingsAction,
    ) {
        let (x, w) = (PAD, WIDTH - 2.0 * PAD);
        let ix = x + 16.0;
        c.hline(ix, x + w - 16.0, y, t.border);
        let width = w - SWITCH_W;
        for (text, y, px, color) in [
            (name, y + 26.0, 13.5, t.text),
            (about, y + 44.0, 11.5, t.dim),
        ] {
            let px = fit(px, width, |px| c.measure(text, px, Weight::Regular));
            c.text(text, ix, y, px, Weight::Regular, color, Some(width));
        }
        let (tw, th) = (42.0, 24.0);
        let (tx, ty) = (x + w - 16.0 - tw, y + 18.0);
        let r = Rect::from_xywh(tx - 6.0, ty - 6.0, tw + 12.0, th + 12.0).unwrap();
        let track = if on { t.accent } else { t.gray };
        let track = if self.hovered(&r) {
            shade(track, if self.dark { 1.12 } else { 0.92 })
        } else {
            track
        };
        c.fill_rrect(tx, ty, tw, th, th / 2.0, track);
        let kx = if on {
            tx + tw - th / 2.0
        } else {
            tx + th / 2.0
        };
        c.circle(kx, ty + th / 2.0, th / 2.0 - 3.0, t.knob);
        self.regions.push((r, action));
    }

    fn account(&mut self, c: &mut Canvas, t: &Theme, s: &StatusResponse, x: f32, y: f32, w: f32) {
        let server = s.server.as_deref().unwrap_or("—");
        label_value(c, t, tr("Server address"), server, x, y, w);
        let device = match &s.self_node {
            Some(me) => format!("{} · {}", me.hostname, me.ip),
            None => "—".into(),
        };
        label_value(c, t, tr("This device"), &device, x, y + 50.0, w);

        let by = y + 2.0 * 50.0 + 10.0;
        let change = tr("Change server");
        let change_w = c.measure(change, 13.0, Weight::Semibold).max(104.0) + 32.0;
        self.button(
            c,
            t,
            change,
            x,
            by,
            change_w,
            Style::Secondary,
            true,
            SettingsAction::StartChange,
        );
        let (label, style) = if self.logout_armed() {
            (tr("Click again to log out"), Style::Danger)
        } else if self.is_busy() {
            (tr("Logging out…"), Style::Secondary)
        } else {
            (tr("Log out"), Style::Secondary)
        };
        let lw = c.measure(label, 13.0, Weight::Semibold) + 32.0;
        self.button(
            c,
            t,
            label,
            x + w - lw,
            by,
            lw,
            style,
            !self.is_busy(),
            SettingsAction::Logout,
        );
    }

    fn form(&mut self, c: &mut Canvas, t: &Theme, x: f32, y: f32, w: f32) {
        let auth = self.with_auth_key();
        let mut fy = y;
        for &i in self.form_fields() {
            let label = match i {
                SERVER if auth => tr("Server address"),
                SERVER => tr("Invite code"),
                AUTH_KEY => tr("Auth key"),
                _ => tr("Device name (optional)"),
            };
            c.text(label, x, fy + 13.0, 12.0, Weight::Regular, t.dim, None);
            self.field(c, t, i, x, fy + 20.0, w);
            fy += 20.0 + FIELD_H + 14.0;
            if i == SERVER {
                let hint = if auth {
                    tr("Joining with the server's auth key instead of an invite code.")
                } else {
                    tr("From the network's administrator. It starts with retail1.")
                };
                c.text(hint, x, fy + 2.0, 11.5, Weight::Regular, t.dim, Some(w));
                fy += HINT_H;
            }
        }
        let busy = self.is_busy();
        let label = if busy {
            tr("Connecting…")
        } else {
            tr("Connect")
        };
        let first = self.inputs[SERVER].trimmed();
        let ready = first.starts_with("retail1.")
            || (!first.is_empty() && !self.inputs[AUTH_KEY].trimmed().is_empty());
        let cw = c.measure(label, 13.0, Weight::Semibold).max(56.0) + 48.0;
        self.button(
            c,
            t,
            label,
            x,
            fy + 4.0,
            cw,
            Style::Primary,
            ready && !busy,
            SettingsAction::Connect,
        );
        if self.logged_in() || !self.servers().is_empty() {
            self.button(
                c,
                t,
                tr("Cancel"),
                x + cw + 12.0,
                fy + 4.0,
                96.0,
                Style::Secondary,
                !busy,
                SettingsAction::Cancel,
            );
        }
    }

    fn field(&mut self, c: &mut Canvas, t: &Theme, i: usize, x: f32, y: f32, w: f32) {
        let focused = self.focus == Some(i);
        let r = Rect::from_xywh(x, y, w, FIELD_H).unwrap();
        c.fill_rrect(x, y, w, FIELD_H, 8.0, t.bg);
        if focused {
            c.stroke_rrect_w(
                x + 0.75,
                y + 0.75,
                w - 1.5,
                FIELD_H - 1.5,
                8.0,
                1.5,
                t.accent,
            );
        } else {
            let border = if self.hovered(&r) {
                shade(t.border, if self.dark { 1.4 } else { 0.85 })
            } else {
                t.border
            };
            c.stroke_rrect(x + 0.5, y + 0.5, w - 1.0, FIELD_H - 1.0, 8.0, border);
        }
        self.regions.push((r, SettingsAction::Focus(i)));

        let input = &self.inputs[i];
        let (shown, caret) = input.display();
        let px = 13.5;
        let tx = x + 12.0;
        let baseline = y + FIELD_H / 2.0 + 5.0;
        let avail = w - 24.0;
        if shown.is_empty() {
            c.text(
                tr(input.placeholder),
                tx,
                baseline,
                px,
                Weight::Regular,
                with_alpha(t.dim, 0.7),
                Some(avail),
            );
        } else {
            // Keep the caret in view by sliding long text to the left
            let before: String = shown.chars().take(caret).collect();
            let caret_x = c.measure(&before, px, Weight::Regular);
            let shift = (caret_x - avail + 2.0).max(0.0);
            if input.is_all_selected() {
                let sw = c.measure(&shown, px, Weight::Regular).min(avail);
                c.fill_rrect(
                    tx - 2.0,
                    y + 8.0,
                    sw + 4.0,
                    FIELD_H - 16.0,
                    3.0,
                    with_alpha(t.accent, 0.28),
                );
            }
            let mut dropped = 0;
            let mut skipped_w = 0.0;
            for ch in shown.chars() {
                if skipped_w >= shift {
                    break;
                }
                skipped_w += c.measure(ch.encode_utf8(&mut [0; 4]), px, Weight::Regular);
                dropped += 1;
            }
            let visible: String = shown.chars().skip(dropped).collect();
            c.text(
                &visible,
                tx,
                baseline,
                px,
                Weight::Regular,
                t.text,
                Some(avail),
            );
            if focused {
                let caret_vis: String = visible
                    .chars()
                    .take(caret.saturating_sub(dropped))
                    .collect();
                let cx = tx + c.measure(&caret_vis, px, Weight::Regular);
                c.fill_rect(cx, y + 9.0, 1.5, FIELD_H - 18.0, t.text);
            }
        }
        if focused && shown.is_empty() {
            c.fill_rect(tx, y + 9.0, 1.5, FIELD_H - 18.0, t.text);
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
        style: Style,
        enabled: bool,
        action: SettingsAction,
    ) {
        let r = Rect::from_xywh(x, y, w, BUTTON_H).unwrap();
        let hover = enabled && self.hovered(&r);
        let (bg, fg, border) = match style {
            Style::Primary => (t.accent, Color::WHITE, None),
            Style::Danger => (t.red, Color::WHITE, None),
            Style::Secondary => (t.bg, t.text, Some(t.border)),
        };
        let bg = if hover {
            shade(
                bg,
                if self.dark || style != Style::Secondary {
                    1.1
                } else {
                    0.96
                },
            )
        } else {
            bg
        };
        let (bg, fg) = if enabled {
            (bg, fg)
        } else {
            (with_alpha(bg, 0.5), with_alpha(fg, 0.6))
        };
        c.fill_rrect(x, y, w, BUTTON_H, 8.0, bg);
        if let Some(b) = border {
            c.stroke_rrect(x + 0.5, y + 0.5, w - 1.0, BUTTON_H - 1.0, 8.0, b);
        }
        let lw = c.measure(label, 13.0, Weight::Semibold);
        c.text(
            label,
            x + (w - lw) / 2.0,
            y + BUTTON_H / 2.0 + 4.5,
            13.0,
            Weight::Semibold,
            fg,
            None,
        );
        if enabled {
            self.regions.push((r, action));
        }
    }

    /// A row of choices: (selected, label, action) each
    fn segmented(
        &mut self,
        c: &mut Canvas,
        t: &Theme,
        y: f32,
        options: &[(bool, &str, SettingsAction)],
    ) {
        let w = WIDTH - 2.0 * PAD;
        c.fill_rrect(PAD, y, w, 40.0, 10.0, t.surface);
        let seg = (w - 8.0) / options.len() as f32;
        for (i, (selected, label, action)) in options.iter().enumerate() {
            let sx = PAD + 4.0 + i as f32 * seg;
            let r = Rect::from_xywh(sx, y + 4.0, seg, 32.0).unwrap();
            let selected = *selected;
            if selected {
                c.fill_rrect(
                    sx,
                    y + 4.0,
                    seg,
                    32.0,
                    7.0,
                    if self.dark { t.hover } else { t.bg },
                );
            } else if self.hovered(&r) {
                c.fill_rrect(sx, y + 4.0, seg, 32.0, 7.0, with_alpha(t.hover, 0.6));
            }
            let weight = if selected {
                Weight::Semibold
            } else {
                Weight::Regular
            };
            let lw = c.measure(label, 13.0, weight);
            let color = if selected { t.text } else { t.dim };
            c.text(
                label,
                sx + (seg - lw) / 2.0,
                y + 25.0,
                13.0,
                weight,
                color,
                None,
            );
            self.regions.push((r, action.clone()));
        }
    }
}

/// A server URL as people say it: no scheme, no default port
fn theme_label(p: ThemePref) -> &'static str {
    match p {
        ThemePref::System => tr("System"),
        ThemePref::Light => tr("Light"),
        ThemePref::Dark => tr("Dark"),
    }
}

fn section(c: &mut Canvas, t: &Theme, title: &str, y: f32) {
    c.text(title, PAD + 4.0, y, 10.5, Weight::Semibold, t.dim, None);
}

fn label_value(c: &mut Canvas, t: &Theme, label: &str, value: &str, x: f32, y: f32, w: f32) {
    c.text(label, x, y + 14.0, 12.0, Weight::Regular, t.dim, None);
    c.text(value, x, y + 34.0, 14.0, Weight::Regular, t.text, Some(w));
}

/// The last two minutes of round trips (one bar per 2 s ping), taller when
/// slower; a red tick for a ping with no answer
const GRAPH_W: f32 = 90.0;
const GRAPH_H: f32 = 16.0;

fn rtt_graph(c: &mut Canvas, t: &Theme, history: &[u16], x: f32, y: f32) {
    let n = (GRAPH_W / 1.5) as usize;
    let shown = &history[history.len().saturating_sub(n)..];
    let x0 = x + GRAPH_W - shown.len() as f32 * 1.5;
    c.fill_rect(x, y + GRAPH_H, GRAPH_W, 1.0, t.border);
    for (i, &ms) in shown.iter().enumerate() {
        let bx = x0 + i as f32 * 1.5;
        if ms == u16::MAX {
            c.fill_rect(bx, y, 1.0, GRAPH_H, t.red);
            continue;
        }
        // Square root, so 20 ms and 300 ms both read
        let h = (f32::from(ms.min(400)) / 400.0).sqrt() * (GRAPH_H - 2.0) + 2.0;
        let color = if ms < 80 {
            t.accent
        } else if ms < 200 {
            t.amber
        } else {
            t.red
        };
        c.fill_rect(bx, y + GRAPH_H - h, 1.0, h, color);
    }
}

/// The size at which a line of `px` is as wide as `max`: some Linux fonts are
/// a good deal wider than those of the other systems. No smaller than can
/// still be read.
fn fit(px: f32, max: f32, width: impl Fn(f32) -> f32) -> f32 {
    let least = px * 0.8;
    let mut px = px;
    while px > least && width(px) > max {
        px -= 0.25;
    }
    px
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_stays_until_the_switches_have_changed() {
        let mut s = Settings::new(false, ThemePref::Light, LangPref::En);
        let see = |s: &mut Settings, on: bool| {
            let status = serde_json::json!({
                "state": "running", "control_connected": true, "peers": [], "ssh": {"on": on}
            });
            s.view = View::Status(Box::new(serde_json::from_value(status).unwrap()));
            s.ssh_error_seen();
            s.ssh_error.is_some()
        };
        s.ssh_failed(Some("first".into()));
        assert!(see(&mut s, false) && see(&mut s, false));
        // It was turned on elsewhere, and now it does not go off
        assert!(!see(&mut s, true));
        s.ssh_failed(Some("second".into()));
        assert!(see(&mut s, true) && see(&mut s, true));
        // Another before that one was seen to be over
        s.ssh_failed(None);
        s.ssh_failed(Some("third".into()));
        assert!(see(&mut s, false) && see(&mut s, false));
    }

    /// A line that is too long ends in dots, and these say who gets in
    #[test]
    fn the_rows_about_terminals_fit() {
        let fonts = Fonts::load().unwrap();
        let mut long = Vec::new();
        for (en, px) in [
            ("Receive terminals (SSH)", 13.5),
            ("Other devices can then ask for one here.", 11.5),
            ("They open as {account}. New devices are asked about.", 11.5),
            ("Always allow SSH from my devices", 13.5),
            ("Each is asked about only the first time.", 11.5),
        ] {
            for text in crate::i18n::in_all(en) {
                let text = text.replace("{account}", "server-c");
                let (max, w) = (WIDTH - 2.0 * PAD - SWITCH_W, |px| {
                    fonts.measure(&text, px, Weight::Regular)
                });
                if w(fit(px, max, w)) > max {
                    long.push(format!("{}: {text}", w(px)));
                }
            }
        }
        assert!(long.is_empty(), "{long:#?}");
    }
}
