//! Tray app: a status icon with a custom-drawn popup, plus settings and server
//! windows (no native widgets, no web view), all talking to retaild over the
//! local API.
//!
//! `retail-tray --preview out.png [--settings | --server] [--dark] [--lang <en|ko|ja|zh|es>] [--state <name>]`
//! renders a window to a PNG without opening it. Popup states are `connected`,
//! `stopped`, `login`, `offline`, `many`, `exit`, `exit-menu`, `exits` and
//! `gear`. Settings
//! adds `change`. The server window takes `idle`, `running`, `many`, `cgnat`,
//! `tunnel`, `invite-menu`, and the form for an invite as `create`,
//! `create-group`, `create-mine`, `create-many` or `create-once`.
//! `--setup [--os windows|macos|linux]` draws the installer: `welcome`,
//! `update`, `join`, `switch`, `network`, `network-error`, `working`, `done`,
//! `done-joined` or `failed`.
//! `--show` opens the main app (retail-app), as the app menu entry does;
//! `--popup`, `--settings` and `--server` open a window here. A tray app that
//! already runs does it instead.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod api;
mod app_entry;
mod chrome;
mod dashboard;
mod draw;
mod edit;
mod files;
mod icon;
mod input;
mod install;
#[cfg(target_os = "macos")]
mod mac;
mod main_app;
mod notice;
mod page;
mod pathwatch;
mod settings;
mod setup;
mod ssh;
mod sysproxy;
mod text;
mod tray;
mod trust;
mod ui;

use retail_client::local::Failure;
use retail_client::single::{self, Ask};
use retail_client::trust::Do;
use retail_client::{config, i18n};
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use retail_proto::api::{BackendState, SshAccess, StatusResponse};
use tiny_skia::Pixmap;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, KeyEvent, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::monitor::MonitorHandle;
use winit::window::{Theme, Window, WindowAttributes, WindowId, WindowLevel};

use crate::api::{ActionKind, ApiEvent, Command, Origin, ServerCommand};
use crate::config::{Config, ThemePref};
use crate::dashboard::{DashAction, Dashboard};
use crate::i18n::{LangPref, tr, trf};
use crate::page::Turn;
use crate::settings::{AUTH_KEY, DEVICE, SERVER, Settings, SettingsAction};
use crate::text::Fonts;
use crate::tray::{Anchor, Tray};
use crate::ui::{Action, Ui, View};

// A few events a second at most, so their size does not matter
#[allow(clippy::large_enum_variant)]
pub enum UserEvent {
    TrayClicked(Anchor),
    /// Started again (the app menu entry, the installer), or asked by the
    /// main app for one of the windows here
    Asked(Ask),
    Api(ApiEvent),
    /// Shows or updates the notice with this key (files.rs)
    Notice(String, notice::Body),
    /// The answer to this request for a terminal did not arrive
    AskAgain(u64),
    /// The same for a question about the network's devices
    TrustAgain(String),
    /// A terminal that a notice tells of was closed
    Closed,
    /// The question in the notice with this key is over: it closes if it is
    /// still asking
    Unasked(String),
}

/// A notice and its window
struct NoticeWin {
    n: notice::Notice,
    c: Canvas,
    /// Drawn while its buttons did not work yet
    waits: bool,
}

struct Canvas {
    window: Rc<Window>,
    surface: softbuffer::Surface<Rc<Window>, Rc<Window>>,
    _context: softbuffer::Context<Rc<Window>>,
    pixmap: Option<Pixmap>,
}

impl Canvas {
    fn new(el: &ActiveEventLoop, attrs: WindowAttributes) -> Result<Self, String> {
        let window = Rc::new(el.create_window(attrs).map_err(|e| e.to_string())?);
        let context = softbuffer::Context::new(window.clone()).map_err(|e| e.to_string())?;
        let surface =
            softbuffer::Surface::new(&context, window.clone()).map_err(|e| e.to_string())?;
        Ok(Canvas {
            window,
            surface,
            _context: context,
            pixmap: None,
        })
    }

    fn id(&self) -> WindowId {
        self.window.id()
    }

    fn scale(&self) -> f64 {
        self.window.scale_factor()
    }

    fn present(&mut self, width: f32, height: f32, render: impl FnOnce(&mut Pixmap, f32)) {
        let want = LogicalSize::new(width as f64, height as f64).to_physical::<u32>(self.scale());
        let inner = self.window.inner_size();
        if inner != want {
            let _ = self.window.request_inner_size(want);
        }
        let (w, h) = (inner.width.max(1), inner.height.max(1));
        let (Some(nw), Some(nh)) = (NonZeroU32::new(w), NonZeroU32::new(h)) else {
            return;
        };
        if self.surface.resize(nw, nh).is_err() {
            return;
        }
        let pix = match &mut self.pixmap {
            Some(pix) if pix.width() == w && pix.height() == h => pix,
            slot => slot.insert(Pixmap::new(w, h).expect("non-zero size")),
        };
        render(pix, self.window.scale_factor() as f32);
        let Ok(mut buf) = self.surface.buffer_mut() else {
            return;
        };
        for (dst, src) in buf.iter_mut().zip(pix.pixels()) {
            *dst = (src.red() as u32) << 16 | (src.green() as u32) << 8 | src.blue() as u32;
        }
        let _ = buf.present();
    }
}

struct App {
    proxy: EventLoopProxy<UserEvent>,
    fonts: Fonts,
    ui: Ui,
    settings: Settings,
    config: Config,
    popup: Option<Canvas>,
    settings_win: Option<Canvas>,
    dashboard: Dashboard,
    dashboard_win: Option<Canvas>,
    notices: Vec<NoticeWin>,
    /// Devices dropping to the relay and coming back, for notices
    path_watch: pathwatch::PathWatch,
    ssh_watch: ssh::Watch,
    trust_watch: trust::Watch,
    /// The notice about another VPN was shown for this conflict
    conflict_told: bool,
    tray: Option<Tray>,
    commands: mpsc::Sender<Command>,
    api: SocketAddr,
    fast_poll: Arc<AtomicBool>,
    dashboard_poll: Arc<AtomicBool>,
    hidden_at: Option<Instant>,
    last_anchor: Anchor,
    /// What this was started for, if by the user
    asked_on_start: Option<Ask>,
    system_dark: bool,
    mods: ModifiersState,
    /// When this process started, to tell an updated program file from ours
    started: std::time::SystemTime,
    /// Shown the new-release notice this run
    notice_pending: bool,
    /// How starting retaild with administrator permission went
    start_result: Arc<Mutex<Option<Result<(), String>>>>,
}

impl App {
    fn popup_visible(&self) -> bool {
        self.popup
            .as_ref()
            .is_some_and(|p| p.window.is_visible().unwrap_or(false))
    }

    fn update_poll_rate(&self) {
        let windows =
            self.popup_visible() || self.settings_win.is_some() || self.dashboard_win.is_some();
        self.fast_poll.store(windows, Ordering::Relaxed);
        self.dashboard_poll
            .store(self.dashboard_win.is_some(), Ordering::Relaxed);
    }

    fn dark(&self) -> bool {
        match self.config.theme {
            ThemePref::System => self.system_dark,
            ThemePref::Light => false,
            ThemePref::Dark => true,
        }
    }

    fn apply_theme(&mut self) {
        let dark = self.dark();
        self.ui.dark = dark;
        self.settings.dark = dark;
        self.dashboard.dark = dark;
        for w in &mut self.notices {
            w.n.dark = dark;
            w.c.window.request_redraw();
        }
        self.settings.theme = self.config.theme;
        let theme = match self.config.theme {
            ThemePref::System => None,
            ThemePref::Light => Some(Theme::Light),
            ThemePref::Dark => Some(Theme::Dark),
        };
        for w in [&self.settings_win, &self.dashboard_win]
            .into_iter()
            .flatten()
        {
            w.window.set_theme(theme);
        }
        self.redraw_all();
    }

    fn show_notice(&mut self, el: &ActiveEventLoop, key: String, body: notice::Body) {
        if let Some(w) = self.notices.iter_mut().find(|w| w.n.key == key) {
            w.n.set(body);
        } else {
            let n = notice::Notice::new(key, body, self.dark());
            let h = n.height(&self.fonts);
            let attrs = Window::default_attributes()
                .with_title("retail")
                .with_decorations(false)
                .with_resizable(false)
                .with_active(false)
                .with_window_level(WindowLevel::AlwaysOnTop)
                .with_inner_size(LogicalSize::new(notice::WIDTH as f64, h as f64));
            #[cfg(windows)]
            let attrs = {
                use winit::platform::windows::WindowAttributesExtWindows;
                attrs.with_skip_taskbar(true)
            };
            match Canvas::new(el, attrs) {
                Ok(c) => {
                    #[cfg(windows)]
                    round_corners(&c.window);
                    #[cfg(target_os = "macos")]
                    mac::show_everywhere(&c.window);
                    let waits = false;
                    self.notices.push(NoticeWin { n, c, waits });
                }
                Err(e) => return eprintln!("retail-tray: cannot show a notice: {e}"),
            }
        }
        self.place_notices();
    }

    /// Stacks the notices at the screen's corner: the newest nearest it.
    /// Bottom right (above the taskbar), or top right under macOS's menu bar.
    fn place_notices(&mut self) {
        let Some(m) = self
            .notices
            .first()
            .and_then(|w| w.c.window.primary_monitor())
        else {
            return;
        };
        let scale = m.scale_factor();
        let size = m.size().to_logical::<f64>(scale);
        let origin = m.position().to_logical::<f64>(scale);
        let x = origin.x + size.width - notice::WIDTH as f64 - 16.0;
        let mut offset = if cfg!(target_os = "macos") {
            36.0
        } else {
            64.0
        };
        for w in self.notices.iter_mut().rev() {
            let h = w.n.height(&self.fonts) as f64;
            let y = if cfg!(target_os = "macos") {
                origin.y + offset
            } else {
                origin.y + size.height - offset - h
            };
            offset += h + 10.0;
            let _ =
                w.c.window
                    .request_inner_size(LogicalSize::new(notice::WIDTH as f64, h));
            w.c.window.set_outer_position(LogicalPosition::new(x, y));
            w.n.placed(x, y, h);
            w.c.window.request_redraw();
        }
    }

    fn close_notice(&mut self, i: usize) {
        self.notices.remove(i);
        self.place_notices();
    }

    fn redraw_notice(&mut self, i: usize) {
        let fonts = &self.fonts;
        let Some(w) = self.notices.get_mut(i) else {
            return;
        };
        let h = w.n.height(fonts);
        w.waits = w.n.settles().is_some();
        let n = &mut w.n;
        w.c.present(notice::WIDTH, h, |pix, scale| n.render(fonts, pix, scale));
    }

    fn notice_event(&mut self, i: usize, event: WindowEvent) {
        let scale = self.notices[i].c.scale();
        match event {
            WindowEvent::RedrawRequested
            | WindowEvent::ScaleFactorChanged { .. }
            | WindowEvent::Resized(_) => self.redraw_notice(i),
            WindowEvent::CursorMoved { position, .. } => {
                let w = &mut self.notices[i];
                w.n.cursor = Some(((position.x / scale) as f32, (position.y / scale) as f32));
                w.n.hold();
                self.redraw_notice(i);
            }
            WindowEvent::CursorLeft { .. } => {
                self.notices[i].n.cursor = None;
                self.redraw_notice(i);
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                let w = &self.notices[i];
                let Some((x, y)) = w.n.cursor else { return };
                let api = self.api;
                match w.n.action_at(x, y) {
                    Some(notice::Action::Accept(id, name, guest)) => {
                        std::thread::spawn(move || files::accept(api, id, &name, guest));
                    }
                    Some(notice::Action::Decline(id)) => {
                        std::thread::spawn(move || files::decline(api, id));
                        self.close_notice(i);
                    }
                    Some(notice::Action::Answer(id, device, answer)) => {
                        self.close_notice(i);
                        self.answer_request(id, device, answer);
                    }
                    Some(notice::Action::Trust(what)) => {
                        let key = w.n.key.clone();
                        self.close_notice(i);
                        match what {
                            Do::Tell(action) => self.tell_trust(key, action),
                            Do::Look => {
                                let _ = self.proxy.send_event(UserEvent::Asked(Ask::Show));
                            }
                        }
                    }
                    Some(notice::Action::EndTerminals(ids)) => {
                        self.close_notice(i);
                        self.in_background(move || ssh::end(api, ids));
                    }
                    Some(notice::Action::Show(file)) => {
                        notice::show_in_folder(&file);
                        self.close_notice(i);
                    }
                    Some(notice::Action::Close) => {
                        // Closing a question answers it
                        match w.n.body {
                            notice::Body::Offer { id, .. } => {
                                std::thread::spawn(move || files::decline(api, id));
                            }
                            notice::Body::Request { ref request, .. } => {
                                self.answer_request(request.id, request.node_key, ssh::Answer::No)
                            }
                            _ => {}
                        }
                        self.close_notice(i);
                    }
                    None => {}
                }
            }
            _ => {}
        }
    }

    fn answer_request(&self, id: u64, device: retail_proto::Key, answer: ssh::Answer) {
        let (api, proxy) = (self.api, self.proxy.clone());
        self.in_background(move || {
            let failed = ssh::answer(api, id, device, answer);
            if failed.is_some() {
                let _ = proxy.send_event(UserEvent::AskAgain(id));
            }
            failed
        });
    }

    fn tell_trust(&self, key: String, action: retail_proto::api::TrustAction) {
        let (api, proxy) = (self.api, self.proxy.clone());
        self.in_background(move || match retail_client::trust::act(api, &action) {
            Ok(s) => {
                let _ = proxy.send_event(UserEvent::Api(ApiEvent::Status(Ok(s))));
                None
            }
            Err(text) => {
                let _ = proxy.send_event(UserEvent::TrustAgain(key));
                Some(notice::Body::Done {
                    text,
                    error: true,
                    file: None,
                })
            }
        });
    }

    fn ssh_access(&mut self, req: SshAccess) {
        self.settings.ssh_failed(None);
        let (addr, proxy) = (self.api, self.proxy.clone());
        std::thread::spawn(move || {
            let _ = proxy.send_event(UserEvent::Api(api::ssh_access(addr, &req)));
        });
    }

    /// Runs `work` on a thread of its own, and shows what it has to say
    fn in_background(&self, work: impl FnOnce() -> Option<notice::Body> + Send + 'static) {
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            if let Some(body) = work() {
                let _ = proxy.send_event(UserEvent::Notice(ssh::PROBLEM.into(), body));
            }
        });
    }

    fn create_popup(&mut self, el: &ActiveEventLoop) -> Result<(), String> {
        let attrs = Window::default_attributes()
            .with_title("retail")
            .with_decorations(false)
            .with_resizable(false)
            .with_visible(false)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_inner_size(LogicalSize::new(ui::WIDTH as f64, self.ui.height() as f64));
        #[cfg(windows)]
        let attrs = {
            use winit::platform::windows::WindowAttributesExtWindows;
            attrs.with_skip_taskbar(true)
        };
        let canvas = Canvas::new(el, attrs)?;
        #[cfg(windows)]
        round_corners(&canvas.window);
        self.system_dark = canvas.window.theme().is_some_and(|t| t == Theme::Dark);
        self.popup = Some(canvas);
        self.apply_theme();
        Ok(())
    }

    fn show_popup(&mut self, anchor: Anchor) {
        // Opened another way than by clicking the icon: ask the icon where it is
        let anchor = if anchor.is_known() {
            anchor
        } else {
            self.tray
                .as_ref()
                .and_then(|t| t.anchor())
                .unwrap_or(anchor)
        };
        let Some(p) = &self.popup else { return };
        self.ui.set_animations(popup_animations_enabled());
        self.ui.arrange();
        let size =
            LogicalSize::new(ui::WIDTH as f64, self.ui.height() as f64).to_physical(p.scale());
        let _ = p.window.request_inner_size(size);
        p.window.set_outer_position(place(&p.window, anchor, size));
        p.window.set_visible(true);
        p.window.focus_window();
        p.window.request_redraw();
        self.update_poll_rate();
        let _ = self.commands.send(Command::Refresh);
    }

    fn hide_popup(&mut self) {
        if let Some(p) = &mut self.popup {
            p.window.set_visible(false);
            // Free the framebuffer while hidden since it is cheap to recreate
            p.pixmap = None;
        }
        self.ui.cursor = None;
        self.ui.gear = false;
        self.ui.exits = false;
        self.ui.set_animations(false);
        self.hidden_at = Some(Instant::now());
        self.update_poll_rate();
    }

    fn redraw_popup(&mut self) {
        if !self.popup_visible() {
            return;
        }
        let (ui, fonts) = (&mut self.ui, &self.fonts);
        let h = ui.height();
        let now = Instant::now();
        if let Some(p) = &mut self.popup {
            p.present(ui::WIDTH, h, |pix, scale| ui.render(fonts, pix, scale, now));
        }
    }

    fn run_action(&mut self, el: &ActiveEventLoop, action: Action) {
        match action {
            Action::Toggle => {
                let View::Status(s) = &self.ui.view else {
                    return;
                };
                let on = s.state == BackendState::Running;
                if on {
                    let _ = self.commands.send(Command::Down);
                } else if let Some(server) = s.server.clone() {
                    let cmd = Command::Up {
                        server,
                        auth_key: None,
                        hostname: None,
                        invite: None,
                        origin: Origin::Popup,
                    };
                    let _ = self.commands.send(cmd);
                }
                self.ui.pending = Some((!on, Instant::now()));
            }
            Action::Copy(text) => {
                self.ui.menu = None;
                let ok = arboard::Clipboard::new()
                    .and_then(|mut c| c.set_text(text.clone()))
                    .is_ok();
                let msg = if ok {
                    trf("Copied {text}", &[("text", &text)])
                } else {
                    tr("Can't use the clipboard").into()
                };
                self.ui.toast = Some((msg, Instant::now()));
            }
            Action::Wake(name) => {
                self.ui.menu = None;
                let _ = self.commands.send(Command::Wake(name));
            }
            Action::Send(ip, name) => {
                self.ui.menu = None;
                self.hide_popup();
                files::choose_and_send(ip, name);
            }
            Action::Terminal(device) => {
                self.ui.menu = None;
                self.hide_popup();
                self.in_background(move || ssh::open(&device));
            }
            Action::OpenApp => {
                self.hide_popup();
                self.on_ask(el, Ask::Show);
            }
            Action::Reconnect => {
                self.ui.gear = false;
                let View::Status(s) = &self.ui.view else {
                    return;
                };
                let Some(server) = s.server.clone() else {
                    return;
                };
                // Connecting while connected starts anew. In one step: should
                // this program end meanwhile, it does not stay off
                let _ = self.commands.send(Command::Up {
                    server,
                    auth_key: None,
                    hostname: None,
                    invite: None,
                    origin: Origin::Popup,
                });
                self.ui.toast = Some((tr("Reconnecting…").into(), Instant::now()));
            }
            Action::OpenSettings => {
                self.ui.gear = false;
                self.hide_popup();
                self.open_settings(el);
            }
            Action::OpenServer => {
                self.ui.gear = false;
                self.hide_popup();
                self.open_dashboard(el);
            }
            Action::Quit => {
                // Its icon goes with it (exit skips the destructors, and
                // Windows would keep showing it until the pointer passes)
                self.tray = None;
                std::process::exit(0)
            }
            Action::Menu(key) => {
                self.ui.gear = false;
                self.ui.exits = false;
                self.ui.menu = if self.ui.menu == Some(key) {
                    None
                } else {
                    Some(key)
                };
            }
            Action::Exits => {
                self.ui.menu = None;
                self.ui.gear = false;
                self.ui.exits = !self.ui.exits;
            }
            Action::Gear => {
                self.ui.menu = None;
                self.ui.exits = false;
                self.ui.gear = !self.ui.gear;
            }
            Action::Dismiss => {
                self.ui.menu = None;
                self.ui.exits = false;
                self.ui.gear = false;
            }
            Action::Update => {
                let _ = self.commands.send(Command::InstallUpdate);
            }
            Action::StartDaemon => self.start_daemon(),
            Action::SetExit(key) => {
                self.ui.menu = None;
                self.ui.exits = false;
                let req = retail_proto::api::PrefsRequest {
                    exit_node: Some(key),
                    ..Default::default()
                };
                let _ = self.commands.send(Command::Prefs {
                    req,
                    origin: Origin::Popup,
                });
            }
        }
    }

    fn open_settings(&mut self, el: &ActiveEventLoop) {
        if let Some(s) = &self.settings_win {
            s.window.focus_window();
            return;
        }
        self.settings.prefill();
        let theme = match self.config.theme {
            ThemePref::System => None,
            ThemePref::Light => Some(Theme::Light),
            ThemePref::Dark => Some(Theme::Dark),
        };
        // A screen too short for the page gets a window that fits, which scrolls
        self.settings.page.scroll = 0.0;
        self.settings.page.max_view = screen_height(el).map_or(f32::MAX, |h| {
            // The taskbar or menu bar and the title bar stay clear
            (h - 96.0 - chrome::top()).max(320.0)
        });
        let view = self.settings.view_height();
        let mut attrs = Window::default_attributes()
            .with_title("retail Settings")
            .with_resizable(false)
            .with_theme(theme)
            .with_inner_size(LogicalSize::new(
                settings::WIDTH as f64,
                (view + chrome::top()) as f64,
            ));
        attrs = chrome::attributes(attrs);
        if let Some(m) = el.primary_monitor() {
            let ms = m.size().to_logical::<f64>(m.scale_factor());
            let mp = m.position().to_logical::<f64>(m.scale_factor());
            attrs = attrs.with_position(LogicalPosition::new(
                mp.x + (ms.width - settings::WIDTH as f64) / 2.0,
                mp.y + ((ms.height - (view + chrome::top()) as f64) / 2.5).max(0.0),
            ));
        }
        match Canvas::new(el, attrs) {
            Ok(c) => {
                chrome::opened(&c.window);
                c.window.focus_window();
                c.window.request_redraw();
                self.settings_win = Some(c);
            }
            Err(e) => eprintln!("retail-tray: cannot open settings: {e}"),
        }
        self.update_poll_rate();
        let _ = self.commands.send(Command::Refresh);
    }

    fn close_settings(&mut self) {
        self.settings_win = None;
        self.settings.focus = None;
        self.settings.point(None);
        self.settings.changing = false;
        self.settings.adding = false;
        self.settings.server_menu = None;
        self.settings.menu = None;
        self.settings.account_open = false;
        self.settings.confirm_logout = None;
        self.settings.ssh_failed(None);
        self.settings.inputs[AUTH_KEY].clear();
        self.update_poll_rate();
    }

    fn redraw_settings(&mut self) {
        let (st, fonts) = (&mut self.settings, &self.fonts);
        st.lay_out(fonts);
        let h = st.view_height() + chrome::top();
        let pointer = st.cursor.map(|p| chrome::to_window(st.page.to_view(p)));
        let dark = st.dark;
        if let Some(w) = &mut self.settings_win {
            w.present(settings::WIDTH, h, |pix, scale| {
                chrome::frame(pix, fonts, scale, settings::WIDTH, dark, pointer, |pix| {
                    st.render_view(fonts, pix, scale)
                })
            });
        }
    }

    fn redraw_all(&mut self) {
        self.redraw_popup();
        self.redraw_settings();
        self.redraw_dashboard();
    }

    fn open_dashboard(&mut self, el: &ActiveEventLoop) {
        if let Some(d) = &self.dashboard_win {
            d.window.focus_window();
            return;
        }
        let theme = match self.config.theme {
            ThemePref::System => None,
            ThemePref::Light => Some(Theme::Light),
            ThemePref::Dark => Some(Theme::Dark),
        };
        // It opens an eighth down the screen, and scrolls where that leaves
        // too little room above the taskbar
        self.dashboard.page.scroll = 0.0;
        self.dashboard.page.max_view = screen_height(el).map_or(f32::MAX, |h| {
            (h * 7.0 / 8.0 - 56.0 - chrome::top()).max(320.0)
        });
        let mut attrs = Window::default_attributes()
            .with_title("retail Server")
            .with_resizable(false)
            .with_theme(theme)
            .with_inner_size(LogicalSize::new(
                dashboard::WIDTH as f64,
                (self.dashboard.view_height() + chrome::top()) as f64,
            ));
        attrs = chrome::attributes(attrs);
        if let Some(m) = el.primary_monitor() {
            let ms = m.size().to_logical::<f64>(m.scale_factor());
            let mp = m.position().to_logical::<f64>(m.scale_factor());
            attrs = attrs.with_position(LogicalPosition::new(
                mp.x + (ms.width - dashboard::WIDTH as f64) / 2.0,
                mp.y + (ms.height / 8.0),
            ));
        }
        match Canvas::new(el, attrs) {
            Ok(c) => {
                chrome::opened(&c.window);
                c.window.focus_window();
                c.window.request_redraw();
                self.dashboard_win = Some(c);
            }
            Err(e) => eprintln!("retail-tray: cannot open the server window: {e}"),
        }
        self.dashboard.message = None;
        self.update_poll_rate();
        let _ = self.commands.send(Command::Server(ServerCommand::Refresh));
    }

    fn close_dashboard(&mut self) {
        self.dashboard_win = None;
        self.dashboard.point(None);
        self.dashboard.confirm_stop = None;
        self.dashboard.confirm_remove = None;
        // Don't keep an invite (a secret) on screen after the window closes
        self.dashboard.shown = None;
        self.dashboard.draft = None;
        self.dashboard.invite_menu = None;
        self.dashboard.invite_note = None;
        self.update_poll_rate();
    }

    fn redraw_dashboard(&mut self) {
        let (d, fonts) = (&mut self.dashboard, &self.fonts);
        if let Some(w) = &mut self.dashboard_win {
            let mut changed = false;
            let pointer = d.cursor.map(|p| chrome::to_window(d.page.to_view(p)));
            let dark = d.dark;
            w.present(
                dashboard::WIDTH,
                d.view_height() + chrome::top(),
                |pix, scale| {
                    chrome::frame(pix, fonts, scale, dashboard::WIDTH, dark, pointer, |pix| {
                        changed = d.render_view(fonts, pix, scale)
                    })
                },
            );
            if changed {
                w.window.request_redraw();
            }
        }
    }

    fn run_dashboard_action(&mut self, action: DashAction) {
        let d = &mut self.dashboard;
        let menu = d.invite_menu.take();
        // Typing goes on in the name while the rest is chosen
        if !matches!(
            action,
            DashAction::FocusName | DashAction::DraftTtl(_) | DashAction::DraftGroup(_)
        ) && let Some(draft) = d.draft.as_mut()
        {
            draft.focused = false;
        }
        match action {
            DashAction::Start => {
                d.busy = Some(Instant::now());
                d.message = None;
                let _ = self.commands.send(Command::Server(ServerCommand::Start));
            }
            DashAction::Stop => {
                if d.stop_armed() {
                    d.confirm_stop = None;
                    d.busy = Some(Instant::now());
                    d.shown = None;
                    let _ = self.commands.send(Command::Server(ServerCommand::Stop));
                } else {
                    d.confirm_stop = Some(Instant::now());
                }
            }
            DashAction::OpenWeb => {
                let _ = self.commands.send(Command::Server(ServerCommand::OpenWeb));
            }
            DashAction::Tunnel(on) => {
                let _ = self
                    .commands
                    .send(Command::Server(ServerCommand::Tunnel(on)));
            }
            DashAction::Remove(id) => {
                if d.remove_armed(id) {
                    d.confirm_remove = None;
                    let _ = self
                        .commands
                        .send(Command::Server(ServerCommand::Remove(id)));
                } else {
                    d.confirm_remove = Some((id, Instant::now()));
                }
            }
            DashAction::NewInvite => {
                d.shown = None;
                d.invite_note = None;
                d.draft = Some(crate::dashboard::Draft {
                    multi: true,
                    ttl: None,
                    groups: Vec::new(),
                    name: crate::input::TextInput::new("", false),
                    focused: true,
                });
                d.bring_into_view = true;
            }
            DashAction::DraftMulti(multi) => {
                if let Some(draft) = d.draft.as_mut() {
                    draft.multi = multi;
                    draft.focused = multi;
                }
            }
            DashAction::DraftTtl(ttl) => {
                if let Some(draft) = d.draft.as_mut() {
                    draft.ttl = ttl;
                }
            }
            DashAction::DraftGroup(id) => {
                if let Some(draft) = d.draft.as_mut() {
                    retail_client::groups::toggle(&mut draft.groups, id);
                }
            }
            DashAction::FocusName => {
                if let Some(draft) = d.draft.as_mut() {
                    draft.focused = true;
                }
            }
            DashAction::CancelDraft => d.draft = None,
            DashAction::CreateInvite => self.create_invite(),
            DashAction::InviteMenu(id) => d.invite_menu = (menu != Some(id)).then_some(id),
            DashAction::ShowCode(id) => {
                let _ = self
                    .commands
                    .send(Command::Server(ServerCommand::Code { id, copy: false }));
            }
            DashAction::CopyCode(id) => {
                let _ = self
                    .commands
                    .send(Command::Server(ServerCommand::Code { id, copy: true }));
            }
            DashAction::NewCode(id) => {
                if let Some(name) = d.invite_name(id) {
                    d.busy = Some(Instant::now());
                    d.creating = Some((trf("Invite '{name}'", &[("name", &name)]), false));
                    d.invite_note = Some((tr("New code made. The old code and the installers that contain it no longer work.").into(), false));
                    d.saved = None;
                    // No groups: it keeps those it has
                    let req = retail_proto::api::InviteRequest {
                        name: Some(name),
                        ..Default::default()
                    };
                    let _ = self
                        .commands
                        .send(Command::Server(ServerCommand::CreateInvite(req)));
                }
            }
            DashAction::Revoke(id) => {
                if d.revoke_armed(id) {
                    d.confirm_revoke = None;
                    d.shown = None;
                    let _ = self
                        .commands
                        .send(Command::Server(ServerCommand::Revoke(id)));
                } else {
                    // Keep the menu open to show the armed item
                    d.confirm_revoke = Some((id, Instant::now()));
                    d.invite_menu = Some(id);
                }
            }
            DashAction::Download(id, variant) => {
                d.saved = None;
                d.invite_note = Some((tr("Preparing the installer… The first one for another system is fetched from GitHub and takes a while.").into(), false));
                let dir = retail_client::server::downloads_dir();
                let _ = self.commands.send(Command::Server(ServerCommand::Package {
                    id,
                    variant: variant.to_string(),
                    dir,
                }));
            }
            DashAction::CopyShown => {
                if let Some(shown) = &d.shown {
                    let ok = arboard::Clipboard::new()
                        .and_then(|mut c| c.set_text(shown.code.clone()))
                        .is_ok();
                    d.invite_note = Some(if ok {
                        (tr("Invite code copied.").into(), false)
                    } else {
                        (tr("Can't use the clipboard").into(), true)
                    });
                }
            }
            DashAction::CloseShown => d.shown = None,
            DashAction::Reveal => {
                if let Some(path) = &d.saved {
                    retail_client::server::reveal(path);
                }
            }
        }
    }

    fn create_invite(&mut self) {
        let d = &mut self.dashboard;
        // Enter asks for it too, whatever is still missing
        if !d.draft_ready() {
            return;
        }
        let Some(draft) = &d.draft else { return };
        let groups = draft.groups.clone();
        let name = draft.name.trimmed().to_string();
        let req = if draft.multi {
            let exists = matches!(&d.status, Some(Ok(s)) if s.invites.iter().any(|i| i.name.as_deref() == Some(name.as_str())));
            if exists {
                d.invite_note = Some((tr("An invite with this name exists: its code was replaced, and the old one no longer works.").into(), false));
            }
            d.creating = Some((trf("Invite '{name}'", &[("name", &name)]), false));
            retail_proto::api::InviteRequest {
                name: Some(name),
                ttl_hours: draft.ttl,
                groups,
                ..Default::default()
            }
        } else {
            d.creating = Some((tr("One-time invite").into(), true));
            retail_proto::api::InviteRequest {
                groups,
                ..Default::default()
            }
        };
        d.busy = Some(Instant::now());
        let _ = self
            .commands
            .send(Command::Server(ServerCommand::CreateInvite(req)));
    }

    fn dashboard_key(&mut self, event: &KeyEvent) {
        let d = &mut self.dashboard;
        if event.logical_key == Key::Named(NamedKey::Escape) {
            if d.invite_menu.take().is_none() && d.draft.take().is_none() {
                d.shown = None;
            }
            return;
        }
        let Some(draft) = d.draft.as_mut() else {
            return;
        };
        if event.logical_key == Key::Named(NamedKey::Enter) {
            self.create_invite();
        } else if draft.focused {
            edit::key(&mut draft.name, event, self.mods);
        }
    }

    /// Host of the server this device uses, unless it is the network hosted here
    fn other_network(&self) -> Option<String> {
        let (View::Status(s), Some(Ok(hosted))) = (&self.ui.view, &self.dashboard.status) else {
            return None;
        };
        retail_client::server::other_network(s, hosted)
    }

    fn run_settings_action(&mut self, action: SettingsAction) {
        let st = &mut self.settings;
        match action {
            SettingsAction::Focus(i) => st.focus = Some(i),
            SettingsAction::Connect => self.connect(),
            SettingsAction::StartChange => {
                st.changing = true;
                st.adding = false;
                st.message = None;
            }
            SettingsAction::Cancel => {
                // From the form back to the list, from the list back to the account
                if st.adding && (st.logged_in() || !st.servers().is_empty()) {
                    st.adding = false;
                } else {
                    st.changing = false;
                    st.adding = false;
                }
                st.message = None;
                st.focus = None;
            }
            SettingsAction::AddServer => {
                st.adding = true;
                st.message = None;
                st.inputs[SERVER].clear();
                st.inputs[AUTH_KEY].clear();
                st.prefill();
                st.focus = Some(SERVER);
            }
            SettingsAction::SwitchServer(server) => {
                if !st.is_busy() {
                    st.busy = Some(Instant::now());
                    st.message = None;
                    let _ = self.commands.send(Command::Switch(server));
                }
            }
            SettingsAction::ServerMenu(_) => {}
            SettingsAction::Tab(tab) => {
                st.tab = tab;
                st.focus = None;
                st.peer_scroll = 0;
                st.page.scroll = 0.0;
            }
            SettingsAction::ForgetServer(server) => {
                st.busy = Some(Instant::now());
                st.message = None;
                let _ = self.commands.send(Command::Forget(server));
            }
            SettingsAction::Logout => {
                if st.logout_armed() {
                    st.confirm_logout = None;
                    st.busy = Some(Instant::now());
                    st.message = None;
                    let _ = self.commands.send(Command::Logout);
                } else {
                    st.confirm_logout = Some(Instant::now());
                }
            }
            SettingsAction::Theme(pref) => {
                self.config = Config::change(|c| c.theme = pref);
                self.apply_theme();
            }
            SettingsAction::TakeOwnFiles(on) => {
                if let Some(server) = self.settings.server() {
                    self.config = Config::change(|c| c.take_own_files(&server, on));
                    self.settings.own_files_from = self.config.own_files_from.clone();
                }
            }
            SettingsAction::Ssh(on) => self.ssh_access(SshAccess {
                on: Some(on),
                ..Default::default()
            }),
            SettingsAction::SshAlwaysOwn(on) => self.ssh_access(SshAccess {
                always_own: Some(on),
                ..Default::default()
            }),
            SettingsAction::FoldAccount => {
                st.account_open = !st.account_open;
                st.confirm_logout = None;
            }
            SettingsAction::Menu(_) => {}
            SettingsAction::Lang(pref) => {
                self.config = Config::change(|c| c.language = pref);
                i18n::set(pref);
                self.settings.lang = pref;
                self.redraw_all();
            }
            SettingsAction::CheckUpdate => {
                st.checking = Some(Instant::now());
                st.message = None;
                let _ = self.commands.send(Command::CheckUpdate);
            }
            SettingsAction::StartDaemon => self.start_daemon(),
            SettingsAction::FoldError => st.error_open = !st.error_open,
            SettingsAction::CopyError => {
                let text = st.full_error().unwrap_or_default().to_string();
                let set = |mut c: arboard::Clipboard| c.set_text(text);
                st.error_copied = arboard::Clipboard::new().and_then(set).is_ok();
            }
            SettingsAction::InstallUpdate => {
                st.message = None;
                let _ = self.commands.send(Command::InstallUpdate);
            }
            SettingsAction::AutoUpdate(on) => {
                let req = retail_proto::api::PrefsRequest {
                    auto_update: Some(on),
                    ..Default::default()
                };
                let _ = self.commands.send(Command::Prefs {
                    req,
                    origin: Origin::Settings,
                });
            }
            SettingsAction::AdvertiseExit(on) => {
                let req = retail_proto::api::PrefsRequest {
                    advertise_exit_node: Some(on),
                    ..Default::default()
                };
                let _ = self.commands.send(Command::Prefs {
                    req,
                    origin: Origin::Settings,
                });
            }
            SettingsAction::OpenRouterPort(on) => {
                let req = retail_proto::api::PrefsRequest {
                    open_router_port: Some(on),
                    ..Default::default()
                };
                let _ = self.commands.send(Command::Prefs {
                    req,
                    origin: Origin::Settings,
                });
            }
            SettingsAction::RelayForOthers(on) => {
                let req = retail_proto::api::PrefsRequest {
                    relay_for_others: Some(on),
                    ..Default::default()
                };
                let _ = self.commands.send(Command::Prefs {
                    req,
                    origin: Origin::Settings,
                });
            }
            SettingsAction::SteadyWifi(on) => {
                let req = retail_proto::api::PrefsRequest {
                    steady_wifi: Some(on),
                    ..Default::default()
                };
                let _ = self.commands.send(Command::Prefs {
                    req,
                    origin: Origin::Settings,
                });
            }
            SettingsAction::UploadLimit(mbit) => {
                let req = retail_proto::api::PrefsRequest {
                    upload_limit_mbit: Some(mbit),
                    ..Default::default()
                };
                let _ = self.commands.send(Command::Prefs {
                    req,
                    origin: Origin::Settings,
                });
            }
        }
    }

    fn connect(&mut self) {
        let st = &mut self.settings;
        if st.is_busy() {
            return;
        }
        let server = st.inputs[SERVER]
            .trimmed()
            .trim_end_matches('/')
            .to_string();
        let auth_key = st.inputs[AUTH_KEY].trimmed().to_string();
        let hostname = st.inputs[DEVICE].trimmed().to_string();
        let hostname = (!hostname.is_empty()).then_some(hostname);
        if server.starts_with("retail1.") {
            st.busy = Some(Instant::now());
            st.message = None;
            st.focus = None;
            let invite = Some(server);
            let cmd = Command::Up {
                server: String::new(),
                auth_key: None,
                hostname,
                invite,
                origin: Origin::Settings,
            };
            let _ = self.commands.send(cmd);
            return;
        }
        if !(server.starts_with("https://") || server.starts_with("http://")) {
            st.message = Some((
                tr("Paste an invite code (retail1.…) or a server address starting with https://")
                    .into(),
                true,
            ));
            st.focus = Some(SERVER);
            return;
        }
        if auth_key.is_empty() {
            st.message = Some((tr("Enter the auth key from the server").into(), true));
            st.focus = Some(AUTH_KEY);
            return;
        }
        st.busy = Some(Instant::now());
        st.message = None;
        st.focus = None;
        let cmd = Command::Up {
            server,
            auth_key: Some(auth_key),
            hostname,
            invite: None,
            origin: Origin::Settings,
        };
        let _ = self.commands.send(cmd);
    }

    fn settings_key(&mut self, event: &KeyEvent) {
        let form = self.settings.show_form();
        let st = &mut self.settings;
        match &event.logical_key {
            Key::Named(NamedKey::Escape) => {
                if st.menu.take().is_some() || st.server_menu.take().is_some() {
                    return;
                }
                if st.focus.take().is_none() {
                    st.changing = false;
                }
                return;
            }
            Key::Named(NamedKey::Tab) if form => {
                let fields = st.form_fields();
                let n = fields.len();
                let at = st.focus.and_then(|f| fields.iter().position(|&i| i == f));
                st.focus = Some(
                    fields[match (at, self.mods.shift_key()) {
                        (None, false) => 0,
                        (None, true) => n - 1,
                        (Some(i), false) => (i + 1) % n,
                        (Some(i), true) => (i + n - 1) % n,
                    }],
                );
                return;
            }
            Key::Named(NamedKey::Enter) if form => {
                self.connect();
                return;
            }
            _ => {}
        }
        let Some(i) = st.focus else { return };
        edit::key(&mut st.inputs[i], event, self.mods);
        st.message = None;
    }

    fn on_status(&mut self, result: Result<StatusResponse, String>) {
        self.ui.daemon.seen(result.as_ref().ok());
        if let Some(Err(e)) = self.start_result.lock().unwrap().take() {
            self.ui.daemon.starting = None;
            self.settings.message = Some((e, true));
        }
        self.settings.daemon = self.ui.daemon.clone();
        self.ui.view = match result {
            Ok(s) => View::Status(Box::new(s)),
            Err(_) => View::Offline,
        };
        self.settings.view = self.ui.view.clone();
        if let View::Status(s) = &self.ui.view {
            let take_own = self.config.takes_own_files(s.server.as_deref());
            files::on_offers(self.api, &s.file_offers, take_own);
            let trust = self.trust_watch.update(s.trust.as_ref());
            for e in (self.ssh_watch.update(s.ssh.as_ref()).into_iter()).chain(trust) {
                match e {
                    ssh::Event::Show(key, body) => {
                        let _ = self.proxy.send_event(UserEvent::Notice(key, body));
                    }
                    ssh::Event::Close(key) => {
                        let _ = self.proxy.send_event(UserEvent::Unasked(key));
                    }
                }
            }
            let open = |id| {
                let sessions = s.ssh.iter().flat_map(|ssh| &ssh.sessions);
                sessions.into_iter().any(|t| t.id == id)
            };
            let mut closed = false;
            for w in &mut self.notices {
                closed |= w.n.still_open(open);
            }
            if closed {
                let _ = self.proxy.send_event(UserEvent::Closed);
            }
            self.settings.ssh_error_seen();
            for e in self.path_watch.update(&s.peers, Instant::now()) {
                let (key, body) = path_notice(&s.peers, e);
                let _ = self.proxy.send_event(UserEvent::Notice(key, body));
            }
            let update = s.update.clone();
            let auto = s.prefs.auto_update;
            let conflict = s.conflict.clone();
            self.tell_conflict(conflict);
            self.after_update();
            // Tell the user about each new release once, unless it installs itself
            if update.available
                && !auto
                && !update.installing
                && update.latest.is_some()
                && update.latest != self.config.notified_update
            {
                self.config = Config::change(|c| c.notified_update = update.latest.clone());
                self.notice_pending = true;
            }
        }
        if std::mem::take(&mut self.notice_pending) && self.popup.is_some() && !self.popup_visible()
        {
            self.show_popup(self.last_anchor);
        }
        if self
            .ui
            .pending
            .is_some_and(|(target, _)| target == self.ui.is_running())
        {
            self.ui.pending = None;
        }
        if let Some(tray) = &self.tray {
            let tooltip = match &self.ui.view {
                View::Status(s) => match (s.state, &s.self_node) {
                    (BackendState::Running, Some(me)) => format!("retail: connected ({})", me.ip),
                    (BackendState::Running, None) => "retail: connected".into(),
                    (BackendState::Stopped, _) => "retail: disconnected".into(),
                    (BackendState::NeedsLogin, _) => "retail: not logged in".into(),
                },
                _ => "retail: daemon not running".into(),
            };
            tray.set_state(self.ui.is_running(), &tooltip);
        }
    }

    /// A notice when another VPN takes the devices' addresses, gone again with
    /// the conflict. Closed by the user, it stays closed until the next one.
    fn tell_conflict(&mut self, conflict: Option<retail_proto::api::AddressConflict>) {
        const KEY: &str = "conflict";
        let Some(c) = conflict else {
            if std::mem::take(&mut self.conflict_told)
                && let Some(i) = self.notices.iter().position(|w| w.n.key == KEY)
            {
                self.close_notice(i);
            }
            return;
        };
        if !std::mem::replace(&mut self.conflict_told, true) {
            let _ = self
                .proxy
                .send_event(UserEvent::Notice(KEY.into(), conflict_notice(&c)));
        }
    }

    /// Starts retaild with administrator permission, away from the window's
    /// thread (the permission prompt waits for the user)
    fn start_daemon(&mut self) {
        if self.ui.daemon.is_starting() {
            return;
        }
        self.ui.daemon.starting = Some(Instant::now());
        self.settings.daemon = self.ui.daemon.clone();
        self.settings.message = None;
        let (result, commands) = (self.start_result.clone(), self.commands.clone());
        std::thread::spawn(move || {
            *result.lock().unwrap() = Some(install::start_daemon());
            let _ = commands.send(Command::Refresh);
        });
    }

    fn on_ask(&mut self, el: &ActiveEventLoop, what: Ask) {
        match what {
            Ask::Show => {
                let why = match main_app::open(&self.proxy) {
                    main_app::Opened::Starting => return,
                    main_app::Opened::Missing => Some(main_app::missing()),
                    main_app::Opened::Failed => Some(main_app::failed()),
                    main_app::Opened::NotForThisSystem => None,
                };
                self.on_ask(el, Ask::Popup);
                if let Some(why) = why {
                    self.show_notice(el, main_app::NOTICE.into(), why);
                }
            }
            Ask::Popup if !self.popup_visible() => self.show_popup(self.last_anchor),
            Ask::Popup => {}
            Ask::Settings => self.open_settings(el),
            Ask::Server => self.open_dashboard(el),
            Ask::Start => self.run_action(el, Action::StartDaemon),
            Ask::Look => {
                self.config = Config::load();
                i18n::set(self.config.language);
                self.settings.lang = self.config.language;
                self.settings.own_files_from = self.config.own_files_from.clone();
                self.apply_theme();
                self.redraw_all();
            }
        }
    }

    /// The daemon or the installer replaced this program's file: start the
    /// new one in its place. Not by version: a reinstall of the same version
    /// brings changes too. The daemon answering means the copying is done.
    fn after_update(&mut self) {
        let Some(dir) = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
        else {
            return;
        };
        let me = dir.join(if cfg!(windows) {
            "retail-tray.exe"
        } else {
            "retail-tray"
        });
        let replaced = std::fs::metadata(&me)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t > self.started);
        if !replaced {
            return;
        }
        // The new one waits for this one to end before it takes over
        #[cfg(target_os = "macos")]
        let started = if app_entry::in_app() {
            app_entry::open(&[REPLACING]).map(drop)
        } else {
            std::process::Command::new(&me)
                .arg(REPLACING)
                .spawn()
                .map(drop)
        };
        #[cfg(not(target_os = "macos"))]
        let started = std::process::Command::new(&me).arg(REPLACING).spawn();
        if started.is_ok() {
            self.tray = None;
            std::process::exit(0);
        }
    }

    fn on_action(
        &mut self,
        origin: Origin,
        kind: ActionKind,
        result: Result<StatusResponse, Failure>,
    ) {
        match (origin, result) {
            (Origin::Settings, Ok(s)) if kind == ActionKind::Update => {
                self.settings.checking = None;
                self.on_status(Ok(s));
            }
            // The switch itself shows the new setting
            (Origin::Settings, Ok(s)) if matches!(kind, ActionKind::Prefs | ActionKind::Ssh) => {
                self.on_status(Ok(s))
            }
            (Origin::Settings, Ok(s)) => {
                let st = &mut self.settings;
                st.busy = None;
                st.message = Some(match kind {
                    ActionKind::Logout => (
                        tr("Logged out. This device's keys were deleted.").into(),
                        false,
                    ),
                    ActionKind::Forget => (tr("Removed from the list.").into(), false),
                    // The update row says how it went
                    ActionKind::Update => (String::new(), false),
                    _ => (
                        trf(
                            "Connected to {server}",
                            &[(
                                "server",
                                &s.server.as_deref().map_or(
                                    tr("the server").to_string(),
                                    retail_client::words::server_label,
                                ),
                            )],
                        ),
                        false,
                    ),
                });
                if kind != ActionKind::Forget {
                    st.changing = false;
                }
                st.adding = false;
                st.inputs[AUTH_KEY].clear();
                self.on_status(Ok(s));
            }
            (Origin::Settings, Err(e)) if kind == ActionKind::Ssh => {
                self.settings.ssh_failed(Some(e.text));
                let _ = self.commands.send(Command::Refresh);
            }
            (Origin::Settings, Err(e)) => {
                if kind == ActionKind::Update {
                    self.settings.checking = None;
                } else if kind != ActionKind::Prefs {
                    self.settings.busy = None;
                }
                self.settings.failed(e);
            }
            (Origin::Popup, Ok(s)) => self.on_status(Ok(s)),
            (Origin::Popup, Err(e)) => {
                self.ui.pending = None;
                self.ui.toast = Some((e.text.replace('\n', ". "), Instant::now()));
            }
        }
    }
}

/// What opens at startup: what this was started for or, without an icon to
/// click, the popup
fn opens_at_start(has_icon: bool, asked: Option<Ask>) -> Option<Ask> {
    asked.or((!has_icon).then_some(Ask::Popup))
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.popup.is_none()
            && let Err(e) = self.create_popup(el)
        {
            eprintln!("retail-tray: cannot create window: {e}");
            el.exit();
            return;
        }
        if self.tray.is_none() {
            #[cfg(target_os = "macos")]
            mac::on_reopen(self.proxy.clone());
            match Tray::new(self.proxy.clone()) {
                Ok(t) => self.tray = Some(t),
                // Without a tray host the popup is a plain window
                Err(e) => eprintln!("retail-tray: {e}"),
            }
            let asked = self.asked_on_start.take();
            if let Some(what) = opens_at_start(self.tray.is_some(), asked) {
                self.on_ask(el, what);
            }
        }
    }

    fn user_event(&mut self, el: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Notice(key, body) => self.show_notice(el, key, body),
            UserEvent::Closed => self.place_notices(),
            UserEvent::AskAgain(id) => self.ssh_watch.ask_again(id),
            UserEvent::TrustAgain(key) => self.trust_watch.ask_again(&key),
            UserEvent::Unasked(key) => {
                if let Some(i) = self
                    .notices
                    .iter()
                    .position(|w| w.n.key == key && w.n.asks())
                {
                    self.close_notice(i);
                }
            }
            UserEvent::Asked(what) => self.on_ask(el, what),
            UserEvent::TrayClicked(anchor) => {
                self.last_anchor = anchor;
                // Clicking the icon first takes focus from the popup and hides it,
                // so don't reopen it right away
                let just_hidden = self
                    .hidden_at
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(300));
                if self.popup_visible() {
                    self.hide_popup();
                } else if !just_hidden {
                    self.show_popup(anchor);
                }
            }
            UserEvent::Api(ApiEvent::Status(result)) => {
                self.on_status(result);
                self.redraw_all();
            }
            UserEvent::Api(ApiEvent::Action {
                origin,
                kind,
                result,
            }) => {
                self.on_action(origin, kind, result);
                self.redraw_all();
            }
            UserEvent::Api(ApiEvent::Server(result)) => {
                self.dashboard.done(result);
                self.dashboard.other_network = self.other_network();
                self.redraw_dashboard();
            }
            UserEvent::Api(ApiEvent::Looked(result)) => {
                self.dashboard.looked(result);
                self.dashboard.other_network = self.other_network();
                self.redraw_dashboard();
            }
            UserEvent::Api(ApiEvent::Invite(result)) => {
                let d = &mut self.dashboard;
                d.busy = None;
                match result {
                    Ok(inv) => {
                        let (title, one_time) = d
                            .creating
                            .take()
                            .unwrap_or_else(|| (tr("One-time invite").into(), true));
                        d.show(dashboard::Shown {
                            title,
                            code: inv.code,
                            expires_at: one_time.then_some(inv.expires_at),
                        });
                        d.message = None;
                    }
                    Err(e) => {
                        d.creating = None;
                        d.invite_note = Some((e, true));
                    }
                }
                self.redraw_dashboard();
            }
            UserEvent::Api(ApiEvent::Code { id, copy, result }) => {
                let d = &mut self.dashboard;
                match result {
                    Ok(code) if copy => {
                        let ok = arboard::Clipboard::new()
                            .and_then(|mut c| c.set_text(code))
                            .is_ok();
                        d.invite_note = Some(if ok {
                            (tr("Invite code copied.").into(), false)
                        } else {
                            (tr("Can't use the clipboard").into(), true)
                        });
                    }
                    Ok(code) => {
                        let name = d.invite_name(id).unwrap_or_default();
                        d.show(dashboard::Shown {
                            title: trf("Invite '{name}'", &[("name", &name)]),
                            code,
                            expires_at: None,
                        });
                    }
                    Err(e) => d.invite_note = Some((e, true)),
                }
                self.redraw_dashboard();
            }
            UserEvent::Api(ApiEvent::Woken { name, result }) => {
                let msg = match result {
                    Ok(()) => trf("Waking {name}…", &[("name", &name)]),
                    Err(e) => e,
                };
                self.ui.toast = Some((msg, Instant::now()));
                self.redraw_popup();
            }
            UserEvent::Api(ApiEvent::Saved(result)) => {
                let d = &mut self.dashboard;
                match result {
                    Ok(path) => {
                        d.invite_note = Some((retail_client::server::saved_note(&path), false));
                        d.saved = Some(path);
                    }
                    Err(e) => {
                        d.saved = None;
                        d.invite_note = Some((e, true));
                    }
                }
                self.redraw_dashboard();
            }
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if let WindowEvent::ModifiersChanged(m) = &event {
            self.mods = m.state();
            return;
        }
        if let WindowEvent::ThemeChanged(theme) = event {
            self.system_dark = theme == Theme::Dark;
            self.apply_theme();
            return;
        }
        if let Some(i) = self.notices.iter().position(|w| w.c.id() == id) {
            return self.notice_event(i, event);
        }
        if self.dashboard_win.as_ref().is_some_and(|d| d.id() == id) {
            let scale = self.dashboard_win.as_ref().map_or(1.0, |d| d.scale());
            match event {
                WindowEvent::RedrawRequested => self.redraw_dashboard(),
                WindowEvent::CloseRequested => self.close_dashboard(),
                WindowEvent::CursorMoved { position, .. } => {
                    let at = chrome::to_content((
                        (position.x / scale) as f32,
                        (position.y / scale) as f32,
                    ));
                    self.dashboard.point(Some(self.dashboard.page.to_page(at)));
                    self.redraw_dashboard();
                }
                WindowEvent::CursorLeft { .. } => {
                    self.dashboard.point(None);
                    self.redraw_dashboard();
                }
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    button,
                    ..
                } if edit::opens_menu(button, self.mods) => {
                    if let Some((x, y)) = self.dashboard.cursor
                        && self.dashboard.action_at(x, y) == Some(DashAction::FocusName)
                    {
                        self.run_dashboard_action(DashAction::FocusName);
                        self.redraw_dashboard();
                        if let (Some(c), Some(draft)) =
                            (&self.dashboard_win, &mut self.dashboard.draft)
                        {
                            edit::menu(&c.window, &mut draft.name);
                        }
                        self.redraw_dashboard();
                    }
                }
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    button: MouseButton::Left,
                    ..
                } => {
                    let Some(at) = self.dashboard.cursor else {
                        return;
                    };
                    let in_window = chrome::to_window(self.dashboard.page.to_view(at));
                    match chrome::button_at(dashboard::WIDTH, in_window) {
                        Some(chrome::Button::Close) => return self.close_dashboard(),
                        Some(chrome::Button::Minimize) => {
                            self.dashboard.point(None);
                            if let Some(d) = &self.dashboard_win {
                                d.window.set_minimized(true);
                            }
                        }
                        None => match self.dashboard.action_at(at.0, at.1) {
                            Some(a) => self.run_dashboard_action(a),
                            None if chrome::drags(in_window) => {
                                if let Some(d) = &self.dashboard_win {
                                    let _ = d.window.drag_window();
                                }
                            }
                            None => {}
                        },
                    }
                    self.redraw_dashboard();
                }
                WindowEvent::KeyboardInput { event, .. }
                    if event.state == ElementState::Pressed =>
                {
                    // Escape closes a menu, the form or the code first, then the window
                    let open = self.dashboard.invite_menu.is_some()
                        || self.dashboard.draft.is_some()
                        || self.dashboard.shown.is_some();
                    if event.logical_key == Key::Named(NamedKey::Escape) && !open {
                        self.close_dashboard();
                    } else {
                        self.dashboard_key(&event);
                        self.redraw_dashboard();
                    }
                }
                WindowEvent::MouseWheel { delta, .. } => {
                    if self.dashboard.scroll(Turn::new(delta, scale)) {
                        self.redraw_dashboard();
                    }
                }
                WindowEvent::ScaleFactorChanged { .. } | WindowEvent::Resized(_) => {
                    self.redraw_dashboard()
                }
                _ => {}
            }
            return;
        }
        let is_settings = self.settings_win.as_ref().is_some_and(|s| s.id() == id);
        let scale = if is_settings {
            self.settings_win.as_ref().map_or(1.0, |s| s.scale())
        } else {
            self.popup.as_ref().map_or(1.0, |p| p.scale())
        };

        if is_settings {
            match event {
                WindowEvent::RedrawRequested => self.redraw_settings(),
                WindowEvent::CloseRequested => self.close_settings(),
                WindowEvent::CursorMoved { position, .. } => {
                    let at = chrome::to_content((
                        (position.x / scale) as f32,
                        (position.y / scale) as f32,
                    ));
                    self.settings.point(Some(self.settings.page.to_page(at)));
                    self.redraw_settings();
                }
                WindowEvent::CursorLeft { .. } => {
                    self.settings.point(None);
                    self.redraw_settings();
                }
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    button,
                    ..
                } if edit::opens_menu(button, self.mods) => {
                    if let Some((x, y)) = self.settings.cursor
                        && let Some(SettingsAction::Focus(i)) = self.settings.action_at(x, y)
                    {
                        self.settings.focus = Some(i);
                        self.redraw_settings();
                        if let Some(c) = &self.settings_win {
                            edit::menu(&c.window, &mut self.settings.inputs[i]);
                        }
                        self.settings.message = None;
                        self.redraw_settings();
                    }
                }
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    button: MouseButton::Left,
                    ..
                } => {
                    let Some(at) = self.settings.cursor else {
                        return;
                    };
                    let in_window = chrome::to_window(self.settings.page.to_view(at));
                    match chrome::button_at(settings::WIDTH, in_window) {
                        Some(chrome::Button::Close) => return self.close_settings(),
                        Some(chrome::Button::Minimize) => {
                            self.settings.point(None);
                            if let Some(s) = &self.settings_win {
                                s.window.set_minimized(true);
                            }
                            return self.redraw_settings();
                        }
                        None => {}
                    }
                    let action = self.settings.action_at(at.0, at.1);
                    // Any click closes an open list; its own button toggles it
                    let open = self.settings.menu.take();
                    let menu = self.settings.server_menu.take();
                    match action {
                        Some(SettingsAction::Menu(m)) => {
                            self.settings.menu = (open != Some(m)).then_some(m)
                        }
                        Some(SettingsAction::ServerMenu(i)) => {
                            self.settings.server_menu = (menu != Some(i)).then_some(i)
                        }
                        Some(a) => self.run_settings_action(a),
                        None => {
                            self.settings.focus = None;
                            if chrome::drags(in_window)
                                && let Some(s) = &self.settings_win
                            {
                                let _ = s.window.drag_window();
                            }
                        }
                    }
                    self.redraw_settings();
                }
                WindowEvent::KeyboardInput { event, .. }
                    if event.state == ElementState::Pressed =>
                {
                    self.settings_key(&event);
                    self.redraw_settings();
                }
                WindowEvent::MouseWheel { delta, .. } => {
                    if self.settings.scroll(Turn::new(delta, scale)) {
                        self.redraw_settings();
                    }
                }
                WindowEvent::ScaleFactorChanged { .. } | WindowEvent::Resized(_) => {
                    self.redraw_settings()
                }
                _ => {}
            }
            return;
        }

        match event {
            WindowEvent::RedrawRequested => self.redraw_popup(),
            WindowEvent::CloseRequested | WindowEvent::Focused(false) => {
                if self.popup_visible() {
                    self.hide_popup();
                }
            }
            WindowEvent::KeyboardInput { event, .. }
                if event.logical_key == Key::Named(NamedKey::Escape) =>
            {
                self.hide_popup()
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.ui.cursor = Some(((position.x / scale) as f32, (position.y / scale) as f32));
                self.redraw_popup();
            }
            WindowEvent::CursorLeft { .. } => {
                self.ui.cursor = None;
                self.redraw_popup();
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } => {
                if let Some((x, y)) = self.ui.cursor
                    && let Some(action) = self.ui.action_at(x, y)
                {
                    self.run_action(el, action);
                    self.redraw_popup();
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if self.ui.scroll_by(Turn::new(delta, scale)) {
                    self.redraw_popup();
                }
            }
            WindowEvent::ScaleFactorChanged { .. } | WindowEvent::Resized(_) => self.redraw_popup(),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        let now = Instant::now();
        let popup = self.popup_visible();
        if popup && self.ui.needs_timer().is_some_and(|at| now >= at) {
            self.redraw_popup();
        }
        // A surface that could not render can still have the expired deadline.
        let popup_deadline = self.ui.needs_timer().filter(|&at| popup && at > now);

        // Confirmation deadlines are one-shot, like the popup's toast timer.
        let confirmation = Duration::from_secs(4);
        let expired = |at: &mut Instant| now >= *at + confirmation;
        if self.settings.confirm_logout.take_if(expired).is_some() {
            self.redraw_settings();
        }
        let stop = self.dashboard.confirm_stop.take_if(expired).is_some();
        let remove = self
            .dashboard
            .confirm_remove
            .take_if(|(_, at)| expired(at))
            .is_some();
        if stop || remove {
            self.redraw_dashboard();
        }
        let confirmation_deadline = self
            .settings
            .confirm_logout
            .into_iter()
            .chain(self.dashboard.confirm_stop)
            .chain(self.dashboard.confirm_remove.map(|(_, at)| at))
            .min()
            .map(|at| at + confirmation);
        // Finished transfers' notices close by themselves
        while let Some(i) = self
            .notices
            .iter()
            .position(|w| w.n.expires.is_some_and(|at| now >= at))
        {
            self.close_notice(i);
        }
        for w in &mut self.notices {
            if w.waits && w.n.settles().is_none() {
                w.waits = false;
                w.c.window.request_redraw();
            }
        }
        let notice_deadline = (self.notices.iter())
            .flat_map(|w| [w.n.expires, w.n.settles()])
            .flatten()
            .min();
        let deadline = popup_deadline
            .into_iter()
            .chain(confirmation_deadline)
            .chain(notice_deadline)
            .min();
        el.set_control_flow(deadline.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }
}

#[cfg(windows)]
fn popup_animations_enabled() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
    };

    let mut enabled = 0;
    // SAFETY: SPI_GETCLIENTAREAANIMATION writes a BOOL to this valid out pointer.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            (&mut enabled as *mut i32).cast(),
            0,
        )
    };
    ok != 0 && enabled != 0
}

#[cfg(target_os = "macos")]
fn popup_animations_enabled() -> bool {
    !objc2_app_kit::NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}

#[cfg(not(any(windows, target_os = "macos")))]
fn popup_animations_enabled() -> bool {
    true
}

/// How tall the screen is that a window opens on. Wayland does not say which
/// is the primary one, so there it is the lowest: the window fits on any.
fn screen_height(el: &ActiveEventLoop) -> Option<f32> {
    let height = |m: MonitorHandle| m.size().to_logical::<f64>(m.scale_factor()).height as f32;
    (el.primary_monitor().map(height))
        .or_else(|| el.available_monitors().map(height).min_by(f32::total_cmp))
}

/// Positions the popup next to the tray icon, inside the icon's monitor:
/// above it for a bottom taskbar, below it for a top menu bar or panel.
fn place(window: &Window, a: Anchor, size: PhysicalSize<u32>) -> PhysicalPosition<i32> {
    let (w, h) = (size.width as f64, size.height as f64);
    let monitor = window
        .available_monitors()
        .find(|m| {
            let (p, s) = (m.position(), m.size());
            a.x >= p.x as f64
                && a.x < p.x as f64 + s.width as f64
                && a.y >= p.y as f64
                && a.y < p.y as f64 + s.height as f64
        })
        .or_else(|| window.primary_monitor())
        .or_else(|| window.current_monitor());
    let Some(m) = monitor else {
        return PhysicalPosition::new(a.x as i32, a.y as i32);
    };
    let (mx, my, mw, mh) = (
        m.position().x as f64,
        m.position().y as f64,
        m.size().width as f64,
        m.size().height as f64,
    );
    let margin = 10.0 * m.scale_factor();
    if !a.is_known() {
        // Position unknown: on Windows the corner by the notification area
        // (beside the taskbar, wherever it is); elsewhere the top right,
        // under the menu bar or panel
        #[cfg(windows)]
        let (x, y) = corner(
            (mx, my, mw, mh),
            work_area().unwrap_or((mx, my, mw, mh)),
            (w, h),
            margin,
        );
        #[cfg(not(windows))]
        let (x, y) = (mx + mw - w - margin, my + 40.0 * m.scale_factor());
        return PhysicalPosition::new(x as i32, y as i32);
    }
    let x = (a.x + a.w / 2.0 - w / 2.0).clamp(mx + margin, (mx + mw - w - margin).max(mx + margin));
    let y = if a.y > my + mh / 2.0 {
        a.y - h - margin
    } else {
        a.y + a.h + margin / 2.0
    };
    let y = y.clamp(my, (my + mh - h).max(my));
    PhysicalPosition::new(x as i32, y as i32)
}

/// Where a popup of `size` goes in `work`, the part of `monitor` the
/// taskbar leaves free (all of it when the taskbar hides itself): in the
/// corner where the notification area is. The taskbar is at the bottom
/// unless the free part starts lower (top) or further right (left); the
/// notification area is at its right end, or its bottom end when it stands
/// on a side. Rectangles are (x, y, width, height).
#[cfg_attr(not(windows), allow(dead_code))]
fn corner(
    monitor: (f64, f64, f64, f64),
    work: (f64, f64, f64, f64),
    size: (f64, f64),
    margin: f64,
) -> (f64, f64) {
    let (mx, my, _, _) = monitor;
    let (wx, wy, ww, wh) = work;
    let (w, h) = size;
    let top = wy > my;
    let left = wx > mx;
    let x = if left {
        wx + margin
    } else {
        wx + ww - w - margin
    };
    let y = if top {
        wy + margin
    } else {
        wy + wh - h - margin
    };
    (x.max(wx), y.max(wy))
}

/// The primary monitor's area without the taskbar, in physical pixels
#[cfg(windows)]
fn work_area() -> Option<(f64, f64, f64, f64)> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SPI_GETWORKAREA, SystemParametersInfoW};
    let mut r = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: SPI_GETWORKAREA writes one RECT to the pointer given
    let ok = unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut r as *mut RECT).cast(), 0) };
    (ok != 0 && r.right > r.left && r.bottom > r.top).then(|| {
        (
            r.left as f64,
            r.top as f64,
            (r.right - r.left) as f64,
            (r.bottom - r.top) as f64,
        )
    })
}

/// Windows 11 rounds and shadows borderless windows only on request
#[cfg(windows)]
fn round_corners(window: &Window) {
    use windows_sys::Win32::Graphics::Dwm::{
        DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
    };
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    if let Ok(handle) = window.window_handle()
        && let RawWindowHandle::Win32(h) = handle.as_raw()
    {
        let pref = DWMWCP_ROUND;
        // SAFETY: valid HWND owned by `window`, and the attribute takes a 4-byte enum
        unsafe {
            DwmSetWindowAttribute(
                h.hwnd.get() as _,
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                (&pref as *const i32).cast(),
                std::mem::size_of::<i32>() as u32,
            );
        }
    }
}

fn main() {
    // Before any thread starts
    #[cfg(target_os = "macos")]
    // SAFETY: geteuid has no preconditions, and nothing else reads or changes
    // the environment yet
    unsafe {
        if libc::geteuid() == 0 {
            let path = std::env::var_os("PATH").unwrap_or_default();
            std::env::set_var("PATH", retail_proto::programs::root_path(&path));
        }
    }
    let args: Vec<String> = std::env::args().collect();
    // The daemon, as root, after an update
    #[cfg(target_os = "macos")]
    if args.iter().any(|a| a == "--refresh-app") {
        app_entry::refresh(
            std::path::Path::new(retail_proto::programs::MACOS_DIR),
            env!("CARGO_PKG_VERSION"),
        );
        return;
    }
    // A client package installs itself instead of starting
    if let Some(code) = install::run(&args) {
        std::process::exit(code);
    }
    let api: SocketAddr = std::env::var("RETAIL_API")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            retail_proto::LOCAL_API_ADDR
                .parse()
                .expect("valid default address")
        });
    // The release build's icon for the disk image's retail.app
    if let Some(path) = args
        .iter()
        .position(|a| a == "--write-icns")
        .and_then(|i| args.get(i + 1))
    {
        let png = icon::app_png(512).expect("icon");
        if let Err(e) = std::fs::write(path, app_entry::icns(&png)) {
            eprintln!("retail-tray: {path}: {e}");
            std::process::exit(1);
        }
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--preview") {
        let out = args
            .get(i + 1)
            .cloned()
            .unwrap_or_else(|| "retail-tray-preview.png".into());
        let state = args
            .iter()
            .position(|a| a == "--state")
            .and_then(|i| args.get(i + 1))
            .map_or("connected", |s| s.as_str());
        let dark = args.iter().any(|a| a == "--dark");
        let lang = args
            .iter()
            .position(|a| a == "--lang")
            .and_then(|i| args.get(i + 1))
            .and_then(|l| LangPref::parse(l));
        i18n::set(lang.unwrap_or(LangPref::En));
        let result = if args.iter().any(|a| a == "--settings") {
            preview::render_settings(&out, state, dark)
        } else if args.iter().any(|a| a == "--setup") {
            let os = args
                .iter()
                .position(|a| a == "--os")
                .and_then(|i| args.get(i + 1))
                .map_or("this", |s| s.as_str());
            preview::render_setup(&out, state, os, dark)
        } else if args.iter().any(|a| a == "--server") {
            preview::render_dashboard(&out, state, dark)
        } else if args.iter().any(|a| a == "--notice") {
            preview::render_notice(&out, state, dark)
        } else {
            preview::render(&out, state, dark)
        };
        if let Err(e) = result {
            eprintln!("preview failed: {e}");
            std::process::exit(1);
        }
        return;
    }

    let fonts = match Fonts::load() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("retail-tray: {e}");
            std::process::exit(1);
        }
    };

    #[allow(unused_mut)]
    let mut builder = EventLoop::<UserEvent>::with_user_event();
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
        builder.with_activation_policy(ActivationPolicy::Accessory);
    }
    let replacing = args.iter().any(|a| a == REPLACING);
    let asked = Ask::from_args(&args);
    // Opened from Finder, Spotlight or the Dock, retail.app gets no arguments;
    // at sign-in and after an update `REPLACING` comes along
    #[cfg(target_os = "macos")]
    let asked = asked.or((app_entry::in_app() && !replacing).then_some(Ask::Show));
    // Another runs: that one does what this was started for. The app menu
    // entry of installs before 1.3 passes `--show` too.
    let Some(running) = single::claim("retail-tray", replacing, asked.unwrap_or(Ask::Show)) else {
        return;
    };
    // Started outside retail.app (sign-in settings or installs before 1.1.1):
    // macOS would not show its menu bar icon, so the app's copy takes over
    #[cfg(target_os = "macos")]
    if !app_entry::in_app()
        && let Some(dir) = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
        && app_entry::bundled(&dir)
    {
        let asked = asked.map(|a| format!("--{}", a.word()));
        let mut pass = vec![REPLACING];
        pass.extend(asked.as_deref());
        if app_entry::open(&pass).is_ok() {
            return;
        }
    }
    let event_loop = builder.build().expect("creating the event loop");
    let proxy = event_loop.create_proxy();
    let asks = proxy.clone();
    running.serve(move |what| {
        let _ = asks.send_event(UserEvent::Asked(what));
    });
    files::set_proxy(proxy.clone());

    let fast_poll = Arc::new(AtomicBool::new(false));
    let dashboard_poll = Arc::new(AtomicBool::new(false));
    let api_proxy = proxy.clone();
    let commands = api::spawn(api, fast_poll.clone(), dashboard_poll.clone(), move |e| {
        let _ = api_proxy.send_event(UserEvent::Api(e));
    });

    let config = Config::load();
    i18n::set(config.language);
    let mut settings = Settings::new(false, config.theme, config.language);
    settings.own_files_from = config.own_files_from.clone();
    let mut app = App {
        proxy,
        fonts,
        ui: Ui::new(false),
        settings,
        config,
        popup: None,
        settings_win: None,
        dashboard: Dashboard::new(false),
        dashboard_win: None,
        notices: Vec::new(),
        path_watch: Default::default(),
        ssh_watch: Default::default(),
        trust_watch: Default::default(),
        conflict_told: false,
        tray: None,
        commands,
        api,
        fast_poll,
        dashboard_poll,
        hidden_at: None,
        last_anchor: Anchor::default(),
        asked_on_start: asked,
        system_dark: false,
        mods: ModifiersState::empty(),
        started: std::time::SystemTime::now(),
        notice_pending: false,
        start_result: Arc::default(),
    };
    if let Err(e) = event_loop.run_app(&mut app) {
        eprintln!("retail-tray: {e}");
    }
}

/// Given to the tray app that takes over after an update, or in retail.app:
/// it waits for the old one to end
const REPLACING: &str = "--replacing";

fn conflict_notice(c: &retail_proto::api::AddressConflict) -> notice::Body {
    let program = c.program().unwrap_or_else(|| tr("another VPN").into());
    notice::Body::Advice {
        title: tr("Some devices may be unreachable").into(),
        text: trf(
            "retail shares its addresses with {program}. Pausing {program} while you use retail should help.",
            &[("program", &program)],
        ),
    }
}

/// The notice for a path event, keyed per device so a later one replaces it
fn path_notice(
    peers: &[retail_proto::api::PeerStatus],
    e: pathwatch::Event,
) -> (String, notice::Body) {
    match e {
        pathwatch::Event::Relayed { key, name, .. } => {
            let reason = peers
                .iter()
                .find(|p| p.node_key == key)
                .map(retail_client::words::path_reason)
                .unwrap_or("");
            (
                format!("path-{key:?}"),
                notice::Body::Path {
                    device: name,
                    text: trf(
                        "Now going through the relay, which is slower. {reason}",
                        &[("reason", &reason)],
                    )
                    .trim_end()
                    .to_string(),
                    slow: true,
                },
            )
        }
        pathwatch::Event::Direct { key, name } => (
            format!("path-{key:?}"),
            notice::Body::Path {
                device: name,
                text: tr("Direct again.").to_string(),
                slow: false,
            },
        ),
    }
}

mod preview {
    use retail_proto::Key;
    use retail_proto::api::{BackendState, PeerStatus, SelfStatus, StatusResponse};
    use tiny_skia::Pixmap;

    use crate::config::ThemePref;
    use crate::settings::{AUTH_KEY, DEVICE, SERVER, Settings};
    use crate::text::Fonts;
    use crate::ui::{Ui, View};

    fn peer(name: &str, last: u8, online: bool, direct: bool, hs: Option<u64>) -> PeerStatus {
        PeerStatus {
            wireguard: false,
            refuses_files: false,
            takes_ssh: true,
            hostname: name.into(),
            ip: std::net::Ipv4Addr::new(100, 64, 0, last),
            node_key: Key([last; 32]),
            online,
            endpoint: direct.then(|| format!("203.0.113.{last}:41641").parse().unwrap()),
            path: None,
            path_reason: None,
            candidates: vec![],
            last_handshake_secs: hs,
            exit_node: false,
            tx_bytes: 0,
            rx_bytes: 0,
            total_tx_bytes: None,
            total_rx_bytes: None,
            dns_name: format!("{name}.retail.internal"),
            restricted: false,
            routes: vec![],
            relay_via: None,
            rtt_ms: None,
            rtt_history: vec![],
            can_wake: !online,
            own: true,
            held: false,
        }
    }

    /// Round trips around `base` ms, wavy, with a lost ping now and then
    fn rtt(base: u16, spread: u16, lost_every: usize) -> (Option<u32>, Vec<u16>) {
        let h: Vec<u16> = (0..150usize)
            .map(|i| {
                if lost_every > 0 && i % lost_every == lost_every - 1 {
                    u16::MAX
                } else {
                    base + (((i * 37) % 17) as u16 * spread) / 16
                }
            })
            .collect();
        (
            h.iter()
                .rev()
                .find(|&&m| m != u16::MAX)
                .map(|&m| u32::from(m)),
            h,
        )
    }

    fn sample(state: &str) -> View {
        let mut peers = vec![
            PeerStatus {
                exit_node: true,
                ..peer("desktop-home", 2, true, true, Some(12))
            },
            peer("nas", 3, true, true, Some(3)),
            PeerStatus {
                takes_ssh: false,
                path: Some("relay".into()),
                ..peer("phone", 6, true, false, Some(40))
            },
            peer("work-macbook", 4, true, false, None),
            peer("old-thinkpad", 5, false, false, None),
        ];
        // The relayed phone on a shaky link, as a game stream would feel it
        (peers[2].rtt_ms, peers[2].rtt_history) = rtt(45, 30, 30);
        if state == "info" {
            use retail_proto::api::PathReason as R;
            let with = |p: PeerStatus, path: Option<&str>, r: R, tx: u64, rx: u64| PeerStatus {
                rtt_ms: None,
                rtt_history: vec![],
                path: path.map(Into::into),
                path_reason: Some(r),
                tx_bytes: tx,
                rx_bytes: rx,
                total_tx_bytes: Some(tx * 23),
                total_rx_bytes: Some(rx * 31),
                ..p
            };
            peers = vec![
                with(
                    peer("desktop-home", 2, true, true, Some(12)),
                    Some("direct 192.168.0.12:41641"),
                    R::Lan,
                    812_000_000,
                    2_400_000_000,
                ),
                with(
                    peer("nas", 3, true, true, Some(3)),
                    Some("direct 203.0.113.3:41641"),
                    R::Internet,
                    45_000_000,
                    3_100_000,
                ),
                with(
                    peer("phone", 6, true, false, Some(40)),
                    Some("relay"),
                    R::PunchFailed,
                    2_300_000,
                    18_000_000,
                ),
                with(
                    peer("work-macbook", 4, true, false, Some(9)),
                    Some("relay"),
                    R::UdpBlockedHere,
                    640_000,
                    1_200_000,
                ),
                with(
                    peer("tablet", 7, true, false, Some(20)),
                    Some("relay"),
                    R::PeerNoAddress,
                    12_000,
                    30_500,
                ),
                with(
                    peer("old-thinkpad", 5, false, false, None),
                    None,
                    R::PeerOffline,
                    0,
                    0,
                ),
            ];
            for (i, base, spread, lost) in [
                (0, 12, 6, 0),
                (1, 28, 10, 0),
                (2, 90, 120, 37),
                (3, 140, 160, 23),
            ] {
                (peers[i].rtt_ms, peers[i].rtt_history) = rtt(base, spread, lost);
            }
        }
        if state == "many" {
            for i in 6..14 {
                peers.push(peer(
                    &format!("server-{i:02}"),
                    i + 2,
                    i % 3 != 0,
                    i % 3 == 1,
                    Some(i as u64 * 7),
                ));
            }
        }
        let backend = match state {
            "stopped" => BackendState::Stopped,
            "login" => BackendState::NeedsLogin,
            _ => BackendState::Running,
        };
        if state == "offline" {
            return View::Offline;
        }
        View::Status(Box::new(StatusResponse {
            manage: None,
            trust: None,
            ssh: (backend != BackendState::NeedsLogin).then(|| retail_proto::api::SshStatus {
                on: state == "port",
                always_own: state == "port",
                account: (state == "port").then(|| "alex".into()),
                unavailable: (state == "no-sshd")
                    .then_some(retail_proto::api::SshUnavailable::NoSshd),
                ..Default::default()
            }),
            state: backend,
            server: (backend != BackendState::NeedsLogin).then(|| "https://vpn.example.com".into()),
            control_connected: backend == BackendState::Running && state != "unreachable",
            problem: (state == "unreachable").then(|| retail_proto::api::ConnectionProblem {
                reason: retail_proto::api::FailReason::Timeout,
                detail: "HTTPS: connecting to 203.0.113.5:443 timed out".into(),
                full: None,
            }),
            self_node: (backend != BackendState::NeedsLogin).then(|| SelfStatus {
                hostname: "work-laptop".into(),
                ip: std::net::Ipv4Addr::new(100, 64, 0, 1),
                node_key: Key([1; 32]),
                endpoints: vec![],
                dns_name: "work-laptop.retail.internal".into(),
                own: Some(state != "guest"),
            }),
            peers: if backend == BackendState::Running {
                peers
            } else {
                vec![]
            },
            file_offers: Vec::new(),
            last_error: None,
            conflict: (state == "conflict").then(|| retail_proto::api::AddressConflict {
                programs: vec!["Tailscale".into()],
                range: "100.64.0.0/10".into(),
            }),
            exit_routes_active: None,
            prefs: retail_proto::api::Prefs {
                // `exit` routes internet traffic through desktop-home
                exit_node: matches!(state, "exit" | "exit-menu").then_some(Key([2; 32])),
                open_router_port: matches!(state, "port" | "port-refused"),
                upload_limit_mbit: (state == "port").then_some(50),
                relay_for_others: state == "port",
                steady_wifi: state == "port",
                ..Default::default()
            },
            router_port: match state {
                "port" => Some(retail_proto::api::PortState::Opened {
                    method: "UPnP".into(),
                    port: 41641,
                }),
                "port-refused" => Some(retail_proto::api::PortState::Unavailable { port: 41641 }),
                _ => None,
            },
            memory_peak: Some(9_437_184),
            usage_total: state
                .starts_with("info")
                .then_some(retail_proto::api::UsageTotal {
                    since: 1_793_059_200,
                    tx_bytes: 21_400_000_000,
                    rx_bytes: 74_900_000_000,
                    connected_secs: 1_096_200,
                }),
            connected_secs: (backend == BackendState::Running).then_some(8_520),
            key_expires_at: None,
            key_expired: state == "expired",
            control_via: None,
            update: retail_proto::api::UpdateStatus {
                current: env!("CARGO_PKG_VERSION").into(),
                latest: matches!(state, "update" | "updating").then(|| "0.2.0".into()),
                available: matches!(state, "update" | "updating"),
                installing: state == "updating",
                error: None,
                supported: true,
                stage: (state == "updating").then_some(retail_proto::api::UpdateStage::Downloading),
                done_bytes: 6_291_456,
                total_bytes: Some(15_728_640),
            },
            servers: if backend == BackendState::NeedsLogin {
                vec![]
            } else {
                let saved = |server: &str, last: u8, current| retail_proto::api::SavedServer {
                    server: server.into(),
                    ip: Some(std::net::Ipv4Addr::new(100, 64, 0, last)),
                    current,
                };
                vec![
                    saved("https://vpn.example.com", 1, true),
                    saved("https://home.example.net:8443", 7, false),
                    saved("https://203.0.113.24", 3, false),
                ]
            },
        }))
    }

    pub fn render(out: &str, state: &str, dark: bool) -> Result<(), String> {
        let fonts = Fonts::load()?;
        let mut ui = Ui::new(dark);
        ui.transparent_corners = true;
        ui.view = sample(state);
        ui.arrange();
        if state == "restarting" {
            ui.view = View::Offline;
            ui.daemon = crate::ui::DaemonWait {
                installing: true,
                since: Some(std::time::Instant::now() - std::time::Duration::from_secs(4)),
                starting: None,
            };
        }
        if state == "exit-menu" {
            // Open the "⋯" menu of desktop-home, which offers itself as exit node
            ui.menu = Some(Key([2; 32]));
        } else if state == "exits" {
            ui.exits = true;
        } else if state == "gear" {
            ui.gear = true;
        } else {
            // Hover the second device row to show the hover style
            ui.cursor = Some((150.0, 72.0 + 4.0 + 64.0 + 44.0 + 8.0 + 36.0 + 52.0 + 20.0));
        }
        save(out, crate::ui::WIDTH, ui.height(), |pix, s| {
            ui.render(&fonts, pix, s, std::time::Instant::now())
        })
    }

    /// `--state login` shows the filled-in form with the auth key focused and
    /// a server error. `--state change` shows "Change server".
    pub fn render_settings(out: &str, state: &str, dark: bool) -> Result<(), String> {
        let fonts = Fonts::load()?;
        let mut st = Settings::new(
            dark,
            if dark {
                ThemePref::Dark
            } else {
                ThemePref::System
            },
            crate::LangPref::System,
        );
        st.view = sample(match state {
            "change" | "server-menu" | "many-servers" | "language" | "theme" | "upload"
            | "account" => "connected",
            "ssh-error" => "port",
            "info" => "info",
            "info-many" => "many",
            "info-off" => "login",
            "join" => "login",
            _ => state,
        });
        st.menu = match state {
            "language" => Some(crate::settings::Menu::Lang),
            "theme" => Some(crate::settings::Menu::Theme),
            "upload" => Some(crate::settings::Menu::UploadLimit),
            _ => None,
        };
        st.account_open = state == "account";
        if state == "port" {
            st.own_files_from.extend(st.server());
        }
        if state.starts_with("info") {
            st.tab = crate::settings::Tab::Info;
        }
        // The daemon gone: off, or restarting after an update
        if matches!(state, "offline" | "restarting") {
            st.view = View::Offline;
        }
        if state == "restarting" {
            st.daemon = crate::ui::DaemonWait {
                installing: true,
                since: Some(std::time::Instant::now() - std::time::Duration::from_secs(4)),
                starting: None,
            };
        }
        if state == "many-servers" {
            st.changing = true;
            st.server_scroll = 2;
            if let View::Status(s) = &mut st.view {
                for (i, host) in [
                    "office.example.org",
                    "lab.example.edu",
                    "198.51.100.7",
                    "cabin.example.net",
                ]
                .iter()
                .enumerate()
                {
                    s.servers.push(retail_proto::api::SavedServer {
                        server: format!("https://{host}"),
                        ip: Some(std::net::Ipv4Addr::new(100, 64, 1, i as u8 + 1)),
                        current: false,
                    });
                }
            }
        }
        if state == "server-menu" {
            st.changing = true;
            st.server_menu = Some(1);
        }
        if state == "login" || state == "change" {
            st.changing = state == "change";
            st.inputs[SERVER].set("https://vpn.example.com");
            st.inputs[AUTH_KEY].set("rtl-auth-3kd92mfp1qz");
            st.inputs[DEVICE].set("work-laptop");
            st.focus = Some(AUTH_KEY);
        }
        if state == "login" {
            st.message = Some((
                "registration rejected (HTTP 401): invalid, used or expired auth key".into(),
                true,
            ));
        }
        if state == "join-error" {
            st.inputs[SERVER].set("retail1sample");
            st.changing = true;
            st.adding = true;
            let why = retail_client::words::fail_reason(retail_proto::api::FailReason::Timeout);
            let (what, hint) = why.unwrap();
            st.failed(retail_client::local::Failure {
                text: format!("{what}\n{hint}"),
                detail: Some(SAMPLE_ERROR.into()),
            });
            st.error_open = true;
        }
        if state == "ssh-error" {
            let why = crate::i18n::tr(
                "Run this once in a terminal, then turn it on again: sudo retaild service register",
            );
            st.ssh_failed(Some(why.into()));
        }
        st.lay_out(&fonts);
        short_screen(&mut st.page);
        let w = crate::settings::WIDTH;
        save(out, w, st.view_height() + crate::chrome::top(), |pix, s| {
            crate::chrome::frame(pix, &fonts, s, w, dark, None, |pix| {
                st.render_view(&fonts, pix, s)
            })
        })
    }

    /// A short screen: the window fits it and the page scrolls
    fn short_screen(page: &mut crate::page::Page) {
        let var = |name| std::env::var(name).ok().and_then(|v| v.parse().ok());
        if let Some(h) = var("RETAIL_PREVIEW_MAX_H") {
            page.max_view = h;
            page.scroll = var("RETAIL_PREVIEW_SCROLL").unwrap_or(0.0);
        }
    }

    /// `--state idle` (not hosting) or `running` (with devices and an invite)
    pub fn render_dashboard(out: &str, state: &str, dark: bool) -> Result<(), String> {
        use retail_proto::api::{ServerNode, ServerStatus};
        use retail_proto::group::{GUESTS, Group, MINE};
        let fonts = Fonts::load()?;
        let mut d = crate::dashboard::Dashboard::new(dark);
        let node = |id: i64, name: &str, last: u8, online: bool, exit: bool| ServerNode {
            wireguard: false,
            removal_pending: false,
            id,
            hostname: name.into(),
            os: if id == 1 {
                "windows".into()
            } else {
                "linux".into()
            },
            ip: std::net::Ipv4Addr::new(100, 64, 0, last),
            online,
            exit_node: exit,
            last_seen: (!online).then(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs() as i64
                    - 3 * 3600
            }),
            dns_name: format!("{name}.retail.internal"),
            tags: Vec::new(),
            advertised_routes: Vec::new(),
            approved_routes: Vec::new(),
            expires_at: None,
            expired: false,
            invite_id: None,
            groups: vec![MINE],
        };
        d.status = Some(Ok(if state == "idle" {
            ServerStatus::default()
        } else {
            ServerStatus {
                running: true,
                port: Some(443),
                public: Some("203.0.113.24:443".into()),
                lan: vec!["192.168.1.20:443".into()],
                port_mapping: Some("opened by UPnP (TCP 443, UDP 3478)".into()),
                router: Some(retail_proto::api::RouterState::Opened {
                    method: "UPnP".into(),
                    tcp: 443,
                    udp: 3478,
                    alt: Some(24581),
                    wg: Some(41641),
                }),
                nodes: vec![
                    node(1, "work-laptop", 1, true, false),
                    node(2, "desktop-home", 2, true, true),
                    node(3, "phone", 3, false, false),
                ],
                groups: Group::defaults(),
                own: Some(1),
                ..Default::default()
            }
        }));
        if state == "many"
            && let Some(Ok(st)) = &mut d.status
        {
            for (i, name) in [
                "nas",
                "tablet",
                "work-macbook",
                "pi-garage",
                "old-thinkpad",
                "living-room-tv",
            ]
            .iter()
            .enumerate()
            {
                st.nodes
                    .push(node(4 + i as i64, name, 4 + i as u8, i % 2 == 0, false));
            }
            d.node_scroll = 2;
            // One was away when a device was removed
            if let Some(Ok(st)) = &mut d.status {
                st.nodes[3].removal_pending = true;
            }
        }
        // Groups the administrator made, one that reaches a device
        let names: &[&str] = if state == "create-many" {
            &[
                "게임 친구",
                "Office",
                "우리 가족과 가까운 친척들이 함께 쓰는 거실 텔레비전과 태블릿, 게임기",
                "Contractors who help out in the summer",
                "NAS",
                "학교",
            ]
        } else {
            &["게임 친구"]
        };
        if let Some(Ok(st)) = &mut d.status
            && st.running
        {
            for (i, name) in names.iter().enumerate() {
                let mut g = Group {
                    id: 10 + i as i64,
                    name: name.to_string(),
                    ..Default::default()
                };
                g.reach.nodes = vec![2];
                st.groups.push(g);
            }
            st.nodes[1].groups = vec![];
            st.nodes[2].groups = st.groups.iter().map(|g| g.id).skip(1).collect();
        }
        // Behind CGNAT, with the internet tunnel off or on
        if (state == "cgnat" || state == "tunnel")
            && let Some(Ok(st)) = &mut d.status
        {
            st.public = None;
            st.router = None;
            st.notice = Some(retail_proto::api::ServerNotice::Cgnat {
                router_ip: "100.64.12.7".parse().unwrap(),
            });
            if state == "tunnel" {
                st.notice = None;
                st.tunnel = Some(retail_proto::api::TunnelStatus {
                    url: Some("https://warm-river-lamp-sky.trycloudflare.com".into()),
                    error: None,
                });
            }
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        if let Some(Ok(st)) = &mut d.status
            && st.running
        {
            let invite = |id: i64, name: Option<&str>, uses: u64, expires_at: i64| {
                retail_proto::api::ServerInvite {
                    id,
                    reusable: name.is_some(),
                    used: uses > 0,
                    expires_at,
                    created_at: now,
                    name: name.map(str::to_string),
                    uses,
                    groups: vec![GUESTS],
                }
            };
            st.invites = vec![
                invite(4, Some("Family"), 3, i64::MAX),
                invite(6, Some("Office"), 1, now + 20 * 24 * 3600),
                invite(9, None, 0, now + 20 * 3600),
            ];
            st.invites[0].groups = st.groups.iter().map(|g| g.id).collect();
        }
        if state == "idle" {
            d.other_network = Some("vpn.example.com".into());
        } else if state.starts_with("create") {
            let mut name = crate::input::TextInput::new("", false);
            name.set("Friends");
            d.draft = Some(crate::dashboard::Draft {
                multi: state != "create-once",
                ttl: Some(168),
                groups: match state {
                    "create-group" => vec![10],
                    "create-mine" => vec![MINE, 10],
                    "create-many" => vec![GUESTS, 12],
                    "create-once" => vec![GUESTS],
                    _ => vec![],
                },
                name,
                focused: true,
            });
        } else if state == "invite-menu" {
            d.invite_menu = Some(4);
        } else {
            d.shown = Some(crate::dashboard::Shown {
                title: crate::i18n::trf("Invite '{name}'", &[("name", &"Family")]),
                code: "retail1.eyJhIjpbIjIwMy4wLjExMy4yNDo0NDMiLCIxOTIuMTY4LjEuMjA6NDQzIl0sInAiOiJxN2dmZDBhQmJ4MUxuT2hfR2RxVkt0Ym1zRmZ3cUkiLCJrIjoicnRsLWF1dGgtUWhLMndPbiJ9".into(),
                expires_at: None,
            });
        }
        // Lay out once to learn the height, then draw at that size
        let mut probe = Pixmap::new(1, 1).ok_or("bad size")?;
        short_screen(&mut d.page);
        d.render_view(&fonts, &mut probe, 1.0);
        let w = crate::dashboard::WIDTH;
        save(out, w, d.view_height() + crate::chrome::top(), |pix, s| {
            crate::chrome::frame(pix, &fonts, s, w, dark, None, |pix| {
                d.render_view(&fonts, pix, s);
            })
        })
    }

    const SAMPLE_ERROR: &str = "retail 1.7.0, windows
HTTPS: 192.168.0.59:443: invalid peer certificate: UnknownIssuer; 203.0.113.5:2467: no answer (timed out)
REALITY: 192.168.0.59:443: REALITY handshake: tls handshake eof; 203.0.113.5:2467: no answer (timed out)
WebSocket tunnel (http://203.0.113.5:2467): 203.0.113.5:2467: no answer (timed out)
WebSocket tunnel (http://203.0.113.5:80): WebSocket upgrade: HTTP error: 403 Forbidden
HTTP polling (http://203.0.113.5:2467): 203.0.113.5:2467: no answer (timed out)";

    pub fn render_setup(out: &str, state: &str, os: &str, dark: bool) -> Result<(), String> {
        use crate::setup::{Kind, Os, Setup, Step};
        let fonts = Fonts::load()?;
        let kind = match state {
            "update" => Kind::Update,
            "join" | "joining" | "newest" | "done-joined" | "failed-join" => Kind::Join {
                network: crate::i18n::trf("the retail network \"{name}\"", &[("name", &"family")]),
            },
            "switch" => Kind::Switch {
                current: "vpn.example.com".into(),
                network: crate::i18n::trf("the retail network \"{name}\"", &[("name", &"office")]),
            },
            _ => Kind::Install,
        };
        let dir = if os == "windows" {
            r"C:\Program Files\retail"
        } else {
            "/usr/local/bin"
        };
        let mut st = Setup::new(kind, env!("CARGO_PKG_VERSION"), dir, false);
        st.dark = dark;
        st.os = match os {
            "windows" => Os::Windows,
            "macos" => Os::Macos,
            "linux" => Os::Linux,
            _ => Os::this(),
        };
        st.step = match state {
            "network" | "network-error" => Step::Network,
            "working" | "joining" | "newest" => Step::Working,
            "done" | "done-joined" => Step::Done,
            "failed" => Step::Failed("retaild did not start: the local API port 127.0.0.1:41112 is taken by another program".to_string().into()),
            "failed-join" => {
                let (what, hint) = retail_client::words::fail_reason(retail_proto::api::FailReason::Timeout).unwrap();
                Step::Failed(retail_client::local::Failure {
                    text: crate::i18n::trf("Joining failed: {error}", &[("error", &format!("{what}\n{hint}"))]),
                    detail: Some(SAMPLE_ERROR.into()),
                })
            }
            _ => Step::Welcome,
        };
        // `working` mid-way: copied, starting the service
        if state == "working" || state == "joining" {
            st.stage = crate::install::Stage::Service;
        }
        if state == "newest" {
            st.stage = crate::install::Stage::Newest;
        }
        if state == "network" {
            st.input.set("retail1qw3er5ty7ui9op0as2df4gh6jk8l");
            st.focus = true;
        }
        if state == "network-error" {
            st.input.set("hello");
            st.error = Some(
                crate::i18n::tr(
                    "This is not a retail invite code. Paste a code that starts with retail1.",
                )
                .into(),
            );
        }
        if state == "failed-join" {
            st.code = Some("retail1sample".into());
        }
        if state == "done-joined" {
            st.network = Some(crate::i18n::trf(
                "the retail network \"{name}\"",
                &[("name", &"family")],
            ));
        }
        save(out, crate::setup::WIDTH, crate::setup::HEIGHT, |pix, s| {
            st.render(&fonts, pix, s)
        })
    }

    /// `trust-again`, `-route`, `-helper` or `-many`
    fn trust_question(state: &str) -> retail_client::trust::Question {
        use retail_proto::api::{TrustAsk, TrustRequest, TrustStatus};
        let request = |n: u8, name: &str| TrustRequest {
            node_key: Key([n; 32]),
            name: name.into(),
            ask: match state {
                "trust-route" => TrustAsk::Route("192.168.0.0/24".parse().unwrap()),
                "trust-helper" => TrustAsk::Helper,
                _ => TrustAsk::Device,
            },
        };
        let mut t = TrustStatus::default();
        t.requests.push(request(1, "work-macbook"));
        if state == "trust-many" {
            t.requests.push(request(2, "gaming-pc"));
            t.requests.push(request(3, "pixel-9"));
        }
        retail_client::trust::questions(&t).remove(0).1
    }

    /// `--state trust-…` (above), `offer`, `offer-guest`, `waiting`, `sending`, `saved`, `failed`, `relayed`,
    /// `direct`, `ssh`, `ssh-again`, `ssh-old`, `ssh-own`, `ssh-renamed`, `ssh-guest`, `ssh-open` or `ssh-closed`
    pub fn render_notice(out: &str, state: &str, dark: bool) -> Result<(), String> {
        use crate::notice::{Body, Notice, WIDTH};
        let fonts = crate::text::Fonts::load()?;
        let body = match state {
            "waiting" => Body::Busy {
                text: "Waiting for work-laptop to accept holiday-photos.zip…".into(),
                done: 0,
                total: None,
            },
            "sending" => Body::Busy {
                text: "Sending holiday-photos.zip to work-laptop…".into(),
                done: 412_000_000,
                total: Some(1_024_000_000),
            },
            "saved" => Body::Done {
                text: "Saved holiday-photos.zip in Downloads.".into(),
                error: false,
                file: Some("holiday-photos.zip".into()),
            },
            "conflict" => super::conflict_notice(&retail_proto::api::AddressConflict {
                programs: vec!["Tailscale".into()],
                range: "100.64.0.0/10".into(),
            }),
            "ssh" | "ssh-again" | "ssh-old" | "ssh-own" | "ssh-renamed" | "ssh-guest" => {
                let known = matches!(state, "ssh-again" | "ssh-old");
                Body::Request {
                    request: retail_proto::api::SshRequest {
                        id: 1,
                        node_key: Key([4; 32]),
                        name: "work-macbook".into(),
                        renamed: state == "ssh-renamed",
                        guest: state == "ssh-guest",
                        path: Some(match state {
                            "ssh-again" => retail_proto::api::PathReason::Internet,
                            "ssh-guest" => retail_proto::api::PathReason::PunchFailed,
                            _ => retail_proto::api::PathReason::Lan,
                        }),
                        code: (!known).then(|| "7K3 M9P".into()),
                        outdated: state == "ssh-old",
                    },
                    always_own: state == "ssh-own",
                }
            }
            "ssh-open" | "ssh-closed" => Body::Terminal {
                name: "work-macbook".into(),
                ids: (state == "ssh-open").then_some(1).into_iter().collect(),
            },
            _ if state.starts_with("trust") => Body::Trust(trust_question(state)),
            "app-missing" => super::main_app::missing(),
            "app-failed" => super::main_app::failed(),
            "relayed" => Body::Path {
                device: "gaming-pc".into(),
                text: "Now going through the relay, which is slower. A router or firewall blocked direct UDP".into(),
                slow: true,
            },
            "direct" => Body::Path {
                device: "gaming-pc".into(),
                text: "Direct again.".into(),
                slow: false,
            },
            "failed" => Body::Done {
                text: "Could not send holiday-photos.zip: the device does not answer (it may need a newer retail)".into(),
                error: true,
                file: None,
            },
            _ => Body::Offer {
                id: 1,
                from: "work-laptop".into(),
                name: "holiday-photos.zip".into(),
                size: 1_024_000_000,
                guest: state == "offer-guest",
            },
        };
        let mut n = Notice::new("preview".into(), body, dark);
        // As once its buttons work
        if std::env::var_os("RETAIL_PREVIEW_NEW").is_none() {
            std::thread::sleep(std::time::Duration::from_millis(750));
        }
        n.rate = 48_000_000.0;
        let h = n.height(&fonts);
        save(out, WIDTH, h, |pix, s| n.render(&fonts, pix, s))
    }

    fn save(
        out: &str,
        w: f32,
        h: f32,
        render: impl FnOnce(&mut Pixmap, f32),
    ) -> Result<(), String> {
        let scale = 2.0;
        let mut pix = Pixmap::new((w * scale) as u32, (h * scale) as u32).ok_or("bad size")?;
        render(&mut pix, scale);
        pix.save_png(out).map_err(|e| e.to_string())
    }

    #[cfg(test)]
    mod tests {
        use std::time::{Duration, Instant};

        use tiny_skia::Color;

        use super::*;
        use crate::ui::{Action, WIDTH};

        #[test]
        fn switch_starts_from_its_previous_position() {
            let fonts = Fonts::load().unwrap();
            let mut ui = Ui::new(false);
            ui.view = sample("stopped");
            let mut frame = Pixmap::new(WIDTH as u32, ui.height() as u32).unwrap();
            let start = Instant::now();
            ui.set_animations(true);
            ui.render(&fonts, &mut frame, 1.0, start);
            assert_eq!(ui.needs_timer(), None);

            ui.pending = Some((true, start));
            ui.render(&fonts, &mut frame, 1.0, start);

            let white = Color::WHITE.to_color_u8();
            assert_eq!(frame.pixel(291, 36).unwrap().demultiply(), white);
            assert_ne!(frame.pixel(311, 36).unwrap().demultiply(), white);
            assert!(ui.needs_timer().unwrap() < start + Duration::from_millis(30));

            ui.render(&fonts, &mut frame, 1.0, start + Duration::from_millis(200));
            assert_eq!(frame.pixel(311, 36).unwrap().demultiply(), white);
            assert_eq!(ui.needs_timer(), Some(start + Duration::from_secs(8)));

            ui.render(&fonts, &mut frame, 1.0, start + Duration::from_secs(8));
            assert_eq!(frame.pixel(311, 36).unwrap().demultiply(), white);
            ui.render(&fonts, &mut frame, 1.0, start + Duration::from_millis(8200));
            assert_eq!(frame.pixel(291, 36).unwrap().demultiply(), white);
            assert_eq!(ui.needs_timer(), None);
        }

        #[test]
        fn gear_menu_moves_its_hit_targets_with_the_drawing() {
            let fonts = Fonts::load().unwrap();
            let mut ui = Ui::new(false);
            ui.view = sample("stopped");
            let mut frame = Pixmap::new(WIDTH as u32, ui.height() as u32).unwrap();
            let start = Instant::now();
            ui.set_animations(true);
            ui.render(&fonts, &mut frame, 1.0, start);

            ui.gear = true;
            ui.render(&fonts, &mut frame, 1.0, start);

            // Four menu rows, eight pixels of padding, and a 48-pixel footer.
            let menu_top = ui.height() - 48.0 - 144.0 + 4.0;
            assert_eq!(ui.action_at(300.0, menu_top + 6.0), Some(Action::Gear));

            ui.render(&fonts, &mut frame, 1.0, start + Duration::from_millis(200));
            assert_eq!(ui.action_at(300.0, menu_top + 6.0), Some(Action::OpenApp));
            assert_eq!(ui.needs_timer(), None);
        }

        #[test]
        fn devices_that_are_off_come_last_and_stay_put_while_open() {
            let fonts = Fonts::load().unwrap();
            let mut ui = Ui::new(false);
            let first = |ui: &mut Ui| {
                let mut frame = Pixmap::new(WIDTH as u32, ui.height() as u32).unwrap();
                ui.render(&fonts, &mut frame, 1.0, Instant::now());
                let top = 72.0 + 4.0 + 64.0 + 44.0 + 8.0 + 36.0;
                (0..6)
                    .map(|i| ui.action_at(100.0, top + 20.0 + 52.0 * i as f32))
                    .collect::<Vec<_>>()
            };
            let ip = |n: u8| Some(Action::Copy(format!("100.64.0.{n}")));
            ui.view = sample("many");
            ui.arrange();
            // .5 and .8 are off
            let rows = vec![ip(2), ip(3), ip(6), ip(4), ip(9), ip(10)];
            assert_eq!(first(&mut ui), rows);
            if let View::Status(s) = &mut ui.view {
                s.peers[0].online = false;
            }
            assert_eq!(first(&mut ui), rows);
            ui.arrange();
            assert_eq!(first(&mut ui)[0], ip(3));

            // All in sight: nothing moves
            ui.view = sample("connected");
            if let View::Status(s) = &mut ui.view {
                s.peers[0].online = false;
            }
            ui.arrange();
            assert_eq!(first(&mut ui)[0], ip(2));
        }

        #[test]
        fn exit_nodes_are_chosen_from_their_list() {
            let fonts = Fonts::load().unwrap();
            let mut ui = Ui::new(false);
            let draw = |ui: &mut Ui| {
                let mut frame = Pixmap::new(WIDTH as u32, ui.height() as u32).unwrap();
                ui.render(&fonts, &mut frame, 1.0, Instant::now());
            };
            ui.view = sample("connected");
            draw(&mut ui);
            // Under this device's card
            let row = 72.0 + 4.0 + 64.0 + 26.0;
            assert_eq!(ui.action_at(200.0, row), Some(Action::Exits));

            ui.exits = true;
            draw(&mut ui);
            let first = row + 18.0 + 4.0 + 4.0 + 17.0;
            let desktop = Action::SetExit(Key([2; 32]).to_base64());
            assert_eq!(
                ui.action_at(200.0, first),
                Some(Action::SetExit(String::new()))
            );
            assert_eq!(ui.action_at(200.0, first + 34.0), Some(desktop));
            assert_eq!(ui.action_at(20.0, 75.0), Some(Action::Dismiss));

            // Without one there is nothing to choose
            ui.exits = false;
            let with = ui.height();
            if let View::Status(s) = &mut ui.view {
                s.peers.iter_mut().for_each(|p| p.exit_node = false);
            }
            assert_eq!(ui.height(), with - 44.0);
            draw(&mut ui);
            assert_ne!(ui.action_at(200.0, row), Some(Action::Exits));
        }

        #[test]
        fn reduced_motion_finishes_the_switch_immediately() {
            let fonts = Fonts::load().unwrap();
            let mut ui = Ui::new(false);
            ui.view = sample("stopped");
            let mut frame = Pixmap::new(WIDTH as u32, ui.height() as u32).unwrap();
            let now = Instant::now();
            ui.set_animations(false);
            ui.render(&fonts, &mut frame, 1.0, now);

            ui.pending = Some((true, now));
            ui.render(&fonts, &mut frame, 1.0, now);

            assert_eq!(
                frame.pixel(311, 36).unwrap().demultiply(),
                Color::WHITE.to_color_u8()
            );
            assert_eq!(ui.needs_timer(), Some(now + Duration::from_secs(8)));
        }
    }
}

#[cfg(test)]
mod placement_tests {
    use super::corner;

    const SCREEN: (f64, f64, f64, f64) = (0.0, 0.0, 1920.0, 1080.0);
    const POPUP: (f64, f64) = (340.0, 500.0);

    #[test]
    fn an_unanchored_popup_sits_by_the_notification_area() {
        // Taskbar at the bottom (the usual): bottom right, above it
        assert_eq!(
            corner(SCREEN, (0.0, 0.0, 1920.0, 1032.0), POPUP, 10.0),
            (1570.0, 522.0)
        );
        // At the top: top right, under it
        assert_eq!(
            corner(SCREEN, (0.0, 48.0, 1920.0, 1032.0), POPUP, 10.0),
            (1570.0, 58.0)
        );
        // On the left: bottom left, beside it
        assert_eq!(
            corner(SCREEN, (62.0, 0.0, 1858.0, 1080.0), POPUP, 10.0),
            (72.0, 570.0)
        );
        // Hiding itself: bottom right of the screen
        assert_eq!(corner(SCREEN, SCREEN, POPUP, 10.0), (1570.0, 570.0));
    }

    #[test]
    fn a_second_monitor_to_the_left_counts_from_its_own_corner() {
        let m = (-1920.0, 0.0, 1920.0, 1080.0);
        assert_eq!(
            corner(m, (-1920.0, 0.0, 1920.0, 1032.0), POPUP, 10.0),
            (-350.0, 522.0)
        );
    }
}

#[cfg(test)]
mod start_tests {
    use super::*;

    #[test]
    fn opening_the_app_opens_it_with_or_without_a_tray_icon() {
        assert_eq!(opens_at_start(true, Some(Ask::Show)), Some(Ask::Show));
        assert_eq!(opens_at_start(false, Some(Ask::Show)), Some(Ask::Show));
        assert_eq!(opens_at_start(true, None), None, "at sign-in");
        assert_eq!(
            opens_at_start(false, None),
            Some(Ask::Popup),
            "no icon to click"
        );
    }
}
