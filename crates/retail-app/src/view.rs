//! The window: this device on top, the other devices on the left and the
//! chosen one on the right. The network hosted here (server.rs) and the
//! settings (settings.rs) are pages in their place.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, AppContext, ClipboardItem, Context, Entity, ExternalPaths, FontWeight, Hsla,
    InteractiveElement, IntoElement, ParentElement, PathBuilder, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, canvas, div, point,
    prelude::FluentBuilder, px, rgb,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::progress::Progress;
use gpui_component::scroll::ScrollableElement;
use gpui_component::switch::Switch;
use gpui_component::theme::{Theme, ThemeMode};
use gpui_component::{Disableable, Icon, IconName, Sizable};
use retail_client::config::{Config, ThemePref};
use retail_client::i18n::{self, LangPref, tr, trf};
use retail_client::send::Step;
use retail_client::single::{self, Ask};
use retail_client::{local, server, words};
use retail_proto::Key;
use retail_proto::api::{
    BackendState, PeerStatus, PrefsRequest, StatusResponse, UpRequest, WakeRequest,
};
use retail_proto::quality;
use words::Tone;

use crate::sends::{Send, Sends, State};
use crate::server::{Back, Said, Server};
use crate::settings::{Changed, Look, Settings};

/// While the window is the active one, and while it is not
const POLL: Duration = Duration::from_secs(1);
const POLL_BEHIND: Duration = Duration::from_secs(5);
/// How long a message at the bottom stays
const TOAST: Duration = Duration::from_secs(5);

/// The local API; in tests an address where nothing answers, never a daemon
/// that runs on this device
pub fn api() -> std::net::SocketAddr {
    if cfg!(test) {
        ([127, 0, 0, 1], 1).into()
    } else {
        local::address()
    }
}

/// The tray app's colours (draw.rs there)
#[derive(Clone, Copy)]
pub struct Colors {
    pub bg: Hsla,
    pub surface: Hsla,
    pub hover: Hsla,
    pub border: Hsla,
    pub text: Hsla,
    pub dim: Hsla,
    pub accent: Hsla,
    pub amber: Hsla,
    pub gray: Hsla,
    pub red: Hsla,
}

impl Colors {
    pub fn new(dark: bool) -> Self {
        let c = |hex: u32| Hsla::from(rgb(hex));
        if dark {
            Colors {
                bg: c(0x1d1d20),
                surface: c(0x27272b),
                hover: c(0x303036),
                border: c(0x34343a),
                text: c(0xf1f1f4),
                dim: c(0x9c9ca6),
                accent: c(0x3b82f6),
                amber: c(0xf0a92a),
                gray: c(0x5c5c66),
                red: c(0xf05a5a),
            }
        } else {
            Colors {
                bg: c(0xffffff),
                surface: c(0xf4f4f6),
                hover: c(0xebebef),
                border: c(0xe6e6ea),
                text: c(0x16161a),
                dim: c(0x6e6e78),
                accent: c(0x2563eb),
                amber: c(0xe0950e),
                gray: c(0xb4b4bc),
                red: c(0xd93a3a),
            }
        }
    }

    fn tone(&self, tone: Tone) -> Hsla {
        match tone {
            Tone::Good => self.accent,
            Tone::Fair => self.amber,
            Tone::Off => self.gray,
            Tone::Bad => self.red,
        }
    }
}

/// How long retaild may be away to start again after an update
const RESTART: Duration = Duration::from_secs(90);

/// What is below the header
#[derive(Clone, Copy, Debug, PartialEq)]
enum Page {
    Devices,
    /// The network hosted here
    Server,
    Settings,
}

/// What the buttons of a message do
#[derive(Clone, Copy)]
enum Do {
    Tray(Ask),
    Open(Page),
}

pub struct Main {
    /// `None` until retaild has answered once
    status: Option<Result<Box<StatusResponse>, String>>,
    selected: Option<Key>,
    server: Entity<Server>,
    settings: Entity<Settings>,
    page: Page,
    filter: Entity<InputState>,
    /// What the switch was set to, until retaild says it is so
    turning: Option<bool>,
    /// A change was sent and has not been answered
    busy: bool,
    toast: Option<(SharedString, bool, Instant)>,
    dark: bool,
    /// What the title bar was last told to follow
    theme: Option<ThemePref>,
    lang: LangPref,
    /// When an update was last seen being installed: retaild then starts again
    updating: Option<Instant>,
    _subscriptions: Vec<Subscription>,
}

impl Main {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder(tr("Find a device")));
        let server = cx.new(|cx| Server::new(window, cx));
        let settings = cx.new(|cx| Settings::new(window, cx));
        let subscriptions = vec![
            cx.subscribe_in(&settings, window, |this, s, _: &Back, window, cx| {
                s.update(cx, |s, cx| s.leave(window, cx));
                this.open(Page::Devices, window, cx);
            }),
            cx.subscribe(&settings, |this, _, said: &Said, cx| {
                this.toast(said.0.clone(), said.1, cx);
            }),
            cx.subscribe(&settings, |this, _, new: &Changed, cx| {
                this.on_status(Ok(new.0.clone()), cx);
            }),
            cx.subscribe_in(&settings, window, |this, _, _: &Look, window, cx| {
                this.apply_look(window, cx);
            }),
            cx.subscribe_in(&server, window, |this, _, _: &Back, window, cx| {
                this.open(Page::Devices, window, cx);
            }),
            // It draws over the whole window
            cx.observe(&server, |_, _, cx| cx.notify()),
            cx.subscribe(&server, |this, _, said: &Said, cx| {
                this.toast(said.0.clone(), said.1, cx);
            }),
            cx.subscribe(&filter, |_, _, e: &InputEvent, cx| {
                if matches!(e, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.observe(&Sends::global(cx), |_, _, cx| cx.notify()),
            cx.observe_window_appearance(window, |this, window, cx| {
                this.apply_theme(this.theme.unwrap_or_default(), window, cx);
            }),
            // Its settings may have been changed in the tray app meanwhile
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.follow_config(window, cx);
                    this.refresh(cx);
                }
            }),
        ];
        cx.spawn_in(window, async move |this, cx| {
            loop {
                let status = cx
                    .background_executor()
                    .spawn(async { local::status_blocking(api()) })
                    .await;
                let Ok(active) = this.update_in(cx, |this, window, cx| {
                    this.on_status(status, cx);
                    window.is_window_active()
                }) else {
                    // The window is closed
                    return;
                };
                let wait = if active { POLL } else { POLL_BEHIND };
                cx.background_executor().timer(wait).await;
            }
        })
        .detach();
        let mut this = Main {
            status: None,
            selected: None,
            server,
            settings,
            page: Page::Devices,
            filter,
            turning: None,
            busy: false,
            toast: None,
            dark: false,
            theme: None,
            lang: Config::load().language,
            updating: None,
            _subscriptions: subscriptions,
        };
        this.apply_theme(Config::load().theme, window, cx);
        this
    }

    /// The theme and language as they were last saved, maybe by the tray app
    fn follow_config(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let config = Config::load();
        self.apply_theme(config.theme, window, cx);
        self.apply_language(config.language, window, cx);
    }

    /// The same as just chosen in the settings
    fn apply_look(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (theme, lang) = self.settings.read(cx).look_now();
        self.apply_theme(theme, window, cx);
        self.apply_language(lang, window, cx);
    }

    fn apply_language(&mut self, lang: LangPref, window: &mut Window, cx: &mut Context<Self>) {
        if self.lang == lang {
            return;
        }
        self.lang = lang;
        i18n::set(lang);
        crate::name_menus(cx);
        self.filter.update(cx, |i, cx| {
            i.set_placeholder(tr("Find a device"), window, cx);
        });
        self.server.update(cx, |s, cx| s.rename(window, cx));
        self.settings.update(cx, |_, cx| cx.notify());
        cx.notify();
    }

    fn apply_theme(&mut self, theme: ThemePref, window: &mut Window, cx: &mut Context<Self>) {
        use gpui::WindowAppearance::{Dark, Light, VibrantDark};
        if self.theme.replace(theme) != Some(theme) {
            cx.set_window_appearance(match theme {
                ThemePref::Dark => Some(Dark),
                ThemePref::Light => Some(Light),
                ThemePref::System => None,
            });
        }
        self.dark = match theme {
            ThemePref::Dark => true,
            ThemePref::Light => false,
            ThemePref::System => matches!(window.appearance(), Dark | VibrantDark),
        };
        let c = Colors::new(self.dark);
        let mode = if self.dark {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        };
        Theme::change(mode, None, cx);
        Theme::update(cx, |t| {
            let white = Hsla::from(rgb(0xffffff));
            let k = &mut t.colors;
            k.background = c.bg;
            k.foreground = c.text;
            k.border = c.border;
            k.input = c.border;
            k.ring = c.accent;
            k.caret = c.accent;
            k.muted_foreground = c.dim;
            k.primary = c.accent;
            k.primary_hover = c.accent.opacity(0.9);
            k.primary_active = c.accent.opacity(0.8);
            k.primary_foreground = white;
            k.button_primary = c.accent;
            k.button_primary_hover = c.accent.opacity(0.9);
            k.button_primary_active = c.accent.opacity(0.8);
            k.button_primary_foreground = white;
            k.progress_bar = c.accent;
            k.switch_thumb = white;
            t.radius = px(8.);
        });
        cx.notify();
    }

    fn on_status(&mut self, status: Result<StatusResponse, String>, cx: &mut Context<Self>) {
        if let Ok(s) = &status {
            if s.update.installing {
                self.updating = Some(Instant::now());
            }
            let known = s.clone();
            self.settings
                .update(cx, |page, cx| page.on_status(known, cx));
            if self.turning == Some(s.state == BackendState::Running) && !self.busy {
                self.turning = None;
            }
            if !s.peers.iter().any(|p| Some(p.node_key) == self.selected) {
                // One that can be reached first
                let first = s.peers.iter().find(|p| p.online).or(s.peers.first());
                self.selected = first.map(|p| p.node_key);
            }
        } else {
            self.turning = None;
        }
        if self.page == Page::Server {
            let other = status.as_ref().ok().and_then(server::other_network);
            self.server.update(cx, |s, cx| {
                s.other = other;
                s.refresh(cx);
            });
        }
        if self.toast.as_ref().is_some_and(|t| t.2.elapsed() > TOAST) {
            self.toast = None;
        }
        self.status = Some(status.map(Box::new));
        cx.notify();
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let status = cx
                .background_executor()
                .spawn(async { local::status_blocking(api()) })
                .await;
            let _ = this.update(cx, |this, cx| this.on_status(status, cx));
        })
        .detach();
    }

    fn toast(&mut self, text: impl Into<SharedString>, failed: bool, cx: &mut Context<Self>) {
        self.toast = Some((text.into(), failed, Instant::now()));
        cx.notify();
    }

    /// Has retaild change something; `done` is said when it did
    fn post(
        &mut self,
        path: &'static str,
        body: impl serde::Serialize,
        done: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let body = serde_json::to_string(&body).unwrap_or_default();
        self.busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    // Connecting asks the server, which may be slow
                    let wait = Duration::from_secs(40);
                    local::post_blocking_timeout(api(), path, &body, wait)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(()) => {
                        if let Some(text) = done {
                            this.toast(text, false, cx);
                        }
                    }
                    Err(e) => {
                        this.turning = None;
                        this.toast(e.replace('\n', ". "), true, cx);
                    }
                }
                this.refresh(cx);
            });
        })
        .detach();
    }

    fn turn(&mut self, on: bool, server: Option<String>, cx: &mut Context<Self>) {
        self.turning = Some(on);
        if on {
            let up = UpRequest {
                server: server.unwrap_or_default(),
                auth_key: None,
                hostname: None,
                invite: None,
            };
            self.post("/up", up, None, cx);
        } else {
            self.post("/down", serde_json::json!({}), None, cx);
        }
    }

    fn copy(&mut self, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        self.toast(trf("Copied {text}", &[("text", &text)]), false, cx);
    }

    /// A window or an action of the tray app, starting it if it does not run
    fn ask_tray(&mut self, what: Ask, cx: &mut Context<Self>) {
        if !single::ask("retail-tray", what)
            && let Err(e) = start_tray(what)
        {
            self.toast(e.to_string(), true, cx);
        }
    }

    fn open(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if self.page == Page::Server && page != Page::Server {
            self.server.update(cx, |s, _| s.leave());
        }
        self.page = page;
        if page == Page::Settings {
            self.settings.update(cx, |s, cx| s.open(window, cx));
        }
        if page != Page::Devices {
            self.refresh(cx);
        }
        cx.notify();
    }

    /// The devices are listed on their own page only
    fn select(&mut self, device: Key, cx: &mut Context<Self>) {
        self.selected = Some(device);
        cx.notify();
    }

    fn run(&mut self, what: Do, window: &mut Window, cx: &mut Context<Self>) {
        match what {
            Do::Tray(what) => self.ask_tray(what, cx),
            Do::Open(page) => self.open(page, window, cx),
        }
    }

    fn send(&mut self, p: &PeerStatus, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let (ip, device) = (p.ip, p.hostname.clone());
        Sends::global(cx).update(cx, |s, cx| s.start(ip, device, paths, cx));
    }

    fn choose(&mut self, p: &PeerStatus, cx: &mut Context<Self>) {
        let p = p.clone();
        let prompt = trf(
            "Choose a file or folder to send to {device}",
            &[("device", &p.hostname)],
        );
        #[cfg(target_os = "macos")]
        let chosen = {
            let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
                files: true,
                directories: true,
                multiple: true,
                prompt: Some(prompt.into()),
            });
            async move { paths.await.ok()?.ok()? }
        };
        // The dialogs gpui shows there take files or folders, not both
        #[cfg(not(target_os = "macos"))]
        let chosen = cx
            .background_executor()
            .spawn(async move { retail_client::pick::pick(&prompt).map(|p| vec![p]) });
        cx.spawn(async move |this, cx| {
            if let Some(paths) = chosen.await {
                let _ = this.update(cx, |this, cx| this.send(&p, paths, cx));
            }
        })
        .detach();
    }

    // --- Drawing ---

    fn header(&self, c: Colors, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let status = match &self.status {
            Some(Ok(s)) => Some(s),
            _ => None,
        };
        let (label, tone) = match (&self.status, self.turning) {
            (None, _) => (tr("Connecting to retaild…"), Tone::Off),
            (Some(Err(_)), _) => (tr("retaild is not running"), Tone::Bad),
            (Some(Ok(s)), Some(true)) if s.state != BackendState::Running => {
                (tr("Connecting…"), Tone::Fair)
            }
            (Some(Ok(s)), Some(false)) if s.state == BackendState::Running => {
                (tr("Disconnecting…"), Tone::Fair)
            }
            (Some(Ok(s)), _) => words::status_line(s),
        };
        let running = status.is_some_and(|s| s.state == BackendState::Running);
        let known = status.is_some_and(|s| s.state != BackendState::NeedsLogin);
        let server = status.and_then(|s| s.server.clone());
        let me = status.and_then(|s| s.self_node.as_ref());
        div()
            .flex()
            .items_center()
            .gap_4()
            .px_5()
            .h(px(68.))
            .flex_none()
            .border_b_1()
            .border_color(c.border)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(dot(c.tone(tone)))
                            .child(
                                div()
                                    .truncate()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(label),
                            ),
                    )
                    .when_some(me, |d, me| {
                        d.child(
                            div()
                                .pl_4()
                                .text_sm()
                                .text_color(c.dim)
                                .truncate()
                                .child(format!("{} · {}", me.hostname, me.ip)),
                        )
                    }),
            )
            .child(
                Switch::new("on")
                    .checked(self.turning.unwrap_or(running))
                    .disabled(!known || self.busy)
                    .accessibility_label(tr("Connect"))
                    .on_change(cx.listener(move |this, on: &bool, _, cx| {
                        this.turn(*on, server.clone(), cx);
                    })),
            )
    }

    fn sidebar(
        &self,
        s: &StatusResponse,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let wanted = self.filter.read(cx).value().to_string();
        let shown: Vec<&PeerStatus> = s.peers.iter().filter(|p| matches(p, &wanted)).collect();
        let nothing = if s.peers.is_empty() {
            Some(tr("No other devices yet."))
        } else if shown.is_empty() {
            Some(tr("No device by that name."))
        } else {
            None
        };
        let online = s.peers.iter().filter(|p| p.online).count();
        let rows: Vec<_> = shown.iter().map(|p| self.row(s, p, c, cx)).collect();
        div()
            .flex()
            .flex_col()
            .w(px(272.))
            .flex_none()
            .h_full()
            .bg(c.surface)
            .border_r_1()
            .border_color(c.border)
            .child(
                div().p_3().child(
                    Input::new(&self.filter)
                        .prefix(Icon::new(IconName::Search).small().text_color(c.dim))
                        .cleanable(true),
                ),
            )
            .child(div().px_4().pb_1().text_xs().text_color(c.dim).child(trf(
                "{online} of {total} connected",
                &[("online", &online), ("total", &s.peers.len())],
            )))
            .child(
                div().flex_1().min_h_0().child(
                    div()
                        .id("devices")
                        .size_full()
                        .px_2()
                        .children(rows)
                        .children(
                            nothing
                                .map(|t| div().px_2().py_3().text_sm().text_color(c.dim).child(t)),
                        )
                        .overflow_y_scrollbar(),
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .p_2()
                    .border_t_1()
                    .border_color(c.border)
                    .child(
                        side_button("server", IconName::Network, tr("Manage server"), c)
                            .debug_selector(|| "server".into())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open(Page::Server, window, cx);
                            })),
                    )
                    .child(
                        side_button("settings", IconName::Settings, tr("Settings"), c)
                            .debug_selector(|| "settings".into())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open(Page::Settings, window, cx);
                            })),
                    ),
            )
    }

    fn row(
        &self,
        s: &StatusResponse,
        p: &PeerStatus,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let (path, tone) = words::path_line(s, p);
        let key = p.node_key;
        let chosen = self.selected == Some(key);
        let ping = p.rtt_ms.map(|ms| format!("{ms} ms"));
        let peer = p.clone();
        div()
            .id(SharedString::from(format!("device-{}", p.ip)))
            .debug_selector(|| format!("device-{}", p.ip))
            .role(gpui::accesskit::Role::Button)
            .aria_label(format!("{}, {path}", p.hostname))
            .flex()
            .items_center()
            .gap_3()
            .px_2()
            .py(px(7.))
            .rounded(px(8.))
            .cursor_pointer()
            .when(chosen, |d| d.bg(c.accent.opacity(0.14)))
            .when(!chosen, |d| d.hover(|d| d.bg(c.hover)))
            .drag_over::<ExternalPaths>(move |d, _, _, _| d.bg(c.accent.opacity(0.3)))
            .child(dot(c.tone(tone)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(div().truncate().child(p.hostname.clone()))
                    .child(div().truncate().text_xs().text_color(c.dim).child(path)),
            )
            .children(ping.map(|t| div().flex_none().text_xs().text_color(c.dim).child(t)))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.select(key, cx);
            }))
            .on_drop(cx.listener(move |this, paths: &ExternalPaths, _, cx| {
                // The pane behind it would send them to the chosen device
                cx.stop_propagation();
                this.select(key, cx);
                this.send(&peer, paths.paths().to_vec(), cx);
            }))
    }

    fn device(
        &self,
        s: &StatusResponse,
        p: &PeerStatus,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (path, tone) = words::path_line(s, p);
        let reason = words::path_reason(p);
        let line = if reason.is_empty() {
            path
        } else {
            format!("{path} · {reason}")
        };
        let used = s.prefs.exit_node == Some(p.node_key);
        let running = s.state == BackendState::Running;
        let recent = quality::of(&p.rtt_history, quality::RECENT);

        let mut facts: Vec<(&str, String, bool)> = vec![(tr("Address"), p.ip.to_string(), true)];
        if !p.dns_name.is_empty() {
            facts.push((tr("Name"), p.dns_name.clone(), true));
        }
        facts.push((
            tr("Sent"),
            words::bytes(p.total_tx_bytes.unwrap_or(p.tx_bytes)),
            false,
        ));
        facts.push((
            tr("Received"),
            words::bytes(p.total_rx_bytes.unwrap_or(p.rx_bytes)),
            false,
        ));

        let (send_to, exit, wake) = (p.clone(), p.clone(), p.hostname.clone());
        let mut actions = div().flex().flex_wrap().gap_2();
        if !p.wireguard {
            actions = actions.child(
                Button::new("send")
                    .primary()
                    .icon(IconName::File)
                    .label(tr("Send a file or folder…"))
                    .disabled(!running || !p.online)
                    .on_click(cx.listener(move |this, _, _, cx| this.choose(&send_to, cx))),
            );
        }
        if used || (p.exit_node && p.online) {
            let label = if used {
                tr("Stop using exit node")
            } else {
                tr("Use as exit node")
            };
            actions = actions.child(
                Button::new("exit")
                    .icon(IconName::Globe)
                    .label(label)
                    .disabled(self.busy || !running)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let node = if used {
                            String::new()
                        } else {
                            exit.ip.to_string()
                        };
                        let prefs = PrefsRequest {
                            exit_node: Some(node),
                            ..Default::default()
                        };
                        this.post("/prefs", prefs, None, cx);
                    })),
            );
        }
        if !p.online && p.can_wake {
            actions = actions.child(
                Button::new("wake")
                    .icon(IconName::Sun)
                    .label(tr("Wake up"))
                    .disabled(self.busy || !running)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let said = trf(
                            "Asked the network to wake {name}. It can take a minute.",
                            &[("name", &wake)],
                        );
                        let peer = wake.clone();
                        this.post("/wake", WakeRequest { peer }, Some(said), cx);
                    })),
            );
        }

        let rows = facts.into_iter().map(|(name, value, copy)| {
            let text = value.clone();
            div()
                .flex()
                .items_center()
                .h(px(38.))
                .gap_3()
                .child(div().w(px(120.)).flex_none().text_color(c.dim).child(name))
                .child(div().flex_1().min_w_0().truncate().child(value))
                .when(copy, |d| {
                    d.child(
                        Button::new(SharedString::from(format!("copy-{text}")))
                            .ghost()
                            .small()
                            .icon(IconName::Copy)
                            .accessibility_label(tr("Copy"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.copy(text.clone(), cx);
                            })),
                    )
                })
        });

        div()
            .flex()
            .flex_col()
            .gap_5()
            .p_6()
            .child(
                div()
                    .child(
                        div()
                            .text_2xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(p.hostname.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .mt_1()
                            .text_color(c.dim)
                            .child(dot(c.tone(tone)))
                            .child(div().min_w_0().truncate().child(line)),
                    ),
            )
            .child(div().child(actions).when(running && p.online, |d| {
                d.child(
                    div()
                        .mt_2()
                        .text_sm()
                        .text_color(c.dim)
                        .child(tr("Or drop files and folders anywhere here.")),
                )
            }))
            .child(card(c).children(rows))
            .children(recent.map(|q| latency(p, q, c)))
            .into_any_element()
    }

    fn transfers(&self, c: Colors, cx: &mut Context<Self>) -> Option<AnyElement> {
        let sends = Sends::global(cx);
        let list: Vec<Send> = sends.read(cx).list.iter().rev().cloned().collect();
        if list.is_empty() {
            return None;
        }
        let done = list.iter().any(|s| !s.running());
        let rows = list.into_iter().map(|s| transfer(&s, c));
        Some(
            div()
                .px_6()
                .pb_6()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .h(px(32.))
                        .mb_1()
                        .child(
                            div()
                                .flex_1()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(tr("Transfers")),
                        )
                        .when(done, |d| {
                            d.child(
                                Button::new("clear")
                                    .ghost()
                                    .small()
                                    .label(tr("Clear"))
                                    .on_click(move |_, _, cx| {
                                        sends.update(cx, |s, cx| s.clear_done(cx));
                                    }),
                            )
                        }),
                )
                .child(card(c).children(rows))
                .into_any_element(),
        )
    }

    /// The whole area below the header, when there is one thing to say
    fn message(
        &self,
        c: Colors,
        title: String,
        text: String,
        buttons: &[(&'static str, Do)],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .p_8()
            .text_center()
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(div().text_color(c.dim).max_w(px(420.)).child(text))
            .when(!buttons.is_empty(), |d| {
                d.child(
                    div()
                        .mt_3()
                        .flex()
                        .gap_2()
                        .children(buttons.iter().enumerate().map(|(i, &(label, what))| {
                            Button::new(("message", i))
                                .label(label)
                                .when(i == 0, |b| b.primary())
                                .when(i > 0, |b| b.outline())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.run(what, window, cx);
                                }))
                        })),
                )
            })
            .into_any_element()
    }

    /// Trouble with the server or another VPN, above the device
    fn trouble(&self, s: &StatusResponse, c: Colors) -> Option<AnyElement> {
        let ((what, hint), color) = match words::error_text(s) {
            Some(e) => (e, c.red),
            None => (words::conflict_text(s)?, c.amber),
        };
        Some(
            div()
                .mx_6()
                .mt_5()
                .px_4()
                .py_3()
                .rounded(px(10.))
                .bg(color.opacity(0.12))
                .child(div().font_weight(FontWeight::MEDIUM).child(what))
                .children(hint.map(|h| div().text_sm().text_color(c.dim).child(h)))
                .into_any_element(),
        )
    }

    fn body(&self, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let s = match &self.status {
            None => return div().flex_1().into_any_element(),
            Some(Err(_)) if self.updating.is_some_and(|at| at.elapsed() < RESTART) => {
                let text = tr("Restarting retail…").into();
                return self.message(c, text, String::new(), &[], cx);
            }
            Some(Err(e)) => {
                return self.message(
                    c,
                    tr("retaild is not running").into(),
                    if e == tr("retaild is not running") {
                        String::new()
                    } else {
                        e.clone()
                    },
                    &[(tr("Start retaild"), Do::Tray(Ask::Start))],
                    cx,
                );
            }
            Some(Ok(s)) => s,
        };
        // Before this device is in a network there are no devices to list
        let alone = s.state == BackendState::NeedsLogin;
        let page = match self.page {
            Page::Devices => None,
            Page::Server => Some(("hosted", self.server.clone().into_any_element())),
            Page::Settings => Some(("settings-page", self.settings.clone().into_any_element())),
        };
        if let Some((name, page)) = page {
            return div()
                .debug_selector(|| name.into())
                .flex_1()
                .min_h_0()
                .child(page)
                .into_any_element();
        }
        if alone {
            return self.message(
                c,
                tr("This device hasn't logged in yet").into(),
                tr("Connect with an invite code to join the network.").into(),
                &[
                    (tr("Join a network"), Do::Open(Page::Settings)),
                    (tr("Open a network"), Do::Open(Page::Server)),
                ],
                cx,
            );
        }
        let peer = s
            .peers
            .iter()
            .find(|p| Some(p.node_key) == self.selected)
            .cloned();
        let running = s.state == BackendState::Running;
        let content = match &peer {
            Some(p) => self.device(s, p, c, cx),
            None if !running => self.message(
                c,
                tr("The connection is off").into(),
                tr("Turn on retail to connect to your other devices.").into(),
                &[],
                cx,
            ),
            None => self.message(
                c,
                tr("No other devices yet.").into(),
                tr("Invite one from Manage server.").into(),
                &[(tr("Manage server"), Do::Open(Page::Server))],
                cx,
            ),
        };
        let target = peer.filter(|p| p.online && running);
        div()
            .flex()
            .flex_1()
            .min_h_0()
            .child(self.sidebar(s, c, cx))
            .child(
                div()
                    .id("pane")
                    .debug_selector(|| "pane".into())
                    .group("pane")
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        div()
                            .id("content")
                            .size_full()
                            .flex()
                            .flex_col()
                            .children(self.trouble(s, c))
                            .child(content)
                            .children(self.transfers(c, cx))
                            .overflow_y_scrollbar(),
                    )
                    .when_some(target, |d, p| {
                        let name = p.hostname.clone();
                        d.on_drop(cx.listener(move |this, paths: &ExternalPaths, _, cx| {
                            this.send(&p, paths.paths().to_vec(), cx);
                        }))
                        .child(drop_here(name, c))
                    }),
            )
            .into_any_element()
    }
}

impl Render for Main {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = Colors::new(self.dark);
        let over =
            (self.page == Page::Server).then(|| self.server.update(cx, |s, cx| s.over(c, cx)));
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(c.bg)
            .text_color(c.text)
            .text_size(px(14.))
            .child(self.header(c, cx))
            .child(self.body(c, cx))
            .children(over.flatten())
            .children(self.toast.as_ref().map(|(text, failed, _)| {
                div()
                    .absolute()
                    .bottom(px(20.))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .px_8()
                    .child(
                        div()
                            .px_4()
                            .py_2()
                            .rounded(px(10.))
                            .shadow_lg()
                            .bg(if *failed { c.red } else { c.text })
                            .text_color(if *failed { rgb(0xffffff).into() } else { c.bg })
                            .child(text.clone()),
                    )
            }))
    }
}

/// Covers the pane while files are held over it
fn drop_here(device: String, c: Colors) -> impl IntoElement {
    div()
        .absolute()
        .inset_0()
        .m_3()
        .rounded(px(14.))
        .border_2()
        .border_dashed()
        .border_color(c.accent)
        .bg(c.bg.opacity(0.94))
        .flex()
        .items_center()
        .justify_center()
        .text_xl()
        .font_weight(FontWeight::SEMIBOLD)
        .invisible()
        .group_drag_over::<ExternalPaths>("pane", |d| d.visible())
        .child(trf("Drop to send to {device}", &[("device", &device)]))
}

pub fn dot(color: Hsla) -> impl IntoElement {
    div().size(px(9.)).flex_none().rounded_full().bg(color)
}

fn card(c: Colors) -> gpui::Div {
    div()
        .px_4()
        .py_1()
        .rounded(px(12.))
        .bg(c.surface)
        .border_1()
        .border_color(c.border)
}

pub fn side_button(
    id: &'static str,
    icon: IconName,
    label: &'static str,
    c: Colors,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .role(gpui::accesskit::Role::Button)
        .aria_label(label)
        .flex()
        .items_center()
        .gap_3()
        .px_2()
        .h(px(34.))
        .rounded(px(8.))
        .cursor_pointer()
        .hover(|d| d.bg(c.hover))
        .child(Icon::new(icon).small().text_color(c.dim))
        .child(label)
}

/// The response time over the last minutes, with the last minute's in numbers
fn latency(p: &PeerStatus, q: quality::Quality, c: Colors) -> impl IntoElement {
    let color = match q.grade {
        quality::Grade::Good => c.accent,
        quality::Grade::Fair => c.amber,
        quality::Grade::Poor => c.red,
    };
    let history = p.rtt_history.clone();
    // One sample every 2 s
    let span = words::duration(history.len() as u64 * 2);
    let numbers = trf(
        "Jitter {ms} ms · loss {pct}%",
        &[
            ("ms", &q.jitter_ms.unwrap_or(0)),
            ("pct", &format!("{:.0}", q.loss_pct)),
        ],
    );
    let now = p.rtt_ms.or(q.rtt_ms).map(|ms| format!("{ms} ms"));
    card(c)
        .py_3()
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(div().text_color(c.dim).child(tr("Response time")))
                .children(now.map(|t| div().font_weight(FontWeight::SEMIBOLD).child(t)))
                .child(div().flex_1())
                .child(div().text_sm().text_color(c.dim).child(numbers)),
        )
        .child(
            canvas(
                |_, _, _| (),
                move |b, _, window, _| {
                    let top = f32::from(peak(&history));
                    let step = b.size.width / (history.len().max(2) - 1) as f32;
                    let mut line = PathBuilder::stroke(px(1.6));
                    let mut drawing = false;
                    for (i, &r) in history.iter().enumerate() {
                        // A ping without an answer is a gap
                        if r == quality::NO_ANSWER {
                            drawing = false;
                            continue;
                        }
                        let at = point(
                            b.left() + step * i as f32,
                            b.bottom() - b.size.height * (f32::from(r) / top).min(1.0),
                        );
                        if drawing {
                            line.line_to(at);
                        } else {
                            line.move_to(at);
                        }
                        drawing = true;
                    }
                    if let Ok(line) = line.build() {
                        window.paint_path(line, color);
                    }
                },
            )
            .w_full()
            .h(px(64.))
            .mt_3(),
        )
        .child(
            div()
                .mt_1()
                .text_xs()
                .text_color(c.dim)
                .child(trf("The last {time}", &[("time", &span)])),
        )
}

/// The top of the graph: the slowest answer and some air, and never so little
/// that a steady line looks wild
fn peak(history: &[u16]) -> u16 {
    let max = history.iter().filter(|&&r| r != quality::NO_ANSWER).max();
    let max = max.copied().unwrap_or(0);
    max.saturating_add(max / 5).max(20)
}

fn transfer(s: &Send, c: Colors) -> impl IntoElement + use<> {
    let args: [(&str, &dyn std::fmt::Display); 2] = [("name", &s.name), ("device", &s.device)];
    let (text, detail, value, color) = match &s.state {
        State::Queued => (s.name.clone(), None, None, c.text),
        State::Running(Step::Compressing, _) => {
            (trf("Compressing {name}…", &args), None, None, c.text)
        }
        State::Running(Step::Waiting, _) => (
            trf("Waiting for {device} to accept {name}…", &args),
            None,
            None,
            c.text,
        ),
        State::Running(Step::Sending { done, total }, since) => {
            let part = *done as f32 / (*total).max(1) as f32;
            let size = format!("{} / {}", words::bytes(*done), words::bytes(*total));
            let detail = match time_left(*done, *total, since.elapsed()) {
                Some(secs) => {
                    let left = words::duration(secs);
                    format!("{size} · {}", trf("{time} left", &[("time", &left)]))
                }
                None => size,
            };
            (
                trf("Sending {name} to {device}…", &args),
                Some(detail),
                Some(part * 100.0),
                c.text,
            )
        }
        State::Done(text, failed) => {
            let color = if *failed { c.red } else { c.dim };
            (text.clone(), None, None, color)
        }
    };
    div()
        .py_2()
        .child(div().text_color(color).child(text))
        .children(value.map(|v| {
            div()
                .my_1()
                .child(Progress::new(SharedString::from(format!("send-{}", s.id))).value(v))
        }))
        .children(detail.map(|t| div().text_xs().text_color(c.dim).child(t)))
}

/// Seconds, once it has run long enough to tell
fn time_left(done: u64, total: u64, elapsed: Duration) -> Option<u64> {
    if done == 0 || elapsed < Duration::from_secs(2) {
        return None;
    }
    let left = total.saturating_sub(done) as f64;
    Some((left * elapsed.as_secs_f64() / done as f64).ceil() as u64)
}

/// By its name or address, whatever the case
fn matches(p: &PeerStatus, wanted: &str) -> bool {
    let wanted = wanted.trim().to_lowercase();
    p.hostname.to_lowercase().contains(&wanted) || p.ip.to_string().contains(&wanted)
}

/// Starts the tray app beside this one, for `what`
fn start_tray(what: Ask) -> std::io::Result<()> {
    let flag = format!("--{}", what.word());
    let me = std::env::current_exe()?;
    // Inside retail.app: Contents/Helpers/retail.app/Contents/MacOS/retail-app
    let outer = me
        .ancestors()
        .filter(|a| a.extension().is_some_and(|e| e == "app"))
        .last();
    let mut cmd = match outer {
        Some(app) => {
            let mut c = std::process::Command::new("/usr/bin/open");
            c.arg("-a").arg(app).arg("--args");
            c
        }
        None => std::process::Command::new(me.with_file_name(if cfg!(windows) {
            "retail-tray.exe"
        } else {
            "retail-tray"
        })),
    };
    cmd.arg(flag).spawn().map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{FileDropEvent, TestAppContext, VisualTestContext};
    use gpui_component::Root;

    fn peer(name: &str) -> PeerStatus {
        serde_json::from_value(serde_json::json!({
            "hostname": name, "ip": "100.64.0.7", "online": true, "endpoint": null,
            "node_key": Key([7; 32]), "candidates": [], "last_handshake_secs": null,
            "tx_bytes": 0, "rx_bytes": 0
        }))
        .unwrap()
    }

    #[test]
    fn devices_are_found_by_name_and_address() {
        let p = peer("거실-Mac");
        for found in ["", " 거실", "mac", "64.0.7"] {
            assert!(matches(&p, found), "{found:?}");
        }
        assert!(!matches(&p, "windows"));
    }

    #[test]
    fn time_left_waits_for_a_measure() {
        assert_eq!(time_left(0, 100, Duration::from_secs(9)), None);
        assert_eq!(time_left(50, 100, Duration::from_secs(1)), None);
        assert_eq!(time_left(25, 100, Duration::from_secs(10)), Some(30));
    }

    #[test]
    fn the_graph_leaves_out_lost_pings() {
        assert_eq!(peak(&[3, quality::NO_ANSWER, 4]), 20);
        assert_eq!(peak(&[100, 50]), 120);
        assert_eq!(peak(&[]), 20);
    }

    fn devices() -> StatusResponse {
        // Two devices, the second with a Korean name
        let mut one = peer("windows");
        one.ip = [127, 0, 0, 7].into();
        let mut two = peer("거실-Mac");
        two.ip = [127, 0, 0, 8].into();
        two.node_key = Key([8; 32]);
        serde_json::from_value(serde_json::json!({
            "state": "running", "server": "https://vpn.example", "control_connected": true,
            "self_node": null, "peers": [one, two], "last_error": null
        }))
        .unwrap()
    }

    fn window(cx: &mut TestAppContext) -> (Entity<Main>, &mut VisualTestContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            Sends::init(cx);
        });
        let mut main = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Main::new(window, cx));
            main = Some(view.clone());
            Root::new(view, window, cx)
        });
        let main = main.unwrap();
        cx.run_until_parked();
        let status = devices();
        main.update(cx, |m, cx| m.on_status(Ok(status), cx));
        cx.run_until_parked();
        (main, cx)
    }

    #[gpui::test]
    fn a_click_chooses_a_device_and_the_filter_takes_korean(cx: &mut TestAppContext) {
        let (main, cx) = window(cx);
        assert_eq!(main.read_with(cx, |m, _| m.selected), Some(Key([7; 32])));
        let row = cx.debug_bounds("device-127.0.0.8").unwrap();
        cx.simulate_click(row.center(), Default::default());
        assert_eq!(main.read_with(cx, |m, _| m.selected), Some(Key([8; 32])));

        let filter = main.read_with(cx, |m, _| m.filter.clone());
        cx.update(|window, cx| filter.update(cx, |f, cx| f.focus(window, cx)));
        cx.simulate_input("거실");
        cx.run_until_parked();
        assert_eq!(filter.read_with(cx, |f, _| f.value().to_string()), "거실");
        assert!(cx.debug_bounds("device-127.0.0.8").is_some());
        assert!(cx.debug_bounds("device-127.0.0.7").is_none());
    }

    #[gpui::test]
    fn dropped_files_go_to_the_device_under_them(cx: &mut TestAppContext) {
        let (_, cx) = window(cx);
        let row = cx.debug_bounds("device-127.0.0.8").unwrap().center();
        let pane = cx.debug_bounds("pane").unwrap().center();
        for position in [pane, row] {
            let paths = ExternalPaths([PathBuf::from("/no/such/file")].into_iter().collect());
            cx.simulate_event(FileDropEvent::Entered { position, paths });
            cx.simulate_event(FileDropEvent::Pending { position });
            cx.simulate_event(FileDropEvent::Submit { position });
            cx.run_until_parked();
        }
        let sent = cx.update(|_, cx| {
            let sends = Sends::global(cx);
            let sends = sends.read(cx);
            sends
                .list
                .iter()
                .map(|s| s.device.clone())
                .collect::<Vec<_>>()
        });
        assert_eq!(sent, ["windows", "거실-Mac"]);
    }

    fn hosted() -> retail_proto::api::ServerStatus {
        serde_json::from_value(serde_json::json!({
            "running": true, "port": 443, "public": "203.0.113.5:443", "lan": [],
            "port_mapping": null, "warning": null, "domain": null, "last_error": null,
            "nodes": [{"id": 3, "hostname": "맥북", "os": "macos", "ip": "100.64.0.3",
                       "online": true, "exit_node": false, "last_seen": null},
                      {"id": 4, "hostname": "아이폰", "os": "wireguard", "ip": "100.64.0.4",
                       "online": true, "exit_node": false, "last_seen": null, "wireguard": true}],
            "invites": [{"id": 5, "reusable": true, "used": false, "expires_at": i64::MAX,
                         "created_at": 0, "name": "가족"}]
        }))
        .unwrap()
    }

    #[gpui::test]
    fn the_server_page_opens_in_the_window_and_forgets_codes(cx: &mut TestAppContext) {
        let (main, cx) = window(cx);
        let click = |cx: &mut VisualTestContext, what: &'static str| {
            let at = cx.debug_bounds(what).unwrap_or_else(|| panic!("no {what}"));
            cx.simulate_click(at.center(), Default::default());
            cx.run_until_parked();
        };
        assert!(cx.debug_bounds("hosted").is_none());
        click(cx, "server");
        // Opening it asked the daemon, and none answers here
        main.update(cx, |m, cx| m.on_status(Ok(devices()), cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("hosted").is_some());

        let server = main.read_with(cx, |m, _| m.server.clone());
        server.update(cx, |s, cx| s.answer(hosted(), cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("remove-3").is_some());
        click(cx, "Invites");
        assert!(cx.debug_bounds("invite-5").is_some());
        assert!(cx.debug_bounds("remove-3").is_none());
        click(cx, "new-invite");
        cx.simulate_input("친구");
        cx.run_until_parked();
        assert_eq!(
            server.read_with(cx, |s, _| s.open_parts()),
            (false, true, false)
        );

        server.update(cx, |s, cx| s.show_code("retail1.test", cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("code").is_some());
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(cx.debug_bounds("code").is_none());

        // Back to the devices: no code is kept
        server.update(cx, |s, cx| s.show_code("retail1.test", cx));
        main.update_in(cx, |m, window, cx| m.open(Page::Devices, window, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("hosted").is_none());
        assert_eq!(
            server.read_with(cx, |s, _| s.open_parts()),
            (false, false, false)
        );
    }

    #[gpui::test]
    fn a_phone_is_named_then_its_settings_shown_once(cx: &mut TestAppContext) {
        let (main, cx) = window(cx);
        main.update_in(cx, |m, window, cx| m.open(Page::Server, window, cx));
        let server = main.read_with(cx, |m, _| m.server.clone());
        cx.run_until_parked();
        main.update(cx, |m, cx| m.on_status(Ok(devices()), cx));
        cx.run_until_parked();
        server.update(cx, |s, cx| s.answer(hosted(), cx));
        cx.run_until_parked();
        let click = |cx: &mut VisualTestContext, what: &'static str| {
            let at = cx.debug_bounds(what).unwrap_or_else(|| panic!("no {what}"));
            cx.simulate_click(at.center(), Default::default());
            cx.run_until_parked();
        };
        let parts = |cx: &VisualTestContext| server.read_with(cx, |s, _| s.open_parts());
        // Only a phone gets new settings here, and that takes two clicks
        assert!(cx.debug_bounds("phone-3").is_none());
        click(cx, "phone-4");
        assert_eq!(parts(cx), (false, false, true));
        click(cx, "new-phone");
        cx.simulate_input("새 아이폰");
        cx.run_until_parked();
        assert!(parts(cx).1);
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(!parts(cx).1);
        // One form at a time
        click(cx, "new-phone");
        server.update(cx, |s, cx| s.show_code("retail1.test", cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("code").is_some());
    }

    #[gpui::test]
    fn the_settings_open_in_the_window_and_forget_codes(cx: &mut TestAppContext) {
        let (main, cx) = window(cx);
        let click = |cx: &mut VisualTestContext, what: &'static str| {
            let at = cx.debug_bounds(what).unwrap_or_else(|| panic!("no {what}"));
            cx.simulate_click(at.center(), Default::default());
            cx.run_until_parked();
        };
        let mut joined = devices();
        joined.servers = serde_json::from_value(serde_json::json!([
            {"server": "https://vpn.example", "ip": "100.64.0.2", "current": true},
            {"server": "https://other.example", "ip": "100.64.9.2", "current": false}
        ]))
        .unwrap();
        // Opening the page asks the daemon, and none answers here
        let answer = |cx: &mut VisualTestContext, s: &StatusResponse| {
            let s = s.clone();
            main.update(cx, |m, cx| m.on_status(Ok(s), cx));
            cx.run_until_parked();
        };
        answer(cx, &joined);
        click(cx, "settings");
        answer(cx, &joined);
        assert!(cx.debug_bounds("settings-page").is_some());
        assert!(cx.debug_bounds("devices").is_none());

        // Leaving a network takes two clicks
        let page = main.read_with(cx, |m, _| m.settings.clone());
        click(cx, "forget-1");
        assert!(page.read_with(cx, |s, cx| s.open_parts(cx).2));

        // A code typed in the form does not stay when the page is left
        click(cx, "add-server");
        cx.simulate_input("retail1.test");
        cx.run_until_parked();
        assert_eq!(
            page.read_with(cx, |s, cx| s.open_parts(cx)),
            (true, "retail1.test".into(), false)
        );
        click(cx, "set-back");
        assert!(cx.debug_bounds("settings-page").is_none());
        assert_eq!(
            page.read_with(cx, |s, cx| s.open_parts(cx)),
            (false, String::new(), false)
        );

        // Every part draws, with what it is for
        click(cx, "settings");
        answer(cx, &joined);
        for (part, shows) in [
            ("set-Device", "offer-exit"),
            ("set-General", "language"),
            ("set-About", "update"),
        ] {
            click(cx, part);
            answer(cx, &joined);
            // Official builds exist, so the update button is there
            if part == "set-About" {
                let mut s = joined.clone();
                s.update.supported = true;
                answer(cx, &s);
            }
            assert!(cx.debug_bounds(shows).is_some(), "{part}");
        }
        click(cx, "set-Usage");

        // In no network: the form, and nothing about this device's offers
        let mut out = devices();
        out.state = BackendState::NeedsLogin;
        out.peers.clear();
        answer(cx, &out);
        click(cx, "set-Connection");
        assert!(cx.debug_bounds("join-form").is_some());
        assert!(cx.debug_bounds("set-Device").is_none());
    }

    #[gpui::test]
    fn removing_a_device_takes_two_clicks(cx: &mut TestAppContext) {
        let (main, cx) = window(cx);
        main.update_in(cx, |m, window, cx| m.open(Page::Server, window, cx));
        let server = main.read_with(cx, |m, _| m.server.clone());
        cx.run_until_parked();
        main.update(cx, |m, cx| m.on_status(Ok(devices()), cx));
        cx.run_until_parked();
        server.update(cx, |s, cx| s.answer(hosted(), cx));
        cx.run_until_parked();
        let toast = |cx: &mut VisualTestContext| {
            main.update(cx, |m, _| m.toast.take())
                .map(|t| t.0.to_string())
        };
        toast(cx);
        for (armed, asked) in [(true, false), (false, true)] {
            let button = cx.debug_bounds("remove-3").unwrap().center();
            cx.simulate_click(button, Default::default());
            cx.run_until_parked();
            let waits = server.read_with(cx, |s, _| s.open_parts().2);
            assert_eq!(waits, armed);
            // No daemon answers here, which is said once it was asked
            assert_eq!(toast(cx).is_some(), asked);
        }
    }
}
