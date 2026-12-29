//! The settings, as a page of the window: the networks this device is in,
//! what it does for others, how the app looks, usage, and updates. The tray
//! app has the same in a small window of its own; both keep what they share
//! in one file (`retail_client::config`).

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, AppContext, Context, Entity, EventEmitter, FontWeight, InteractiveElement,
    IntoElement, ParentElement, Render, SharedString, StatefulInteractiveElement, Styled,
    Subscription, Window, div, prelude::FluentBuilder, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::menu::{DropdownMenu, PopupMenuItem};
use gpui_component::progress::Progress;
use gpui_component::scroll::ScrollableElement;
use gpui_component::switch::Switch;
use gpui_component::theme::ActiveTheme;
use gpui_component::{Disableable, IconName, Sizable};
use retail_client::config::{Config, ThemePref};
use retail_client::i18n::{LangPref, tr, trf};
use retail_client::local::{self, Failure};
use retail_client::single::{self, Ask};
use retail_client::trust;
use retail_client::words::{self, bytes, duration};
use retail_proto::Key;
use retail_proto::api::{
    BackendState, PortState, PrefsRequest, SavedServer, ServerSelect, SshAccess, SshAction,
    SshAnswer, SshDevice, SshDeviceRequest, SshKnown, SshRequest, SshSession, SshStatus,
    SshUnavailable, StatusResponse, TrustAction, TrustAsk, TrustRequest, TrustStatus, UpRequest,
};

use crate::server::{
    ARMED, Back, LABEL, Said, cell, choices, notice, panel, row, table, title, two_lines,
};
use crate::view::{Colors, api, dot, full_error, prose, side_button};

/// Joining asks the server, and looking for updates GitHub, which may be slow
const WAIT: Duration = Duration::from_secs(70);
/// How long the answers to a request do nothing after the page has moved: a
/// click under way then was meant for something else.
/// In tests, which end it themselves, longer than any machine takes to draw.
const SETTLE: Duration = Duration::from_millis(if cfg!(test) { 600_000 } else { 700 });
/// The upload limits offered, in Mbit/s (0: none)
const UPLOAD: [u32; 9] = [0, 5, 10, 20, 50, 100, 200, 500, 1000];

/// The theme or the language was changed
pub struct Look;

/// Something was changed that a new status tells
pub struct Changed(pub StatusResponse);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Part {
    Connection,
    Device,
    Trust,
    Ssh,
    General,
    Usage,
    About,
}

pub struct Settings {
    status: Option<StatusResponse>,
    part: Part,
    /// The form for joining another network is open
    adding: bool,
    /// A change was sent and has not been answered
    busy: bool,
    /// The release list is being asked for
    checking: bool,
    /// The network whose removal waits for its second click
    armed: Option<(String, Instant)>,
    /// Why joining failed, and maybe what to do
    failed: Option<Failure>,
    /// The full error under it is unfolded
    full_error: bool,
    /// Something is being allowed for terminals and has not been answered.
    /// What takes it away again waits for nothing.
    allowing: bool,
    /// Why the last change for terminals failed
    ssh_failed: Option<String>,
    /// What the terminals' page showed above and among its buttons, and when
    /// those begin to work after they moved
    shape: Shape,
    settled: Settled,
    invite: Entity<InputState>,
    key: Entity<InputState>,
    name: Entity<InputState>,
    theme: ThemePref,
    lang: LangPref,
    /// `Config::own_files_from`
    own_files_from: BTreeSet<String>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Default, PartialEq)]
struct Shape {
    on: bool,
    mine: bool,
    failed: bool,
    /// Requests say something else with it
    own: bool,
    /// The requests: one that comes again looks the same
    asking: Vec<(Key, String, bool, Option<String>)>,
    open: Vec<u64>,
    devices: Vec<Key>,
    /// What the server changed and waits, or was refused
    trust: Vec<(Key, TrustAsk)>,
}

impl Shape {
    /// Whether any button may be where another was. With less on it a page
    /// that is scrolled to its end moves down as a whole.
    fn moved(&self, before: &Shape) -> bool {
        let others = |s: &Shape| (s.on, s.mine, s.failed, s.own);
        others(self) != others(before)
            || self.asking != before.asking
            || self.trust != before.trust
            || self.open.len() < before.open.len()
            || self.devices.len() < before.devices.len()
    }
}

/// From when on the buttons on the terminals' page do something, after they
/// have moved. A script may open and close terminals all the time, which is not
/// to keep the others from being answered or blocked.
struct Settled {
    all: Instant,
    /// As in `Shape::open`
    open: Vec<Instant>,
    devices: Instant,
}

impl Settled {
    /// Whether any of the page's parts begins to wait now
    fn moved(&mut self, now: &Shape, before: &Shape, all: bool) -> bool {
        let then = Instant::now() + SETTLE;
        if all || now.moved(before) {
            self.all = then;
        }
        let one = |(i, id): (usize, &u64)| match before.open.get(i) == Some(id) {
            true => self.open[i],
            false => then,
        };
        self.open = now.open.iter().enumerate().map(one).collect();
        // Below the terminals
        if now.open.len() != before.open.len() || now.devices != before.devices {
            self.devices = then;
        }
        self.all == then || self.devices == then || self.open.contains(&then)
    }

    fn waits(&self) -> bool {
        Instant::now() < self.all
    }

    fn terminal_waits(&self, i: usize) -> bool {
        self.waits() || self.open.get(i).is_some_and(|at| Instant::now() < *at)
    }

    fn devices_wait(&self) -> bool {
        self.waits() || Instant::now() < self.devices
    }
}

impl EventEmitter<Said> for Settings {}
impl EventEmitter<Back> for Settings {}
impl EventEmitter<Look> for Settings {}
impl EventEmitter<Changed> for Settings {}

impl Settings {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let invite = cx.new(|cx| InputState::new(window, cx).placeholder("retail1.…"));
        let key = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("rtl-auth-…")
                .masked(true)
        });
        let name = cx.new(|cx| InputState::new(window, cx));
        let subscriptions = [&invite, &key, &name]
            .map(|input| {
                cx.subscribe(input, |this, _, e: &InputEvent, cx| match e {
                    InputEvent::Change => {
                        this.failed = None;
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => this.join(cx),
                    _ => {}
                })
            })
            .into();
        let config = Config::load();
        Settings {
            status: None,
            part: Part::Connection,
            adding: false,
            busy: false,
            checking: false,
            armed: None,
            failed: None,
            full_error: false,
            allowing: false,
            ssh_failed: None,
            shape: Shape::default(),
            settled: Settled {
                all: Instant::now(),
                open: Vec::new(),
                devices: Instant::now(),
            },
            invite,
            key,
            name,
            theme: config.theme,
            lang: config.language,
            own_files_from: config.own_files_from,
            _subscriptions: subscriptions,
        }
    }

    pub fn on_status(&mut self, s: StatusResponse, cx: &mut Context<Self>) {
        self.status = Some(s);
        if !self.has(self.part) {
            self.part = Part::Connection;
        }
        self.settle(false, cx);
        cx.notify();
    }

    /// After anything that may have moved the buttons on the terminals' page
    fn settle(&mut self, moved: bool, cx: &mut Context<Self>) {
        let mut shape = self.ssh().map_or(Shape::default(), |s| Shape {
            on: s.on,
            mine: Self::is_mine(s),
            failed: self.ssh_failed.is_some(),
            own: s.always_own,
            asking: (s.requests.iter())
                .map(|r| {
                    let more = r.renamed || r.guest;
                    (r.node_key, r.name.clone(), more, r.code.clone())
                })
                .collect(),
            open: s.sessions.iter().map(|t| t.id).collect(),
            devices: s.devices.iter().map(|d| d.node_key).collect(),
            ..Shape::default()
        });
        if let Some(t) = self.trust() {
            let all = t.requests.iter().chain(&t.refused);
            shape.trust = all.map(|r| (r.node_key, r.ask)).collect();
            shape.failed = self.ssh_failed.is_some();
        }
        let before = std::mem::replace(&mut self.shape, shape);
        if !self.settled.moved(&self.shape, &before, moved) {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SETTLE).await;
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
    }

    /// To the devices that want a terminal here
    pub fn show_terminals(&mut self, cx: &mut Context<Self>) {
        if self.has(Part::Ssh) {
            self.part = Part::Ssh;
            self.settle(true, cx);
            cx.notify();
        }
    }

    /// To what the server changed
    pub fn show_trust(&mut self, cx: &mut Context<Self>) {
        if self.has(Part::Trust) {
            self.part = Part::Trust;
            self.settle(true, cx);
            cx.notify();
        }
    }

    /// Whether terminals open in the account this app runs in, which is then
    /// the one that may allow them
    fn is_mine(ssh: &SshStatus) -> bool {
        local::is_mine(ssh)
    }

    /// The page opens: with the form in place while this device is in no
    /// network
    pub fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let config = Config::load();
        (self.theme, self.lang) = (config.theme, config.language);
        self.own_files_from = config.own_files_from;
        self.clear(window, cx);
        if self.shows_form() {
            self.invite.update(cx, |i, cx| i.focus(window, cx));
        }
    }

    /// No code stays behind in the form
    fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.adding = false;
        self.failed = None;
        self.ssh_failed = None;
        self.armed = None;
        for input in [&self.invite, &self.key] {
            input.update(cx, |i, cx| i.set_value("", window, cx));
        }
        let name = self
            .status
            .as_ref()
            .and_then(|s| s.self_node.as_ref())
            .map_or(String::new(), |me| me.hostname.clone());
        self.name.update(cx, |i, cx| i.set_value(name, window, cx));
        cx.notify();
    }

    /// The page is left: as when it was first opened
    pub fn leave(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear(window, cx);
        self.part = Part::Connection;
    }

    fn servers(&self) -> &[SavedServer] {
        self.status.as_ref().map_or(&[], |s| &s.servers)
    }

    fn logged_in(&self) -> bool {
        self.status
            .as_ref()
            .is_some_and(|s| s.state != BackendState::NeedsLogin)
    }

    /// Some parts are only for a device in a network, and terminals only for
    /// the systems they open on
    fn has(&self, part: Part) -> bool {
        match part {
            Part::Device => self.logged_in(),
            // Only while there is something to decide, or to change one's
            // mind about
            Part::Trust => {
                self.logged_in()
                    && (self.trust()).is_some_and(|t| t.requests.len() + t.refused.len() > 0)
            }
            Part::Ssh => self.logged_in() && self.ssh().is_some(),
            _ => true,
        }
    }

    fn trust(&self) -> Option<&TrustStatus> {
        self.status.as_ref()?.trust.as_ref()
    }

    fn ssh(&self) -> Option<&SshStatus> {
        let ssh = self.status.as_ref()?.ssh.as_ref()?;
        (ssh.unavailable != Some(SshUnavailable::System)).then_some(ssh)
    }

    fn shows_form(&self) -> bool {
        self.adding || (!self.logged_in() && self.servers().is_empty())
    }

    /// Has retaild do something; `then` gets how it went
    fn ask(
        &mut self,
        path: impl Into<String>,
        body: impl serde::Serialize,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Result<&StatusResponse, Failure>, &mut Context<Self>) + 'static,
    ) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.post(path.into(), body, cx, |this, r, cx| {
            this.busy = false;
            then(this, r, cx);
        });
    }

    fn post(
        &mut self,
        path: String,
        body: impl serde::Serialize,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Result<&StatusResponse, Failure>, &mut Context<Self>) + 'static,
    ) {
        cx.notify();
        let body = serde_json::to_string(&body).unwrap_or_default();
        cx.spawn(async move |this, cx| {
            let answer = cx
                .background_executor()
                .spawn(async move {
                    if path.starts_with("/ssh/") {
                        return Ok(retail_client::access::post(api(), &path, &body, WAIT)?);
                    }
                    local::try_call::<StatusResponse>(api(), "POST", &path, Some(&body), WAIT)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match answer {
                    Ok(s) => {
                        then(this, Ok(&s), cx);
                        cx.emit(Changed(s));
                    }
                    Err(e) => then(this, Err(e), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The same about terminals. What `allows` nothing is sent whatever else
    /// is under way.
    fn ask_ssh(
        &mut self,
        path: impl Into<String>,
        body: impl serde::Serialize,
        allows: bool,
        cx: &mut Context<Self>,
    ) {
        if allows && std::mem::replace(&mut self.allowing, true) {
            return;
        }
        self.ssh_failed = None;
        self.settle(false, cx);
        self.post(path.into(), body, cx, move |this, r, cx| {
            if allows {
                this.allowing = false;
            }
            match r {
                Err(e) if this.part == Part::Ssh => {
                    this.ssh_failed = Some(e.text);
                    this.settle(false, cx);
                }
                r => said(r, None, cx),
            }
        });
    }

    /// Decides about something the server changed
    fn tell_trust(&mut self, action: TrustAction, cx: &mut Context<Self>) {
        let allows = matches!(action, TrustAction::Answer { on: true, .. });
        if allows && std::mem::replace(&mut self.allowing, true) {
            return;
        }
        self.ssh_failed = None;
        self.settle(false, cx);
        self.post("/trust".into(), action, cx, move |this, r, cx| {
            if allows {
                this.allowing = false;
            }
            if let Err(e) = r {
                if this.part != Part::Trust {
                    return cx.emit(Said(e.text, true));
                }
                this.ssh_failed = Some(e.text);
                this.settle(false, cx);
            }
        });
    }

    fn prefs(&mut self, prefs: PrefsRequest, cx: &mut Context<Self>) {
        self.ask("/prefs", prefs, cx, |_, r, cx| said(r, None, cx));
    }

    fn ssh_access(&mut self, access: SshAccess, cx: &mut Context<Self>) {
        let allows = access.on == Some(true) || access.always_own == Some(true);
        self.ask_ssh("/ssh/access", access, allows, cx);
    }

    fn ssh_device(&mut self, device: Key, action: SshAction, cx: &mut Context<Self>) {
        let device = device.to_base64();
        let req = SshDeviceRequest { device, action };
        self.ask_ssh("/ssh/devices", req, action == SshAction::Allow, cx);
    }

    /// A server's address needs its auth key as well, an invite code nothing
    fn with_key(&self, cx: &Context<Self>) -> bool {
        let first = self.invite.read(cx).value();
        let first = first.trim();
        first.starts_with("https://") || first.starts_with("http://")
    }

    /// Joins with what is in the form
    fn join(&mut self, cx: &mut Context<Self>) {
        if !self.shows_form() {
            return;
        }
        let text = |i: &Entity<InputState>| i.read(cx).value().trim().to_string();
        let (first, key, name) = (text(&self.invite), text(&self.key), text(&self.name));
        let hostname = (!name.is_empty()).then_some(name);
        let up = if first.starts_with("retail1.") {
            UpRequest {
                server: String::new(),
                auth_key: None,
                hostname,
                invite: Some(first),
            }
        } else if !self.with_key(cx) {
            self.failed = Some(
                tr("Paste an invite code (retail1.…) or a server address starting with https://")
                    .to_string()
                    .into(),
            );
            return cx.notify();
        } else if key.is_empty() {
            self.failed = Some(tr("Enter the auth key from the server").to_string().into());
            return cx.notify();
        } else {
            UpRequest {
                server: first.trim_end_matches('/').to_string(),
                auth_key: Some(key),
                hostname,
                invite: None,
            }
        };
        self.failed = None;
        self.ask("/up", up, cx, |this, r, cx| match r {
            Ok(s) => {
                connected(s, cx);
                this.adding = false;
                // To the devices, which is what joining was for
                cx.emit(Back);
            }
            // Under the form, which stays as it was
            Err(e) => this.fail(e, cx),
        });
    }

    pub fn fail(&mut self, e: Failure, cx: &mut Context<Self>) {
        self.failed = Some(e);
        self.full_error = false;
        cx.notify();
    }

    fn switch(&mut self, server: String, cx: &mut Context<Self>) {
        self.ask(
            "/servers/switch",
            ServerSelect { server },
            cx,
            |_, r, cx| match r {
                Ok(s) => connected(s, cx),
                Err(e) => said(Err(e), None, cx),
            },
        );
    }

    fn is_armed(&self, server: &str) -> bool {
        self.armed
            .as_ref()
            .is_some_and(|(s, at)| s == server && at.elapsed() < ARMED)
    }

    /// Leaves a network for good; the first click only asks for another
    fn forget(&mut self, server: SavedServer, cx: &mut Context<Self>) {
        if !self.is_armed(&server.server) {
            self.armed = Some((server.server, Instant::now()));
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(ARMED).await;
                let _ = this.update(cx, |_, cx| cx.notify());
            })
            .detach();
            return cx.notify();
        }
        self.armed = None;
        if server.current {
            let done = tr("Logged out. This device's keys were deleted.");
            self.ask("/logout", serde_json::json!({}), cx, move |_, r, cx| {
                said(r, Some(done), cx)
            });
        } else {
            let body = ServerSelect {
                server: server.server,
            };
            let done = tr("Removed from the list.");
            self.ask("/servers/forget", body, cx, move |_, r, cx| {
                said(r, Some(done), cx)
            });
        }
    }

    fn check(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.checking = true;
        self.ask("/update/check", serde_json::json!({}), cx, |this, r, cx| {
            this.checking = false;
            // The page says what was found
            said(r, None, cx);
        });
    }

    fn install(&mut self, cx: &mut Context<Self>) {
        self.ask("/update/install", serde_json::json!({}), cx, |_, r, cx| {
            said(r, None, cx)
        });
    }

    /// Saves how the app looks, for the tray app too
    fn look(&mut self, theme: ThemePref, lang: LangPref, cx: &mut Context<Self>) {
        (self.theme, self.lang) = (theme, lang);
        self.keep(|c| (c.theme, c.language) = (theme, lang));
        cx.emit(Look);
        cx.notify();
    }

    /// Changes the file shared with the tray app, and tells that one
    fn keep(&self, change: impl FnOnce(&mut Config)) {
        // Tests leave the user's file alone
        if !cfg!(test) {
            Config::change(change);
            single::ask("retail-tray", Ask::Look);
        }
    }

    /// The tray app takes the files, also while this app is closed
    fn take_own_files(&mut self, on: bool, cx: &mut Context<Self>) {
        let Some(server) = self.status.as_ref().and_then(|s| s.server.clone()) else {
            return;
        };
        if on {
            self.own_files_from.insert(server.clone());
        } else {
            self.own_files_from.remove(&server);
        }
        self.keep(|c| c.take_own_files(&server, on));
        cx.notify();
    }

    /// As last saved, maybe by the tray app
    pub fn follow_own_files(&mut self, from: BTreeSet<String>, cx: &mut Context<Self>) {
        self.own_files_from = from;
        cx.notify();
    }

    /// Whether this network's own devices are taken files from unasked
    pub fn takes_own_files(&self) -> bool {
        let server = self.status.as_ref().and_then(|s| s.server.as_ref());
        server.is_some_and(|s| self.own_files_from.contains(s))
    }

    /// The theme and language as they are chosen here
    pub fn look_now(&self) -> (ThemePref, LangPref) {
        (self.theme, self.lang)
    }

    // --- Drawing ---

    fn sidebar(&self, c: Colors, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let update = self.status.as_ref().is_some_and(|s| s.update.available);
        let asking = self.status.as_ref().is_some_and(asks_for_terminal);
        let waiting = self.status.as_ref().is_some_and(trust::asks);
        let parts = [
            (Part::Connection, IconName::Globe, tr("Connection")),
            (Part::Device, IconName::HardDrive, tr("This device")),
            (Part::Trust, IconName::CircleCheck, tr("Server changes")),
            (Part::Ssh, IconName::SquareTerminal, "SSH"),
            (Part::General, IconName::Palette, tr("General")),
            (Part::Usage, IconName::ChartPie, tr("Usage")),
            (Part::About, IconName::Info, tr("About")),
        ];
        let rows = parts
            .into_iter()
            .filter(|p| self.has(p.0))
            .map(|(part, icon, label)| {
                side_button(label, icon, label, c)
                    .debug_selector(move || format!("set-{part:?}"))
                    .when(self.part == part, |d| d.bg(c.accent.opacity(0.14)))
                    .when(
                        match part {
                            Part::About => update,
                            Part::Ssh => asking,
                            Part::Trust => waiting,
                            _ => false,
                        },
                        |d| d.child(div().flex_1()).child(dot(c.accent)),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.part = part;
                        this.armed = None;
                        this.ssh_failed = None;
                        this.settle(true, cx);
                        cx.notify();
                    }))
            })
            .collect::<Vec<_>>();
        div()
            .flex()
            .flex_col()
            .w(px(200.))
            .flex_none()
            .h_full()
            .p_2()
            .gap_1()
            .bg(c.surface)
            .border_r_1()
            .border_color(c.border)
            .child(
                side_button("back", IconName::ArrowLeft, tr("Back"), c)
                    .debug_selector(|| "set-back".into())
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(Back))),
            )
            .child(
                div()
                    .px_2()
                    .py_2()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(tr("Settings")),
            )
            .children(rows)
    }

    fn connection(&self, c: Colors, cx: &mut Context<Self>) -> Vec<AnyElement> {
        if self.shows_form() {
            return vec![
                title(tr("Join a network"), None, c).into_any_element(),
                self.form(c, cx),
            ];
        }
        let rows = self
            .servers()
            .iter()
            .enumerate()
            .map(|(i, s)| self.server(i, s, c, cx))
            .collect();
        let add = Button::new("add-server")
            .debug_selector(|| "add-server".into())
            .primary()
            .icon(IconName::Plus)
            .label(tr("Join a network"))
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| {
                this.clear(window, cx);
                this.adding = true;
                this.invite.update(cx, |i, cx| i.focus(window, cx));
            }));
        vec![
            title(tr("Connection"), None, c)
                .child(add)
                .into_any_element(),
            table([], rows, c),
        ]
    }

    fn server(&self, i: usize, s: &SavedServer, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let ip = s.ip.map(|ip| ip.to_string()).unwrap_or_default();
        let sub = match s.current {
            true => format!("{} · {ip}", tr("Current")),
            false => ip,
        };
        let to = s.server.clone();
        let gone = s.clone();
        let leave = Button::new(("forget", i))
            .debug_selector(move || format!("forget-{i}"))
            .disabled(self.busy)
            .on_click(cx.listener(move |this, _, _, cx| this.forget(gone.clone(), cx)));
        let leave = match (self.is_armed(&s.server), s.current) {
            (true, true) => leave.danger().label(tr("Click again to log out")),
            (true, false) => leave.danger().label(tr("Click again to remove")),
            (false, true) => leave.outline().label(tr("Log out")),
            (false, false) => leave.ghost().label(tr("Remove from list")),
        };
        row(c)
            .py_3()
            .child(dot(if s.current { c.accent } else { c.gray }))
            .child(two_lines(words::server_label(&s.server), sub, c))
            .child(leave)
            .when(!s.current, |d| {
                d.child(
                    Button::new(("switch", i))
                        .outline()
                        .label(tr("Switch"))
                        .disabled(self.busy)
                        .on_click(cx.listener(move |this, _, _, cx| this.switch(to.clone(), cx))),
                )
            })
            .into_any_element()
    }

    fn form(&self, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let with_key = self.with_key(cx);
        let field = |label: &'static str, input: Input| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_sm().text_color(c.dim).child(label))
                .child(input)
        };
        let hint = if with_key {
            tr("Joining with the server's auth key instead of an invite code.")
        } else {
            tr("From the network's administrator. It starts with retail1.")
        };
        // Back to the list, if there is one
        let cancel = self.logged_in() || !self.servers().is_empty();
        let empty = self.invite.read(cx).value().trim().is_empty();
        div()
            .debug_selector(|| "join-form".into())
            .max_w(px(480.))
            .flex()
            .flex_col()
            .gap_4()
            .child(
                field(
                    if with_key {
                        tr("Server address")
                    } else {
                        tr("Invite code")
                    },
                    Input::new(&self.invite).cleanable(true),
                )
                .child(prose(hint).text_xs().text_color(c.dim)),
            )
            .when(with_key, |d| {
                d.child(field(tr("Auth key"), Input::new(&self.key)))
            })
            .child(field(tr("Device name (optional)"), Input::new(&self.name)))
            .children(self.failed.clone().map(|e| {
                let open = self.full_error;
                let fold = cx.listener(|this, _, _, cx| {
                    this.full_error = !this.full_error;
                    cx.notify();
                });
                (notice(e.text, c.red)).children(e.detail.map(|d| full_error(d, open, c, fold)))
            }))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("join")
                            .debug_selector(|| "join".into())
                            .primary()
                            .label(if self.busy {
                                tr("Connecting…")
                            } else {
                                tr("Join")
                            })
                            .loading(self.busy)
                            .disabled(self.busy || empty)
                            .on_click(cx.listener(|this, _, _, cx| this.join(cx))),
                    )
                    .when(cancel, |d| {
                        d.child(
                            Button::new("cancel")
                                .debug_selector(|| "cancel-join".into())
                                .outline()
                                .label(tr("Cancel"))
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.clear(window, cx)),
                                ),
                        )
                    }),
            )
            .into_any_element()
    }

    fn switch_panel(
        &self,
        id: &'static str,
        name: &'static str,
        about: AnyElement,
        (on, prefs): (bool, fn(bool) -> PrefsRequest),
        c: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let flip = cx.listener(move |this, on: &bool, _, cx| this.prefs(prefs(*on), cx));
        let switch = Switch::new(id)
            .checked(on)
            .disabled(self.busy)
            .on_change(flip);
        Self::switch_row(id, name, about, switch, c)
    }

    fn switch_row(
        id: &'static str,
        name: &'static str,
        about: AnyElement,
        switch: Switch,
        c: Colors,
    ) -> AnyElement {
        panel(c)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(name)
                    .child(div().text_sm().text_color(c.dim).child(about)),
            )
            .child(
                div()
                    .debug_selector(move || id.into())
                    .child(switch.accessibility_label(name)),
            )
            .into_any_element()
    }

    /// What this device does for the others
    fn device(&self, s: &StatusResponse, c: Colors, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let p = &s.prefs;
        let port = match s.router_port.as_ref().filter(|_| p.open_router_port) {
            Some(PortState::Opened { method, port }) => prose(trf(
                "Opened with {method} · UDP {port}",
                &[("method", method), ("port", port)],
            )),
            Some(PortState::Unavailable { port }) => prose(trf(
                "Refused: turn on UPnP or forward UDP {port}",
                &[("port", port)],
            ))
            .text_color(c.amber),
            None => prose(tr("Devices elsewhere connect directly, not via the relay.")),
        };
        let now = p.upload_limit_mbit.unwrap_or(0);
        let this = cx.entity();
        let limit = Button::new("upload")
            .debug_selector(|| "upload".into())
            .outline()
            .label(limit_label(now))
            .dropdown_caret(true)
            .disabled(self.busy)
            .dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |menu, _, _| {
                UPLOAD.into_iter().fold(menu, |menu, mbit| {
                    let this = this.clone();
                    menu.item(
                        PopupMenuItem::new(limit_label(mbit))
                            .checked(mbit == now)
                            .on_click(move |_, _, cx| {
                                this.update(cx, |this, cx| {
                                    let prefs = PrefsRequest {
                                        upload_limit_mbit: Some(mbit),
                                        ..Default::default()
                                    };
                                    this.prefs(prefs, cx);
                                })
                            }),
                    )
                })
            });
        let me = s.self_node.as_ref();
        let mut rows = vec![
            title(
                tr("This device"),
                me.map(|me| format!("{} · {}", me.hostname, me.ip)),
                c,
            )
            .into_any_element(),
            self.switch_panel(
                "offer-exit",
                tr("Offer as exit node"),
                prose(tr("Other devices can reach the internet through this one."))
                    .into_any_element(),
                (p.advertise_exit_node, |on| PrefsRequest {
                    advertise_exit_node: Some(on),
                    ..Default::default()
                }),
                c,
                cx,
            ),
            self.switch_panel(
                "router-port",
                tr("Open a router port"),
                port.into_any_element(),
                (p.open_router_port, |on| PrefsRequest {
                    open_router_port: Some(on),
                    ..Default::default()
                }),
                c,
                cx,
            ),
            self.switch_panel(
                "relay",
                tr("Relay for others"),
                prose(tr(
                    "Devices that cannot connect directly go through this one.",
                ))
                .into_any_element(),
                (p.relay_for_others, |on| PrefsRequest {
                    relay_for_others: Some(on),
                    ..Default::default()
                }),
                c,
                cx,
            ),
            panel(c)
                .child(
                    div().flex_1().min_w_0().child(tr("Upload limit")).child(
                        div()
                            .text_sm()
                            .text_color(c.dim)
                            .child(prose(tr("Keeps games quick during downloads."))),
                    ),
                )
                .child(limit)
                .into_any_element(),
        ];
        // Not on a guest's device, which has no others of the same person
        if s.server.is_some() && me.is_none_or(|me| me.own != Some(false)) {
            let flip = cx.listener(|this, on: &bool, _, cx| this.take_own_files(*on, cx));
            rows.push(Self::switch_row(
                "own-files",
                tr("Always accept files from my devices"),
                prose(words::own_devices(s)).into_any_element(),
                Switch::new("own-files")
                    .checked(self.takes_own_files())
                    .on_change(flip),
                c,
            ));
        }
        rows.push(self.switch_panel(
            "steady-wifi",
            tr("Smoother streaming"),
            prose(words::smoother_streaming()).into_any_element(),
            (p.steady_wifi, |on| PrefsRequest {
                steady_wifi: Some(on),
                ..Default::default()
            }),
            c,
            cx,
        ));
        rows
    }

    /// What the network's server changed
    fn changes(&self, c: Colors, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(t) = self.trust() else {
            return Vec::new();
        };
        let about =
            (!t.requests.is_empty()).then(|| tr("This holds only once you allow it.").to_string());
        let mut out = vec![title(tr("Server changes"), about, c).into_any_element()];
        if let Some(e) = &self.ssh_failed {
            let shown = notice(e.clone(), c.red).debug_selector(|| "trust-failed".into());
            out.push(shown.into_any_element());
        }
        if !t.requests.is_empty() {
            let rows = t.requests.iter().map(|r| self.change(r, cx)).collect();
            out.push(table([], rows, c).into_any_element());
        }
        if !t.refused.is_empty() {
            let rows = t.refused.iter().map(|r| {
                let (name, what) = trust::refused(r);
                let allow = self
                    .trust_button(r, tr("Allow"), true, cx)
                    .small()
                    .outline();
                row(c)
                    .child(two_lines(name, what, c))
                    .child(allow)
                    .into_any_element()
            });
            let part = div()
                .mt_2()
                .flex()
                .flex_col()
                .gap_2()
                .child(div().font_weight(FontWeight::SEMIBOLD).child(tr("Refused")))
                .child(table([], rows.collect(), c));
            out.push(part.into_any_element());
        }
        out
    }

    fn trust_button(
        &self,
        r: &TrustRequest,
        label: &'static str,
        on: bool,
        cx: &mut Context<Self>,
    ) -> Button {
        let id = format!("trust-{}-{:?}-{on}", r.name, r.ask);
        let action = trust::answer(r, on);
        Button::new(SharedString::from(id.clone()))
            .debug_selector(move || id.clone())
            .label(label)
            .disabled(self.settled.waits() || self.allowing)
            .on_click(cx.listener(move |this, _, _, cx| this.tell_trust(action.clone(), cx)))
    }

    /// Also in a notice of the tray app
    fn change(&self, r: &TrustRequest, cx: &mut Context<Self>) -> AnyElement {
        let q = trust::question(r);
        let no = self.trust_button(r, tr("Don't allow"), false, cx).outline();
        let yes = self.trust_button(r, tr("Allow"), true, cx).primary();
        div()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .child(prose(q.text).text_sm())
            .child(div().flex().justify_end().gap_2().child(no).child(yes))
            .into_any_element()
    }

    /// Terminals other devices open on this one
    fn terminals(&self, s: &StatusResponse, c: Colors, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let head = title("SSH", None, c).into_any_element();
        let Some(ssh) = self.ssh() else {
            return vec![head];
        };
        let receive = cx.listener(|this, on: &bool, _, cx| {
            let on = Some(*on);
            this.ssh_access(
                SshAccess {
                    on,
                    ..Default::default()
                },
                cx,
            )
        });
        // Turning on lets devices in, so it waits like the buttons, one of
        // which may have been here. Turning off never does.
        let wait = self.allowing || self.settled.waits();
        let mut out = vec![
            head,
            Self::switch_row(
                "ssh-on",
                tr("Receive terminals (SSH)"),
                prose(words::ssh(ssh)).into_any_element(),
                Switch::new("ssh-on")
                    .checked(ssh.on)
                    .disabled(!ssh.on && (wait || ssh.unavailable.is_some()))
                    .on_change(receive),
                c,
            ),
        ];
        let guest = (s.self_node.as_ref()).is_some_and(|me| me.own == Some(false));
        if ssh.on && !guest {
            let always = cx.listener(|this, on: &bool, _, cx| {
                let always_own = Some(*on);
                this.ssh_access(
                    SshAccess {
                        always_own,
                        ..Default::default()
                    },
                    cx,
                )
            });
            out.push(Self::switch_row(
                "ssh-own",
                tr("Always allow SSH from my devices"),
                prose(tr("Each is asked about on this computer the first time, and not after that. What the network's server says is not enough to let one in."))
                    .into_any_element(),
                Switch::new("ssh-own")
                    .checked(ssh.always_own)
                    .disabled(!ssh.always_own && (wait || !Self::is_mine(ssh)))
                    .on_change(always),
                c,
            ));
        }
        if let Some(e) = &self.ssh_failed {
            let shown = notice(e.clone(), c.red).debug_selector(|| "ssh-failed".into());
            out.push(shown.into_any_element());
        }
        let part = |name: &'static str, rows: Vec<AnyElement>| {
            div()
                .mt_2()
                .flex()
                .flex_col()
                .gap_2()
                .child(div().font_weight(FontWeight::SEMIBOLD).child(name))
                .child(table([], rows, c))
                .into_any_element()
        };
        if !ssh.requests.is_empty() {
            let mine = Self::is_mine(ssh);
            let rows = (ssh.requests.iter()).map(|r| self.ssh_request(r, mine, ssh.on, c, cx));
            out.push(part(tr("Terminal request (SSH)"), rows.collect()));
        }
        if !ssh.sessions.is_empty() {
            let rows = (ssh.sessions.iter().enumerate())
                .map(|(i, t)| self.ssh_session(t, self.settled.terminal_waits(i), c, cx));
            out.push(part(tr("Open terminals"), rows.collect()));
        }
        if !ssh.devices.is_empty() {
            let mine = Self::is_mine(ssh);
            let rows = (ssh.devices.iter()).map(|d| self.ssh_known(d, mine, ssh.on, c, cx));
            out.push(part(tr("Devices"), rows.collect()));
        } else if ssh.on && ssh.requests.is_empty() && ssh.sessions.is_empty() {
            let text = tr("No device has asked yet.");
            out.push(
                div()
                    .px_1()
                    .text_sm()
                    .text_color(c.dim)
                    .child(text)
                    .into_any_element(),
            );
        }
        out
    }

    /// Also in a notice of the tray app, which may have been missed
    fn ssh_request(
        &self,
        r: &SshRequest,
        mine: bool,
        on: bool,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let always_own = self.ssh().is_some_and(|s| s.always_own);
        let text = words::terminal_request(r, always_own);
        let (id, node_key) = (r.id, r.node_key);
        let moved = self.settled.waits();
        let answer = |allow: bool, always: bool, label: &'static str, cx: &mut Context<Self>| {
            let what = if always { "always" } else { "answer" };
            Button::new((what, id * 2 + u64::from(allow)))
                .debug_selector(move || format!("ssh-{what}-{allow}"))
                .label(label)
                .disabled(moved || (allow && self.allowing))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let path = format!("/ssh/requests/{id}");
                    let answer = SshAnswer {
                        allow,
                        always,
                        node_key,
                    };
                    this.ask_ssh(path, answer, allow, cx);
                }))
        };
        let block = Button::new(("ssh-block", id))
            .debug_selector(|| "ssh-block".into())
            .outline()
            .label(tr("Block"))
            .disabled(moved)
            .on_click(
                cx.listener(move |this, _, _, cx| this.ssh_device(node_key, SshAction::Block, cx)),
            );
        div()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .child(prose(text).text_sm())
            .when_some(r.code.clone(), |d, code| {
                d.child(
                    div()
                        .debug_selector(|| "ssh-code".into())
                        .text_2xl()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(code),
                )
            })
            .when(!mine, |d| {
                let text =
                    "Terminals open in another account, and only that account can allow this.";
                d.child(prose(tr(text)).text_sm().text_color(c.dim))
            })
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(block)
                    .child(answer(false, false, tr("Don't allow"), cx).outline())
                    .when(mine && on && !r.outdated, |d| {
                        d.child(answer(true, true, tr("Always allow"), cx).outline())
                            .child(answer(true, false, tr("Allow"), cx).primary())
                    }),
            )
            .into_any_element()
    }

    fn ssh_session(
        &self,
        t: &SshSession,
        moved: bool,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (id, device) = (t.id, t.node_key);
        let time = trf("Open for {time}", &[("time", &duration(t.secs))]);
        row(c)
            .child(dot(c.accent))
            .child(two_lines(t.name.clone(), time, c))
            .child(
                Button::new(("ssh-end-block", id))
                    .debug_selector(|| "ssh-end-block".into())
                    .ghost()
                    .label(tr("Block"))
                    .disabled(moved)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.ssh_device(device, SshAction::Block, cx)
                    })),
            )
            .child(
                Button::new(("ssh-end", id))
                    .debug_selector(|| "ssh-end".into())
                    .outline()
                    .label(tr("Disconnect"))
                    .disabled(moved)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.ask_ssh(format!("/ssh/sessions/{id}/end"), (), false, cx);
                    })),
            )
            .into_any_element()
    }

    fn ssh_known(
        &self,
        d: &SshDevice,
        mine: bool,
        on: bool,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (state, color) = match d.state {
            SshKnown::Allowed => (tr("Allowed"), c.accent),
            SshKnown::Blocked => (tr("Blocked"), c.red),
            SshKnown::Own => (tr("Allowed as one of my devices"), c.accent),
            SshKnown::Ask => (tr("Asked about the next time"), c.gray),
        };
        let about = match d.last_used {
            Some(at) => {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
                let secs = now.map_or(0, |n| (n.as_secs() as i64 - at).max(0) as u64);
                let used = trf("last used {time}", &[("time", &words::ago(secs))]);
                format!("{state} · {used}")
            }
            None => state.into(),
        };
        // Allowing, or no longer refusing, is for that account only
        let again = match d.state {
            SshKnown::Ask => tr("Remove from this list"),
            _ => tr("Ask again next time"),
        };
        let actions = [
            (tr("Always allow"), SshAction::Allow),
            (again, SshAction::Forget),
            (tr("Block"), SshAction::Block),
        ];
        let actions = actions.into_iter().filter(|(_, action)| match action {
            SshAction::Allow => {
                let not_yet = matches!(d.state, SshKnown::Blocked | SshKnown::Ask);
                mine && on && d.confirmed && not_yet
            }
            SshAction::Forget => mine || d.state != SshKnown::Blocked,
            _ => d.state != SshKnown::Blocked,
        });
        let actions: Vec<_> = actions.collect();
        let (this, key, any) = (cx.entity(), d.node_key, !actions.is_empty());
        let (name, whose) = (d.name.clone(), d.name.clone());
        let menu = Button::new(SharedString::from(format!(
            "ssh-device-{}",
            key.to_base64()
        )))
        .debug_selector(move || format!("ssh-device-{name}"))
        .ghost()
        .small()
        .icon(IconName::Ellipsis)
        .accessibility_label(d.name.clone())
        .disabled(self.settled.devices_wait())
        .dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |menu, _, _| {
            // The row may have moved on by the time this is read
            let menu = menu.label(whose.clone());
            actions.iter().fold(menu, |menu, &(label, action)| {
                let this = this.clone();
                menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                    this.update(cx, |this, cx| this.ssh_device(key, action, cx))
                }))
            })
        });
        row(c)
            .child(dot(color))
            .child(two_lines(d.name.clone(), about, c))
            .when(any, |d| d.child(menu))
            .into_any_element()
    }

    fn general(&self, c: Colors, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let themes = [
            (tr("System"), ThemePref::System),
            (tr("Light"), ThemePref::Light),
            (tr("Dark"), ThemePref::Dark),
        ]
        .map(|(label, t)| (label, t == self.theme, t));
        let (this, chosen) = (cx.entity(), self.lang);
        let lang = Button::new("language")
            .debug_selector(|| "language".into())
            .outline()
            .label(self.lang.label())
            .dropdown_caret(true)
            .dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |menu, _, _| {
                LangPref::ALL.into_iter().fold(menu, |menu, lang| {
                    let this = this.clone();
                    menu.item(
                        PopupMenuItem::new(lang.label())
                            .checked(lang == chosen)
                            .on_click(move |_, _, cx| {
                                this.update(cx, |this, cx| this.look(this.theme, lang, cx))
                            }),
                    )
                })
            });
        vec![
            title(tr("General"), None, c).into_any_element(),
            panel(c)
                .child(div().flex_1().child(tr("Appearance")))
                .child(choices(
                    "theme",
                    &themes,
                    c,
                    cx.listener(|this, t: &ThemePref, _, cx| this.look(*t, this.lang, cx)),
                ))
                .into_any_element(),
            panel(c)
                .child(div().flex_1().child(tr("Language")))
                .child(lang)
                .into_any_element(),
        ]
    }

    fn usage(&self, s: &StatusResponse, c: Colors) -> Vec<AnyElement> {
        let head = title(tr("Usage"), None, c).into_any_element();
        if s.state != BackendState::Running {
            let text = tr("Connect to see usage and paths.").to_string();
            return vec![head, notice(text, c.gray).into_any_element()];
        }
        let tx: u64 = s.peers.iter().map(|p| p.tx_bytes).sum();
        let rx: u64 = s.peers.iter().map(|p| p.rx_bytes).sum();
        let total = s.usage_total;
        let time = |secs: Option<u64>| secs.map_or_else(|| "—".to_string(), duration);
        let count = |kind: &str| {
            let is = |p: &&retail_proto::api::PeerStatus| {
                p.path.as_deref().is_some_and(|v| v.starts_with(kind))
            };
            s.peers.iter().filter(is).count()
        };
        let facts = |facts: Vec<(&'static str, String)>| {
            let rows = facts.into_iter().map(|(name, value)| {
                row(c)
                    .child(cell(LABEL + 40.).text_color(c.dim).child(name))
                    .child(div().flex_1().min_w_0().child(value))
                    .into_any_element()
            });
            table([], rows.collect(), c)
        };
        let mut out = vec![
            head,
            facts(vec![
                (tr("Total sent"), bytes(total.map_or(tx, |u| u.tx_bytes))),
                (
                    tr("Total received"),
                    bytes(total.map_or(rx, |u| u.rx_bytes)),
                ),
                (tr("Total connected"), time(total.map(|u| u.connected_secs))),
            ]),
        ];
        out.extend(total.map(|u| {
            let since = words::date(u.since);
            let text = trf(
                "Totals and each device's usage since {date}.",
                &[("date", &since)],
            );
            div()
                .px_1()
                .text_sm()
                .text_color(c.dim)
                .child(text)
                .into_any_element()
        }));
        out.push(facts(vec![
            (
                tr("This connection"),
                format!("↑ {}  ↓ {}", bytes(tx), bytes(rx)),
            ),
            (tr("Connected this time"), time(s.connected_secs)),
            (
                tr("Paths"),
                trf(
                    "Direct {d} · Relay {r}",
                    &[("d", &count("direct")), ("r", &count("relay"))],
                ),
            ),
            (
                tr("Memory peak"),
                s.memory_peak.map_or_else(|| "—".to_string(), bytes),
            ),
        ]));
        out
    }

    fn about(&self, s: &StatusResponse, c: Colors, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let u = &s.update;
        let (line, more, tone) = words::update(u);
        let button = Button::new("update").debug_selector(|| "update".into());
        let button = if u.available {
            button
                .primary()
                .label(tr("Update now"))
                .on_click(cx.listener(|this, _, _, cx| this.install(cx)))
        } else {
            button
                .outline()
                .label(if self.checking {
                    tr("Checking…")
                } else {
                    tr("Check now")
                })
                .on_click(cx.listener(|this, _, _, cx| this.check(cx)))
        };
        let step = u.installing.then_some(u.stage).flatten();
        let news = panel(c)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .when(tone == words::Tone::Bad, |d| d.text_color(c.red))
                            .when(u.available, |d| d.text_color(c.accent))
                            .child(line),
                    )
                    .child(div().text_sm().text_color(c.dim).child(more))
                    .children(step.map(|step| {
                        let done = words::stage_fraction(step, u.done_bytes, u.total_bytes);
                        div()
                            .mt_2()
                            .child(Progress::new("updating").value(done * 100.))
                    })),
            )
            .when(u.supported, |d| {
                d.child(button.disabled(self.busy || u.installing))
            });
        let mut out = vec![
            title(
                tr("About"),
                Some(format!("retail {}", env!("CARGO_PKG_VERSION"))),
                c,
            )
            .into_any_element(),
            news.into_any_element(),
        ];
        if u.supported {
            out.push(self.switch_panel(
                "auto-update",
                tr("Install updates automatically"),
                tr("Otherwise retail lets you know when one is out.").into_any_element(),
                (s.prefs.auto_update, |on| PrefsRequest {
                    auto_update: Some(on),
                    ..Default::default()
                }),
                c,
                cx,
            ));
        }
        out
    }
}

/// Whether a device waits for this user to allow it a terminal here
pub fn asks_for_terminal(s: &StatusResponse) -> bool {
    (s.ssh.as_ref()).is_some_and(|ssh| !ssh.requests.is_empty() && Settings::is_mine(ssh))
}

/// Says that something failed, or `done` when it did not
fn said(
    result: Result<&StatusResponse, Failure>,
    done: Option<&'static str>,
    cx: &mut Context<Settings>,
) {
    match (result, done) {
        (Ok(_), Some(text)) => cx.emit(Said(text.into(), false)),
        (Ok(_), None) => {}
        (Err(e), _) => cx.emit(Said(e.text.replace('\n', ". "), true)),
    }
}

fn connected(s: &StatusResponse, cx: &mut Context<Settings>) {
    let server = s
        .server
        .as_deref()
        .map_or(tr("the server").to_string(), words::server_label);
    let text = trf("Connected to {server}", &[("server", &server)]);
    cx.emit(Said(text, false));
}

fn limit_label(mbit: u32) -> SharedString {
    match mbit {
        0 => tr("None").into(),
        n => format!("{n} Mbit/s").into(),
    }
}

impl Render for Settings {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = Colors::new(cx.theme().mode.is_dark());
        let content = match self.status.clone() {
            None => Vec::new(),
            Some(s) => match self.part {
                Part::Connection => self.connection(c, cx),
                Part::Device => self.device(&s, c, cx),
                Part::Trust => self.changes(c, cx),
                Part::Ssh => self.terminals(&s, c, cx),
                Part::General => self.general(c, cx),
                Part::Usage => self.usage(&s, c),
                Part::About => self.about(&s, c, cx),
            },
        };
        div().size_full().flex().child(self.sidebar(c, cx)).child(
            div().flex_1().min_w_0().h_full().child(
                div()
                    .id(("settings-part", self.part as usize))
                    .size_full()
                    .child(div().p_6().flex().flex_col().gap_4().children(content))
                    .overflow_y_scrollbar(),
            ),
        )
    }
}

#[cfg(test)]
impl Settings {
    /// As if the page had stood still for a while
    pub fn stood_still(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        (self.settled.all, self.settled.devices) = (now, now);
        self.settled.open.fill(now);
        cx.notify();
    }

    /// Whether the buttons do nothing yet: of the requests, of each terminal,
    /// of the devices
    pub fn waits(&self) -> (bool, Vec<bool>, bool) {
        let s = &self.settled;
        let open = (0..s.open.len()).map(|i| s.terminal_waits(i)).collect();
        (s.waits(), open, s.devices_wait())
    }

    /// (what is asked is still being allowed, what failed)
    pub fn ssh_parts(&self) -> (bool, Option<String>) {
        (self.allowing, self.ssh_failed.clone())
    }

    /// (the form is open, what it holds, a removal waits for its click)
    pub fn open_parts(&self, cx: &gpui::App) -> (bool, String, bool) {
        (
            self.shows_form(),
            self.invite.read(cx).value().to_string(),
            self.armed.is_some(),
        )
    }
}
