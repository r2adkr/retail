//! The settings, as a page of the window: the networks this device is in,
//! what it does for others, how the app looks, usage, and updates. The tray
//! app has the same in a small window of its own; both keep what they share
//! in one file (`retail_client::config`).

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
use gpui_component::{Disableable, IconName};
use retail_client::config::{Config, ThemePref};
use retail_client::i18n::{LangPref, tr, trf};
use retail_client::local;
use retail_client::single::{self, Ask};
use retail_client::words::{self, bytes, duration};
use retail_proto::api::{
    BackendState, PortState, PrefsRequest, SavedServer, ServerSelect, StatusResponse, UpRequest,
};

use crate::server::{
    ARMED, Back, LABEL, Said, cell, choices, notice, panel, row, table, title, two_lines,
};
use crate::view::{Colors, api, dot, side_button};

/// Joining asks the server, and looking for updates GitHub, which may be slow
const WAIT: Duration = Duration::from_secs(70);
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
    failed: Option<String>,
    invite: Entity<InputState>,
    key: Entity<InputState>,
    name: Entity<InputState>,
    theme: ThemePref,
    lang: LangPref,
    _subscriptions: Vec<Subscription>,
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
            invite,
            key,
            name,
            theme: config.theme,
            lang: config.language,
            _subscriptions: subscriptions,
        }
    }

    pub fn on_status(&mut self, s: StatusResponse, cx: &mut Context<Self>) {
        // These are only for a device in a network
        if s.state == BackendState::NeedsLogin && self.part == Part::Device {
            self.part = Part::Connection;
        }
        self.status = Some(s);
        cx.notify();
    }

    /// The page opens: with the form in place while this device is in no
    /// network
    pub fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let config = Config::load();
        (self.theme, self.lang) = (config.theme, config.language);
        self.clear(window, cx);
        if self.shows_form() {
            self.invite.update(cx, |i, cx| i.focus(window, cx));
        }
    }

    /// No code stays behind in the form
    fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.adding = false;
        self.failed = None;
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

    fn shows_form(&self) -> bool {
        self.adding || (!self.logged_in() && self.servers().is_empty())
    }

    /// Has retaild do something; `then` gets how it went
    fn ask(
        &mut self,
        path: &'static str,
        body: impl serde::Serialize,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Result<&StatusResponse, String>, &mut Context<Self>) + 'static,
    ) {
        if self.busy {
            return;
        }
        self.busy = true;
        cx.notify();
        let body = serde_json::to_string(&body).unwrap_or_default();
        cx.spawn(async move |this, cx| {
            let answer = cx
                .background_executor()
                .spawn(async move {
                    local::call::<StatusResponse>(api(), "POST", path, Some(&body), WAIT)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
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

    fn prefs(&mut self, prefs: PrefsRequest, cx: &mut Context<Self>) {
        self.ask("/prefs", prefs, cx, |_, r, cx| said(r, None, cx));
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
                    .into(),
            );
            return cx.notify();
        } else if key.is_empty() {
            self.failed = Some(tr("Enter the auth key from the server").into());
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
            Err(e) => this.failed = Some(e),
        });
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
        // Tests leave the user's file alone
        if !cfg!(test) {
            // Read again: the tray app keeps something of its own in it
            let mut config = Config::load();
            (config.theme, config.language) = (theme, lang);
            config.save();
            single::ask("retail-tray", Ask::Look);
        }
        cx.emit(Look);
        cx.notify();
    }

    /// The theme and language as they are chosen here
    pub fn look_now(&self) -> (ThemePref, LangPref) {
        (self.theme, self.lang)
    }

    // --- Drawing ---

    fn sidebar(&self, c: Colors, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let update = self.status.as_ref().is_some_and(|s| s.update.available);
        let parts = [
            (Part::Connection, IconName::Globe, tr("Connection")),
            (Part::Device, IconName::HardDrive, tr("This device")),
            (Part::General, IconName::Palette, tr("General")),
            (Part::Usage, IconName::ChartPie, tr("Usage")),
            (Part::About, IconName::Info, tr("About")),
        ];
        let logged_in = self.logged_in();
        let rows = parts
            .into_iter()
            .filter(|p| p.0 != Part::Device || logged_in)
            .map(|(part, icon, label)| {
                side_button(label, icon, label, c)
                    .debug_selector(move || format!("set-{part:?}"))
                    .when(self.part == part, |d| d.bg(c.accent.opacity(0.14)))
                    .when(part == Part::About && update, |d| {
                        d.child(div().flex_1()).child(dot(c.accent))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.part = part;
                        this.armed = None;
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
                .child(div().text_xs().text_color(c.dim).child(hint)),
            )
            .when(with_key, |d| {
                d.child(field(tr("Auth key"), Input::new(&self.key)))
            })
            .child(field(tr("Device name (optional)"), Input::new(&self.name)))
            .children(self.failed.clone().map(|e| notice(e, c.red)))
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
        panel(c)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(name)
                    .child(div().text_sm().text_color(c.dim).child(about)),
            )
            .child(
                div().debug_selector(move || id.into()).child(
                    Switch::new(id)
                        .checked(on)
                        .disabled(self.busy)
                        .accessibility_label(name)
                        .on_change(cx.listener(move |this, on: &bool, _, cx| {
                            this.prefs(prefs(*on), cx);
                        })),
                ),
            )
            .into_any_element()
    }

    /// What this device does for the others
    fn device(&self, s: &StatusResponse, c: Colors, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let p = &s.prefs;
        let port = match s.router_port.as_ref().filter(|_| p.open_router_port) {
            Some(PortState::Opened { method, port }) => div().child(trf(
                "Opened with {method} · UDP {port}",
                &[("method", method), ("port", port)],
            )),
            Some(PortState::Unavailable { port }) => div().text_color(c.amber).child(trf(
                "Refused: turn on UPnP or forward UDP {port}",
                &[("port", port)],
            )),
            None => div().child(tr("Devices elsewhere connect directly, not via the relay.")),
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
        vec![
            title(
                tr("This device"),
                me.map(|me| format!("{} · {}", me.hostname, me.ip)),
                c,
            )
            .into_any_element(),
            self.switch_panel(
                "offer-exit",
                tr("Offer as exit node"),
                tr("Other devices can reach the internet through this one.").into_any_element(),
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
                tr("Devices that cannot connect directly go through this one.").into_any_element(),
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
                            .child(tr("Keeps games quick during downloads.")),
                    ),
                )
                .child(limit)
                .into_any_element(),
        ]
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

/// Says that something failed, or `done` when it did not
fn said(
    result: Result<&StatusResponse, String>,
    done: Option<&'static str>,
    cx: &mut Context<Settings>,
) {
    match (result, done) {
        (Ok(_), Some(text)) => cx.emit(Said(text.into(), false)),
        (Ok(_), None) => {}
        (Err(e), _) => cx.emit(Said(e.replace('\n', ". "), true)),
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
    /// (the form is open, what it holds, a removal waits for its click)
    pub fn open_parts(&self, cx: &gpui::App) -> (bool, String, bool) {
        (
            self.shows_form(),
            self.invite.read(cx).value().to_string(),
            self.armed.is_some(),
        )
    }
}
