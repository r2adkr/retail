use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use retail_proto::api::{
    BackendState, PeerStatus, PortState, SavedServer, SshStatus, SshUnavailable, StatusResponse,
    UpdateStatus,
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

/// The lists to choose one thing from
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Menu {
    UploadLimit,
    Theme,
    Lang,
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
    /// Shows or hides the server's address and the buttons to leave it
    FoldAccount,
    /// Opens or closes a list to choose from
    Menu(Menu),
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

/// The upload limits to choose from, in Mbit/s (0: none)
const UPLOAD_STEPS: [u32; 9] = [0, 5, 10, 20, 50, 100, 200, 500, 1000];
/// Where the first card starts, and what is between a card and the next: the
/// title of that one, and its line above the card
const TOP: f32 = 72.0;
const GAP: f32 = 34.0;
const TITLE_H: f32 = 12.0;
/// A row of a card with a line about it, and one without
const TALL: f32 = 60.0;
const LOW: f32 = 48.0;
/// The card about the quality of connections
const QUALITY_H: f32 = 2.0 * TALL + LOW;
/// The version, with room for a progress bar
const VERSION_H: f32 = 66.0;
/// What the card at the top adds when it is open
const ACCOUNT_H: f32 = 8.0 + 2.0 * 50.0 + 8.0 + BUTTON_H + 16.0;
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
    /// The list that is showing, and where the button that opened it was drawn
    pub menu: Option<Menu>,
    menu_at: Rect,
    /// The card at the top shows all it has
    pub account_open: bool,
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
            menu: None,
            menu_at: Rect::from_xywh(0.0, 0.0, 1.0, 1.0).unwrap(),
            account_open: false,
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
        let top = TOP + 8.0;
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

    /// The card about the app: the update rows only while retaild answers
    fn app_h(&self) -> f32 {
        let auto = match self.view {
            View::Status(_) => LOW,
            _ => 0.0,
        };
        2.0 * LOW + auto + VERSION_H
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
            View::Status(_) if self.account_open => TALL + ACCOUNT_H,
            View::Status(_) => TALL,
            // Room for the start button, or for the progress bar
            View::Offline if self.daemon.text().2.is_some() => 92.0 + 16.0,
            View::Offline => 92.0 + 48.0,
            _ => 92.0,
        }
    }

    /// What this device does in its network shows once logged in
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

    /// What this device lets others do: which switches there are, and whether
    /// each is on
    fn allowed(&self, s: &StatusResponse) -> Vec<(Allow, bool)> {
        let files = (self.server()).is_some_and(|s| self.own_files_from.contains(&s));
        let ssh = self.ssh();
        [
            (self.has_own(), Allow::Files, files),
            (ssh.is_some(), Allow::Ssh, ssh.is_some_and(|s| s.on)),
            (
                self.has_ssh_own(),
                Allow::SshOwn,
                ssh.is_some_and(|s| s.always_own),
            ),
            (true, Allow::Exit, s.prefs.advertise_exit_node),
            (true, Allow::Relay, s.prefs.relay_for_others),
        ]
        .into_iter()
        .filter_map(|(shown, what, on)| shown.then_some((what, on)))
        .collect()
    }

    /// Room for why a switch about terminals did not work
    fn ssh_error_h(&self) -> f32 {
        match self.ssh_lines.len() {
            _ if self.ssh().is_none() => 0.0,
            0 => 0.0,
            n => 8.0 + n as f32 * 16.0,
        }
    }

    fn allow_h(&self) -> f32 {
        let rows = self.status().map_or(0, |s| self.allowed(s).len());
        rows as f32 * TALL + self.ssh_error_h()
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
        // Mirrors `render`: the title, then the cards, 24 bottom padding
        let message = match self.message_lines.len() {
            0 => 0.0,
            n => 30.0 + 18.0 * (n - 1) as f32,
        };
        let message = match self.full_error() {
            Some(_) => message + 28.0 + 16.0 * self.error_lines.len() as f32,
            None => message,
        };
        let network = if self.show_network() {
            2.0 * (GAP + TITLE_H) + QUALITY_H + self.allow_h()
        } else {
            0.0
        };
        TOP + self.card_h() + message + network + GAP + TITLE_H + self.app_h() + 24.0
    }

    pub fn action_at(&self, x: f32, y: f32) -> Option<SettingsAction> {
        // Last drawn is on top (an open list)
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
        let mut y = TOP;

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
            View::Status(s) => self.account(&mut c, &t, &s, y),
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
            y += GAP;
            section(&mut c, &t, tr("Connection quality"), y);
            y += TITLE_H;
            self.quality(&mut c, &t, &s, y);
            y += QUALITY_H;

            y += GAP;
            section(&mut c, &t, tr("Allowed to other devices"), y);
            let on = self.allowed(&s).iter().filter(|(_, on)| *on).count();
            let count = match on {
                0 => tr("All off").to_string(),
                n => trf("{n} on", &[("n", &n)]),
            };
            let cw = c.measure(&count, 10.5, Weight::Semibold);
            let cx = WIDTH - PAD - 4.0 - cw;
            c.text(&count, cx, y, 10.5, Weight::Semibold, t.dim, None);
            y += TITLE_H;
            self.allow(&mut c, &t, &s, y);
            y += self.allow_h();
        }

        y += GAP;
        section(&mut c, &t, tr("App"), y);
        y += TITLE_H;
        self.app(&mut c, &t, y);

        if let Some(menu) = self.menu {
            self.menu_list(&mut c, &t, menu, h);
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
    /// A button that shows what is chosen, and opens the list of `menu`
    fn picker(&mut self, c: &mut Canvas, t: &Theme, y: f32, menu: Menu, label: &str) {
        const H: f32 = 30.0;
        let w = c.measure(label, 13.0, Weight::Regular) + 42.0;
        let (x, y) = (WIDTH - PAD - 16.0 - w, y + (LOW - H) / 2.0);
        let r = Rect::from_xywh(x, y, w, H).unwrap();
        let open = self.menu == Some(menu);
        let bg = if open || self.hovered(&r) {
            t.hover
        } else {
            t.bg
        };
        c.fill_rrect(x, y, w, H, 8.0, bg);
        c.stroke_rrect(x + 0.5, y + 0.5, w - 1.0, H - 1.0, 8.0, t.border);
        c.text(
            label,
            x + 12.0,
            y + 19.5,
            13.0,
            Weight::Regular,
            t.text,
            None,
        );
        chevron(c, t, x + w - 16.0, y + H / 2.0, open);
        if open {
            self.menu_at = r;
        }
        self.regions.push((r, SettingsAction::Menu(menu)));
    }

    /// What is in a list: (chosen, label, action) each
    fn choices(&self, menu: Menu) -> Vec<(bool, String, SettingsAction)> {
        match menu {
            Menu::UploadLimit => {
                let now = self.status().and_then(|s| s.prefs.upload_limit_mbit);
                (UPLOAD_STEPS.into_iter())
                    .map(|m| {
                        let chosen = m == now.unwrap_or(0);
                        (chosen, limit_label(m), SettingsAction::UploadLimit(m))
                    })
                    .collect()
            }
            Menu::Theme => [ThemePref::System, ThemePref::Light, ThemePref::Dark]
                .map(|p| {
                    let chosen = p == self.theme;
                    (chosen, theme_label(p).into(), SettingsAction::Theme(p))
                })
                .into(),
            Menu::Lang => (LangPref::ALL.into_iter())
                .map(|p| (p == self.lang, p.label().into(), SettingsAction::Lang(p)))
                .collect(),
        }
    }

    /// The open list, over the page: under its button, or above that where
    /// the page (`page_h` tall) ends too soon
    fn menu_list(&mut self, c: &mut Canvas, t: &Theme, menu: Menu, page_h: f32) {
        const ITEM_H: f32 = 32.0;
        let choices = self.choices(menu);
        let widest = (choices.iter())
            .map(|(_, l, _)| c.measure(l, 13.0, Weight::Semibold))
            .fold(0.0, f32::max);
        let (w, h) = (widest + 64.0, choices.len() as f32 * ITEM_H + 8.0);
        let at = self.menu_at;
        let x = at.right() - w;
        let y = if at.bottom() + 4.0 + h + 8.0 <= page_h {
            at.bottom() + 4.0
        } else {
            at.top() - 8.0 - h
        };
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
        let card = Rect::from_xywh(x, y, w, h).unwrap();
        self.regions.push((card, SettingsAction::Menu(menu)));
        for (i, (chosen, label, action)) in choices.into_iter().enumerate() {
            let iy = y + 4.0 + i as f32 * ITEM_H;
            let r = Rect::from_xywh(x + 4.0, iy, w - 8.0, ITEM_H).unwrap();
            if self.hovered(&r) {
                c.fill_rrect(x + 4.0, iy, w - 8.0, ITEM_H, 7.0, t.hover);
            }
            let weight = if chosen {
                Weight::Semibold
            } else {
                Weight::Regular
            };
            c.text(&label, x + 16.0, iy + 20.5, 13.0, weight, t.text, None);
            if chosen {
                let (cx, cy) = (x + w - 22.0, iy + ITEM_H / 2.0);
                c.line((cx - 5.0, cy), (cx - 1.5, cy + 3.5), 1.8, t.accent);
                c.line((cx - 1.5, cy + 3.5), (cx + 5.0, cy - 3.5), 1.8, t.accent);
            }
            self.regions.push((r, action));
        }
    }

    /// How the app looks, its language, and new releases
    fn app(&mut self, c: &mut Canvas, t: &Theme, y: f32) {
        card(c, t, y, self.app_h());
        row(c, t, y, true, tr("Appearance"), None, SWITCH_W);
        self.picker(c, t, y, Menu::Theme, theme_label(self.theme));
        let y = y + LOW;
        row(c, t, y, false, tr("Language"), None, SWITCH_W);
        self.picker(c, t, y, Menu::Lang, self.lang.label());
        let y = y + LOW;
        let version = format!("retail {}", env!("CARGO_PKG_VERSION"));
        let s = match self.view.clone() {
            View::Status(s) => s,
            View::Offline => {
                let state = if self.daemon.restarting() {
                    tr("Restarting retail…")
                } else {
                    tr("retaild is not running")
                };
                return row(c, t, y, false, &version, Some((state, t.dim)), SWITCH_W);
            }
            View::Loading => {
                let state = Some((tr("Checking retaild…"), t.dim));
                return row(c, t, y, false, &version, state, SWITCH_W);
            }
        };
        let u = &s.update;
        let auto = tr("Install updates automatically");
        row(c, t, y, false, auto, None, SWITCH_W);
        let on = s.prefs.auto_update;
        let action = SettingsAction::AutoUpdate(!on);
        self.switch(c, t, y + LOW / 2.0, on, u.supported, action);
        self.version(c, t, u, &version, y + LOW);
    }

    /// The version, or what there is to say about a newer one, and a button
    fn version(&mut self, c: &mut Canvas, t: &Theme, u: &UpdateStatus, version: &str, y: f32) {
        let (ix, w) = (PAD + 16.0, WIDTH - 2.0 * PAD);
        let (line, sub, tone) = words::update(u);
        let news = u.available || u.installing || u.error.is_some();
        let (line, sub) = match (news, u.supported && u.latest.is_none()) {
            (true, _) => (line, sub),
            (_, true) => (version.to_string(), sub),
            (_, false) => (version.to_string(), line),
        };
        let color = match tone {
            words::Tone::Bad => t.red,
            _ if u.available && !u.installing => t.accent,
            _ => t.text,
        };
        let (label, style, action) = if u.available {
            let install = SettingsAction::InstallUpdate;
            (tr("Update now"), Style::Primary, install)
        } else {
            let label = if self.is_checking() {
                tr("Checking…")
            } else {
                tr("Check now")
            };
            (label, Style::Secondary, SettingsAction::CheckUpdate)
        };
        let bw = c.measure(label, 13.0, Weight::Semibold) + 28.0;
        c.hline(ix, WIDTH - PAD - 16.0, y, t.border);
        let room = w - 48.0 - bw;
        for (text, y, px, color) in [
            (&line, y + 27.0, 13.5, color),
            (&sub, y + 45.0, 11.5, t.dim),
        ] {
            c.text(text, ix, y, px, Weight::Regular, color, Some(room));
        }
        if let Some(stage) = u.installing.then_some(u.stage).flatten() {
            let done = words::stage_fraction(stage, u.done_bytes, u.total_bytes);
            crate::ui::progress_bar(c, t, ix, y + 53.0, room, done);
        }
        if u.supported {
            let enabled = !self.is_checking() && !u.installing;
            let x = WIDTH - PAD - 16.0 - bw;
            self.button(c, t, label, x, y + 16.0, bw, style, enabled, action);
        }
    }

    /// What makes connections better
    fn quality(&mut self, c: &mut Canvas, t: &Theme, s: &StatusResponse, y: f32) {
        card(c, t, y, QUALITY_H);
        let about = Some((words::smoother_streaming(), t.dim));
        row(c, t, y, true, tr("Smoother streaming"), about, SWITCH_W);
        let on = s.prefs.steady_wifi;
        let action = SettingsAction::SteadyWifi(!on);
        self.switch(c, t, y + TALL / 2.0, on, true, action);

        let y = y + TALL;
        let on = s.prefs.open_router_port;
        let (about, color) = match s.router_port.as_ref().filter(|_| on) {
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
        let about = Some((about.as_str(), color));
        row(c, t, y, false, tr("Open a router port"), about, SWITCH_W);
        let action = SettingsAction::OpenRouterPort(!on);
        self.switch(c, t, y + TALL / 2.0, on, true, action);

        let y = y + TALL;
        row(c, t, y, false, tr("Upload limit"), None, 150.0);
        let label = limit_label(s.prefs.upload_limit_mbit.unwrap_or(0));
        self.picker(c, t, y, Menu::UploadLimit, &label);
    }

    /// What other devices may do with this one
    fn allow(&mut self, c: &mut Canvas, t: &Theme, s: &StatusResponse, y: f32) {
        card(c, t, y, self.allow_h());
        let rows = self.allowed(s);
        let last_ssh = (rows.iter()).rposition(|(w, _)| matches!(w, Allow::Ssh | Allow::SshOwn));
        let mut y = y;
        for (i, (what, on)) in rows.into_iter().enumerate() {
            let ssh = self.ssh().map(words::ssh).unwrap_or_default();
            let (name, about, action) = match what {
                Allow::Files => (
                    tr("Always accept files"),
                    tr("Those from my devices are saved without asking."),
                    SettingsAction::TakeOwnFiles(!on),
                ),
                Allow::Ssh => (
                    tr("Receive terminals (SSH)"),
                    ssh.as_str(),
                    SettingsAction::Ssh(!on),
                ),
                Allow::SshOwn => (
                    tr("Always allow SSH from my devices"),
                    tr("Each is asked about only the first time."),
                    SettingsAction::SshAlwaysOwn(!on),
                ),
                Allow::Exit => (
                    tr("Offer as exit node"),
                    tr("Other devices can reach the internet through this one."),
                    SettingsAction::AdvertiseExit(!on),
                ),
                Allow::Relay => (
                    tr("Relay for others"),
                    tr("Devices that cannot connect directly go through this one."),
                    SettingsAction::RelayForOthers(!on),
                ),
            };
            row(c, t, y, i == 0, name, Some((about, t.dim)), SWITCH_W);
            self.switch(c, t, y + TALL / 2.0, on, true, action);
            y += TALL;
            if last_ssh == Some(i) && !self.ssh_lines.is_empty() {
                for (i, (first, line)) in self.ssh_lines.iter().enumerate() {
                    let color = if *first { t.red } else { t.dim };
                    let (x, y0) = (PAD + 16.0, y + 8.0 + i as f32 * 16.0);
                    c.text(line, x, y0, 12.0, Weight::Regular, color, None);
                }
                y += self.ssh_error_h();
            }
        }
    }

    /// A switch at the right of a card, around `cy`
    fn switch(
        &mut self,
        c: &mut Canvas,
        t: &Theme,
        cy: f32,
        on: bool,
        enabled: bool,
        action: SettingsAction,
    ) {
        let (w, h) = (42.0, 24.0);
        let (x, y) = (WIDTH - PAD - 16.0 - w, cy - h / 2.0);
        let r = Rect::from_xywh(x - 6.0, y - 6.0, w + 12.0, h + 12.0).unwrap();
        let track = if on { t.accent } else { t.gray };
        let track = if !enabled {
            with_alpha(track, 0.5)
        } else if self.hovered(&r) {
            shade(track, if self.dark { 1.12 } else { 0.92 })
        } else {
            track
        };
        c.fill_rrect(x, y, w, h, h / 2.0, track);
        let kx = if on { x + w - h / 2.0 } else { x + h / 2.0 };
        c.circle(kx, cy, h / 2.0 - 3.0, t.knob);
        if enabled {
            self.regions.push((r, action));
        }
    }

    /// This device and its server in a line; a click shows their addresses
    /// and the ways out
    fn account(&mut self, c: &mut Canvas, t: &Theme, s: &StatusResponse, y: f32) {
        let (x, w) = (PAD + 16.0, WIDTH - 2.0 * PAD - 32.0);
        let head = Rect::from_xywh(PAD, y, WIDTH - 2.0 * PAD, TALL).unwrap();
        if self.hovered(&head) {
            c.fill_rrect(PAD, y, head.width(), TALL, 12.0, t.hover);
        }
        let name = s.self_node.as_ref().map_or("—", |me| &me.hostname);
        let server = server_label(s.server.as_deref().unwrap_or("—"));
        let state = match s.state {
            BackendState::Running if s.control_connected => {
                trf("{server} · connected", &[("server", &server)])
            }
            BackendState::Running => format!("{server} · {}", tr("Not connected")),
            _ => format!("{server} · {}", tr("Disconnected")),
        };
        row(c, t, y, true, name, Some((&state, t.dim)), 72.0);
        let cx = WIDTH - PAD - 24.0;
        chevron(c, t, cx, y + TALL / 2.0, self.account_open);
        self.regions.push((head, SettingsAction::FoldAccount));
        if !self.account_open {
            return;
        }

        let y = y + TALL;
        c.hline(x, x + w, y, t.border);
        let address = s.server.as_deref().unwrap_or("—");
        label_value(c, t, tr("Server address"), address, x, y + 8.0, w);
        let ip = (s.self_node.as_ref()).map_or("—".into(), |me| me.ip.to_string());
        label_value(c, t, tr("This device"), &ip, x, y + 58.0, w);

        let by = y + 8.0 + 2.0 * 50.0 + 8.0;
        let change = tr("Change server");
        let change_w = c.measure(change, 13.0, Weight::Semibold) + 32.0;
        let action = SettingsAction::StartChange;
        self.button(
            c,
            t,
            change,
            x,
            by,
            change_w,
            Style::Secondary,
            true,
            action,
        );
        let (label, style) = if self.logout_armed() {
            (tr("Click again to log out"), Style::Danger)
        } else if self.is_busy() {
            (tr("Logging out…"), Style::Secondary)
        } else {
            (tr("Log out"), Style::Secondary)
        };
        let lw = c.measure(label, 13.0, Weight::Semibold) + 32.0;
        let (lx, idle) = (x + w - lw, !self.is_busy());
        self.button(c, t, label, lx, by, lw, style, idle, SettingsAction::Logout);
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
}

/// What this device lets others do
#[derive(Clone, Copy, PartialEq)]
enum Allow {
    Files,
    Ssh,
    /// Under the one before: one's own come in unasked
    SshOwn,
    Exit,
    Relay,
}

fn card(c: &mut Canvas, t: &Theme, y: f32, h: f32) {
    c.fill_rrect(PAD, y, WIDTH - 2.0 * PAD, h, 12.0, t.surface);
}

/// What a row of a card says: a name, and a line about it if it needs one.
/// `beside` is what the row has besides its text.
fn row(
    c: &mut Canvas,
    t: &Theme,
    y: f32,
    first: bool,
    name: &str,
    about: Option<(&str, Color)>,
    beside: f32,
) {
    let ix = PAD + 16.0;
    if !first {
        c.hline(ix, WIDTH - PAD - 16.0, y, t.border);
    }
    let width = WIDTH - 2.0 * PAD - beside;
    let name_y = if about.is_some() { 25.0 } else { 29.0 };
    let name = Some((name, name_y, 13.5, t.text));
    let about = about.map(|(about, color)| (about, 43.0, 11.5, color));
    for (text, dy, px, color) in name.into_iter().chain(about) {
        let px = fit(px, width, |px| c.measure(text, px, Weight::Regular));
        c.text(text, ix, y + dy, px, Weight::Regular, color, Some(width));
    }
}

/// Points down, or up at what it opened
fn chevron(c: &mut Canvas, t: &Theme, cx: f32, cy: f32, open: bool) {
    let (dx, dy) = (4.5, if open { -2.25 } else { 2.25 });
    c.line((cx - dx, cy - dy), (cx, cy + dy), 1.6, t.dim);
    c.line((cx, cy + dy), (cx + dx, cy - dy), 1.6, t.dim);
}

fn limit_label(mbit: u32) -> String {
    match mbit {
        0 => tr("None").into(),
        n => format!("{n} Mbit/s"),
    }
}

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

    /// A line that is too long ends in dots, and most of these say who gets in
    #[test]
    fn the_rows_fit() {
        let fonts = Fonts::load().unwrap();
        let mut long = Vec::new();
        for (en, px) in [
            ("Receive terminals (SSH)", 13.5),
            ("Other devices can then ask for one here.", 11.5),
            ("They open as {account}. New devices are asked about.", 11.5),
            ("Always allow SSH from my devices", 13.5),
            ("Each is asked about only the first time.", 11.5),
            ("Always accept files", 13.5),
            ("Those from my devices are saved without asking.", 11.5),
            ("Offer as exit node", 13.5),
            (
                "Other devices can reach the internet through this one.",
                11.5,
            ),
            ("Relay for others", 13.5),
            (
                "Devices that cannot connect directly go through this one.",
                11.5,
            ),
            (
                "Devices elsewhere connect directly, not via the relay.",
                11.5,
            ),
            ("Install updates automatically", 13.5),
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

    fn showing(state: serde_json::Value) -> Settings {
        let mut s = Settings::new(false, ThemePref::Light, LangPref::En);
        s.view = View::Status(Box::new(serde_json::from_value(state).unwrap()));
        s
    }

    fn drawn(s: &mut Settings, fonts: &Fonts) {
        let mut pix = Pixmap::new(WIDTH as u32, s.height() as u32).unwrap();
        s.render(fonts, &mut pix, 1.0);
    }

    fn at(s: &Settings, action: &SettingsAction) -> Rect {
        let found = s.regions.iter().find(|(_, a)| a == action);
        found.unwrap_or_else(|| panic!("no {action:?}")).0
    }

    /// Every setting is still there, each inside the page, and none over another
    #[test]
    fn every_setting_can_be_reached() {
        let fonts = Fonts::load().unwrap();
        let mut s = showing(serde_json::json!({
            "state": "running", "control_connected": true, "peers": [],
            "server": "https://vpn.example.com", "ssh": {"on": true},
            "update": {
                "current": "1.0.0", "available": false, "installing": false, "supported": true,
            },
        }));
        drawn(&mut s, &fonts);
        let folded = s.height();
        assert!(!s.regions.iter().any(|(_, a)| *a == SettingsAction::Logout));
        s.account_open = true;
        drawn(&mut s, &fonts);
        assert_eq!(s.height(), folded + ACCOUNT_H);
        let all = [
            SettingsAction::StartChange,
            SettingsAction::Logout,
            SettingsAction::SteadyWifi(true),
            SettingsAction::OpenRouterPort(true),
            SettingsAction::Menu(Menu::UploadLimit),
            SettingsAction::TakeOwnFiles(true),
            SettingsAction::Ssh(false),
            SettingsAction::SshAlwaysOwn(true),
            SettingsAction::AdvertiseExit(true),
            SettingsAction::RelayForOthers(true),
            SettingsAction::Menu(Menu::Theme),
            SettingsAction::Menu(Menu::Lang),
            SettingsAction::AutoUpdate(true),
            SettingsAction::CheckUpdate,
        ];
        let mut above = 0.0;
        for action in &all {
            let r = at(&s, action);
            let (x, y) = ((r.left() + r.right()) / 2.0, (r.top() + r.bottom()) / 2.0);
            assert_eq!(s.action_at(x, y).as_ref(), Some(action));
            // The two buttons to leave a server are side by side
            assert!(y >= above && r.bottom() < s.height(), "{action:?}");
            above = y;
        }
    }

    #[test]
    fn a_list_stays_on_the_page_and_chooses() {
        let fonts = Fonts::load().unwrap();
        let mut s = showing(serde_json::json!({
            "state": "running", "control_connected": true, "peers": [],
        }));
        for (menu, n) in [
            (Menu::UploadLimit, UPLOAD_STEPS.len()),
            (Menu::Theme, 3),
            (Menu::Lang, LangPref::ALL.len()),
        ] {
            s.menu = Some(menu);
            drawn(&mut s, &fonts);
            let list = &s.regions[s.regions.len() - n - 1..];
            assert_eq!(list[0].1, SettingsAction::Menu(menu));
            let card = list[0].0;
            assert!(card.top() > 0.0 && card.bottom() < s.height(), "{menu:?}");
            for (r, action) in list[1..].iter().cloned() {
                assert_eq!(s.action_at(r.left() + 9.0, r.top() + 9.0), Some(action));
            }
        }
    }
}
