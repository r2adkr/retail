//! The network hosted on this device: opening it, its invites and devices.
//! What the tray app's server window does, laid out for a wide window: parts
//! in a sidebar, lists as tables, forms and codes over the window. The groups
//! of its devices are in server/groups.rs, the rest in server/more.rs.

mod groups;
mod more;

use std::time::{Duration, Instant};

use gpui::{
    AnyElement, AppContext, ClipboardItem, Context, Entity, EventEmitter, FontWeight,
    InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, canvas, div, fill, point,
    prelude::FluentBuilder, px, rgb, size,
};
use gpui_component::button::{Button, ButtonVariants, Toggle, ToggleGroup, ToggleVariants};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::menu::{DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_component::scroll::ScrollableElement;
use gpui_component::switch::Switch;
use gpui_component::theme::ActiveTheme;
use gpui_component::{Disableable, Icon, IconName, Sizable};
use retail_client::groups::Value;
use retail_client::groups::{Whose, device};
use retail_client::i18n::{tr, trf};
use retail_client::manage::At;
use retail_client::server::{self, Detail};
use retail_client::words::Tone;
use retail_proto::api::{
    InviteRequest, InviteResponse, RemoveInvitedRequest, RemoveRequest, ServerInvite, ServerNode,
    ServerStartRequest, ServerStatus, StatusResponse, TunnelRequest, WireguardReach,
    WireguardRequest, WireguardResponse,
};
use retail_proto::group::Group;

use crate::sends::{Installer, Sends};
use crate::view::{Colors, centered, dot, prose, side_button};

/// How long a step that cannot be taken back waits for its second click
pub const ARMED: Duration = Duration::from_secs(4);
/// Opening the server asks the router for ports first
const WAIT: Duration = Duration::from_secs(30);

/// Said in the window's message line: a text, and whether something failed
pub struct Said(pub String, pub bool);

/// The page is left with its back button
pub struct Back;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Part {
    Devices,
    Groups,
    Invites,
    Security,
    Connection,
    Backup,
}

/// Steps that cannot be taken back
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Stop,
    Remove(i64),
    /// Together with the invite it joined with
    RemoveBoth(i64),
    Revoke(i64),
    NewCode(i64),
    /// New settings for a phone, which void its old ones
    NewPhone(i64),
    DeleteGroup(i64),
}

/// A code on screen
struct Shown {
    title: String,
    code: String,
    /// One-time invites expire; named ones say so in the list
    expires_at: Option<i64>,
    /// Settings for a phone's WireGuard app instead of an invite
    phone: Option<WireguardReach>,
    /// Groups of whoever joins with it
    groups: Vec<i64>,
}

/// The form for a new invite
struct Draft {
    /// Several devices, with a name, or one
    multi: bool,
    /// Hours, `None` for never
    ttl: Option<u64>,
}

/// The devices of an invite, to be removed together with it
struct Clearing {
    invite: ServerInvite,
    /// Devices that stay
    keep: Vec<i64>,
}

/// The group in the editor, a new one with id 0
struct Editing {
    /// As it was when the editor was opened
    opened: Group,
    group: Group,
}

pub struct Server {
    /// `None` until retaild has answered once
    status: Option<Result<ServerStatus, String>>,
    /// What this device is connected to, which may be another network than the
    /// one hosted here
    pub used: Option<StatusResponse>,
    /// A change was sent and has not been answered
    busy: bool,
    armed: Option<(Step, Instant)>,
    part: Part,
    draft: Option<Draft>,
    name: Entity<InputState>,
    /// The form for a new phone is open
    adding_phone: bool,
    phone: Entity<InputState>,
    shown: Option<Shown>,
    clearing: Option<Clearing>,
    /// Groups ticked in the form that is open. None are at first: whom a code
    /// lets in is always the user's choice.
    chosen: Vec<i64>,
    /// The form for the groups of a device or an invite, and those it had when
    /// the form was opened
    regrouping: Option<(Whose, Vec<i64>)>,
    editing: Option<Editing>,
    group_name: Entity<InputState>,
    /// Another form
    form: Option<more::Form>,
    /// Fields of those forms: one for text, two for a passphrase
    text: Entity<InputState>,
    pass: Entity<InputState>,
    again: Entity<InputState>,
    /// The page shows the network another device lets this one manage, and
    /// whether the user chose which it shows
    there: bool,
    picked: bool,
    /// Answers of the other device that did not come, one after the other
    misses: u8,
    /// The row with its details open
    unfolded: Option<(Part, i64)>,
    /// What a device may do is listed under the choice of its groups
    listed: bool,
    /// Goes up when the page is left: a code that arrives later is not shown
    visit: usize,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<Said> for Server {}
impl EventEmitter<Back> for Server {}

impl Server {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(tr("e.g. Family")));
        let phone = cx.new(|cx| InputState::new(window, cx).placeholder(tr("e.g. my-iphone")));
        let group_name =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr("e.g. Game friends")));
        let text = cx.new(|cx| InputState::new(window, cx));
        let pass = cx.new(|cx| InputState::new(window, cx).masked(true));
        let again = cx.new(|cx| InputState::new(window, cx).masked(true));
        let submits = [&text, &pass, &again].map(|input| {
            cx.subscribe(input, |this, _, e: &InputEvent, cx| match e {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.submit(cx),
                _ => {}
            })
        });
        let mut subscriptions = vec![
            cx.subscribe(&group_name, |this, _, e: &InputEvent, cx| match e {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.save_group(cx),
                _ => {}
            }),
            cx.subscribe(&phone, |this, _, e: &InputEvent, cx| match e {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.add_phone(cx),
                _ => {}
            }),
            cx.subscribe(&name, |this, _, e: &InputEvent, cx| match e {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.create(cx),
                _ => {}
            }),
            cx.observe(&Sends::global(cx), |_, _, cx| cx.notify()),
            cx.observe_keystrokes(|this, e, _, cx| {
                if e.keystroke.key == "escape" {
                    this.close_over(cx);
                }
            }),
        ];
        subscriptions.extend(submits);
        Server {
            status: None,
            used: None,
            busy: false,
            armed: None,
            part: Part::Devices,
            draft: None,
            name,
            adding_phone: false,
            phone,
            shown: None,
            clearing: None,
            chosen: Vec::new(),
            regrouping: None,
            editing: None,
            group_name,
            form: None,
            text,
            pass,
            again,
            there: false,
            picked: false,
            misses: 0,
            unfolded: None,
            listed: false,
            visit: 0,
            _subscriptions: subscriptions,
        }
    }

    /// The language was changed
    pub fn rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.name.update(cx, |i, cx| {
            i.set_placeholder(tr("e.g. Family"), window, cx);
        });
        self.phone.update(cx, |i, cx| {
            i.set_placeholder(tr("e.g. my-iphone"), window, cx);
        });
        self.group_name.update(cx, |i, cx| {
            i.set_placeholder(tr("e.g. Game friends"), window, cx);
        });
        cx.notify();
    }

    /// Codes do not stay behind when the page is left
    pub fn leave(&mut self) {
        self.part = Part::Devices;
        self.clear_over();
        self.armed = None;
        self.visit += 1;
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.moved(cx) {
            return;
        }
        let (visit, at) = (self.visit, self.at());
        cx.spawn(async move |this, cx| {
            let answer = (cx.background_executor())
                .spawn(async move { at.status() })
                .await;
            let _ = this.update(cx, |this, cx| {
                // What a change under way answers is newer
                if this.visit == visit && !this.busy {
                    if this.missed(at, &answer) {
                        return;
                    }
                    this.status = Some(answer);
                    if !this.moved(cx) {
                        this.settle(cx);
                    }
                }
            });
        })
        .detach();
    }

    /// After a new status
    fn settle(&mut self, cx: &mut Context<Self>) {
        match &mut self.status {
            Some(Ok(s)) if s.running => {
                groups::fill_in(s);
                self.forget_gone(cx);
            }
            // A backup is restored while no server runs
            Some(Ok(_)) if matches!(self.form, Some(more::Form::Restore(_))) => {}
            _ => self.clear_over(),
        }
        cx.notify();
    }

    /// Has retaild do something and gives its answer to `then`; a failure is
    /// said
    fn ask<T: serde::de::DeserializeOwned + Send + 'static>(
        &mut self,
        path: String,
        body: impl serde::Serialize + Send + 'static,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        let at = self.at();
        let request = move || at.post::<T>(&path, &body, WAIT);
        self.ask_with(request, cx, then);
    }

    /// The same for what may take several requests, which `work` waits for
    fn ask_with<T: Send + 'static>(
        &mut self,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        if self.busy {
            return;
        }
        self.busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let answer = (cx.background_executor())
                .spawn(async move { work() })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match answer {
                    Ok(v) => then(this, v, cx),
                    Err(e) => cx.emit(Said(e.replace('\n', ". "), true)),
                }
                this.refresh(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// The same for what answers with the new status
    fn change(
        &mut self,
        path: String,
        body: impl serde::Serialize + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let at = self.at();
        let request = move || at.change(&path, &body, WAIT);
        self.ask_with(request, cx, |this, s, cx| {
            this.status = Some(Ok(s));
            this.settle(cx);
        });
    }

    fn is_armed(&self, step: Step) -> bool {
        self.armed
            .is_some_and(|(s, at)| s == step && at.elapsed() < ARMED)
    }

    /// The first time only asks to be clicked again
    fn step(&mut self, step: Step, cx: &mut Context<Self>) {
        if !self.is_armed(step) {
            self.armed = Some((step, Instant::now()));
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(ARMED).await;
                let _ = this.update(cx, |_, cx| cx.notify());
            })
            .detach();
            cx.notify();
            return;
        }
        if self.busy {
            return;
        }
        self.armed = None;
        let empty = serde_json::json!({});
        match step {
            Step::Stop => self.change("/server/stop".into(), empty, cx),
            Step::Remove(id) => self.change(format!("/server/nodes/{id}/delete"), empty, cx),
            Step::RemoveBoth(id) => {
                let req = RemoveRequest {
                    revoke_invite: true,
                };
                self.change(format!("/server/nodes/{id}/delete"), req, cx);
            }
            Step::Revoke(id) => {
                self.shown = None;
                let path = format!("/server/invites/{id}/revoke");
                self.ask(path, empty, cx, |_, _: serde_json::Value, _| {});
            }
            Step::NewCode(id) => {
                let Some(i) = self.find_invite(id).cloned() else {
                    return;
                };
                // Its only group was deleted once it had expired: a new code
                // needs one again
                if i.groups.is_empty() {
                    return self.open_regroup(Whose::Invite(id), cx);
                }
                let Some(name) = i.name else { return };
                let title = trf("Invite '{name}'", &[("name", &name)]);
                let req = InviteRequest {
                    name: Some(name),
                    ..Default::default()
                };
                let said = tr(
                    "New code made. The old code and the installers that contain it no longer work.",
                );
                self.invite(req, i.groups, title, Some(said), cx);
            }
            Step::NewPhone(id) => {
                let req = WireguardRequest {
                    id: Some(id),
                    ..Default::default()
                };
                let said = tr("New QR made. The phone's old settings no longer work.");
                let phone = match &self.status {
                    Some(Ok(s)) => s.nodes.iter().find(|n| n.id == id),
                    _ => None,
                };
                let groups = phone.map(|n| n.groups.clone()).unwrap_or_default();
                self.phone_settings(req, groups, Some(said), cx);
            }
            Step::DeleteGroup(id) => {
                self.change(format!("/server/groups/{id}/delete"), empty, cx);
            }
        }
    }

    fn open_phone(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_over(cx);
        self.adding_phone = true;
        self.phone.update(cx, |n, cx| {
            n.set_value("", window, cx);
            n.focus(window, cx);
        });
    }

    /// The name in the form, if a device can be named so
    fn phone_name(&self, cx: &Context<Self>) -> Option<String> {
        let name = self.phone.read(cx).value().trim().to_string();
        name.contains(|c: char| c.is_ascii_alphanumeric())
            .then_some(name)
    }

    /// Adds the phone in the form, once its groups are chosen
    fn add_phone(&mut self, cx: &mut Context<Self>) {
        if self.adding_phone
            && !self.chosen.is_empty()
            && let Some(name) = self.phone_name(cx)
        {
            let groups = self.chosen.clone();
            let req = WireguardRequest {
                name,
                groups: groups.clone(),
                ..Default::default()
            };
            self.phone_settings(req, groups, None, cx);
        }
    }

    /// Makes a phone's settings and shows them. They cannot be shown again:
    /// its private key is kept nowhere.
    fn phone_settings(
        &mut self,
        req: WireguardRequest,
        groups: Vec<i64>,
        said: Option<&'static str>,
        cx: &mut Context<Self>,
    ) {
        let visit = self.visit;
        self.ask(
            "/server/wireguard".into(),
            req,
            cx,
            move |this, r: WireguardResponse, cx| {
                if this.visit == visit {
                    this.show(Shown {
                        title: r.name,
                        code: r.config,
                        expires_at: None,
                        phone: Some(r.reach),
                        groups,
                    });
                }
                if let Some(text) = said {
                    cx.emit(Said(text.into(), false));
                }
            },
        );
    }

    fn find_invite(&self, id: i64) -> Option<&ServerInvite> {
        let Some(Ok(s)) = &self.status else {
            return None;
        };
        s.invites.iter().find(|i| i.id == id)
    }

    /// Makes a code for devices that go in `groups` and shows it
    fn invite(
        &mut self,
        req: InviteRequest,
        groups: Vec<i64>,
        title: String,
        said: Option<&'static str>,
        cx: &mut Context<Self>,
    ) {
        let (visit, one_time) = (self.visit, req.name.is_none());
        self.ask(
            "/server/invite".into(),
            req,
            cx,
            move |this, r: InviteResponse, cx| {
                if this.visit == visit {
                    this.show(Shown {
                        title,
                        code: r.code,
                        expires_at: one_time.then_some(r.expires_at),
                        phone: None,
                        groups,
                    });
                }
                if let Some(text) = said {
                    cx.emit(Said(text.into(), false));
                }
            },
        );
    }

    fn open_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_over(cx);
        self.draft = Some(Draft {
            multi: true,
            ttl: None,
        });
        self.name.update(cx, |n, cx| {
            n.set_value("", window, cx);
            n.focus(window, cx);
        });
        cx.notify();
    }

    fn draft_name(&self, cx: &Context<Self>) -> String {
        self.name.read(cx).value().trim().to_string()
    }

    /// The form says all an invite needs: groups always, and a name if it is
    /// for several devices
    fn draft_ready(&self, d: &Draft, cx: &Context<Self>) -> bool {
        !self.chosen.is_empty() && (!d.multi || !self.draft_name(cx).is_empty())
    }

    /// Makes the invite in the form
    fn create(&mut self, cx: &mut Context<Self>) {
        let Some(d) = &self.draft else { return };
        if !self.draft_ready(d, cx) {
            return;
        }
        let groups = self.chosen.clone();
        if !d.multi {
            let title = tr("One-time invite").into();
            let req = InviteRequest {
                groups: groups.clone(),
                ..Default::default()
            };
            return self.invite(req, groups, title, None, cx);
        }
        let name = self.draft_name(cx);
        let exists = matches!(&self.status, Some(Ok(s))
            if s.invites.iter().any(|i| i.name.as_deref() == Some(name.as_str())));
        let said = exists.then(|| {
            tr(
                "An invite with this name exists: its code was replaced, and the old one no longer works.",
            )
        });
        let title = trf("Invite '{name}'", &[("name", &name)]);
        let req = InviteRequest {
            name: Some(name),
            ttl_hours: d.ttl,
            groups: groups.clone(),
            ..Default::default()
        };
        self.invite(req, groups, title, said, cx);
    }

    /// The code of a named invite, on screen or to the clipboard
    fn code(&mut self, id: i64, copy: bool, cx: &mut Context<Self>) {
        let visit = self.visit;
        let path = format!("/server/invites/{id}/code");
        let empty = serde_json::json!({});
        self.ask(path, empty, cx, move |this, r: InviteResponse, cx| {
            if this.visit != visit {
                return;
            }
            if copy {
                return this.copy_code(r.code, cx);
            }
            let (name, groups) = (this.find_invite(id))
                .map(|i| (i.name.clone().unwrap_or_default(), i.groups.clone()))
                .unwrap_or_default();
            this.show(Shown {
                title: trf("Invite '{name}'", &[("name", &name)]),
                code: r.code,
                expires_at: None,
                phone: None,
                groups,
            });
        });
    }

    /// Lists the devices that joined with an invite, all to be removed
    fn open_clearing(&mut self, id: i64, cx: &mut Context<Self>) {
        self.close_over(cx);
        if let Some(Ok(s)) = &self.status {
            let invite = s.invites.iter().find(|i| i.id == id).cloned();
            self.clearing = invite.map(|invite| Clearing {
                invite,
                keep: Vec::new(),
            });
        }
    }

    /// Expires the invite and removes the devices still ticked
    fn clear(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(d) = self.clearing.take() else {
            return;
        };
        let path = format!("/server/invites/{}/remove", d.invite.id);
        let req = RemoveInvitedRequest { keep: d.keep };
        let at = self.at();
        let request = move || at.change(&path, &req, WAIT);
        self.ask_with(request, cx, |this, s, cx| {
            this.status = Some(Ok(s));
            this.settle(cx);
            let said = tr("Invite expired and its devices removed");
            cx.emit(Said(said.into(), false));
        });
    }

    fn copy_code(&mut self, code: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(code));
        cx.emit(Said(tr("Invite code copied.").into(), false));
    }

    fn open_web(&mut self, cx: &mut Context<Self>) {
        let at = self.at();
        cx.spawn(async move |this, cx| {
            let opened = cx
                .background_executor()
                .spawn(async move { at.open_web() })
                .await;
            if let Err(e) = opened {
                let _ = this.update(cx, |_, cx| cx.emit(Said(e.replace('\n', ". "), true)));
            }
        })
        .detach();
    }

    /// Puts a code on screen in place of whatever is open: a phone's settings
    /// cannot be shown again
    fn show(&mut self, code: Shown) {
        self.clear_over();
        self.shown = Some(code);
    }

    /// Closes the form or the code over the window
    fn close_over(&mut self, cx: &mut Context<Self>) {
        self.clear_over();
        cx.notify();
    }

    fn clear_over(&mut self) {
        self.draft = None;
        self.adding_phone = false;
        self.shown = None;
        self.clearing = None;
        self.chosen.clear();
        self.regrouping = None;
        self.editing = None;
        self.form = None;
    }

    // --- Drawing ---

    /// The form that is open or a code, over the whole window
    pub fn over(&self, c: Colors, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Some(Ok(s)) = &self.status else {
            return None;
        };
        let content = match (&self.draft, &self.shown) {
            _ if self.form.is_some() => self.more_form(s, c, cx)?,
            _ if self.clearing.is_some() => self.clearing_form(c, cx)?,
            _ if self.regrouping.is_some() => self.regroup_form(s, c, cx)?,
            _ if self.editing.is_some() => self.group_form(s, c, cx)?,
            (Some(d), _) => self.form(s, d, c, cx),
            (None, _) if self.adding_phone => self.phone_form(s, c, cx),
            (None, Some(code)) => self.on_screen(s, code, c, cx),
            (None, None) => return None,
        };
        let veil = gpui::Hsla::from(rgb(0x000000)).opacity(0.45);
        Some(
            div()
                .id("over")
                .absolute()
                .inset_0()
                .p_3()
                .occlude()
                .bg(veil)
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, _, cx| this.close_over(cx)))
                .child(
                    div()
                        .id("over-card")
                        // A click beside it closes, one in it does not
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .max_h_full()
                        .flex()
                        .flex_col()
                        .rounded(px(14.))
                        .shadow_lg()
                        .bg(c.bg)
                        .border_1()
                        .border_color(c.border)
                        // More than a low window has room for
                        .child(div().p_6().child(content).overflow_y_scrollbar()),
                )
                .into_any_element(),
        )
    }

    /// The buttons at the end of a form: one that closes it, and `done`
    fn buttons(&self, done: Button, cx: &mut Context<Self>) -> gpui::Div {
        div()
            .flex()
            .justify_end()
            .gap_2()
            .child(
                Button::new("cancel")
                    .outline()
                    .label(tr("Cancel"))
                    .on_click(cx.listener(|this, _, _, cx| this.close_over(cx))),
            )
            .child(done)
    }

    fn form(&self, s: &ServerStatus, d: &Draft, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let ready = !self.busy && self.draft_ready(d, cx);
        let label = |text| div().text_sm().text_color(c.dim).child(text);
        div()
            .w(px(440.))
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(tr("New invite")),
            )
            .child(self.choice(s, tr("Devices that join go in"), c, cx))
            .child(choices(
                "kind",
                &[
                    (tr("Multi-device"), d.multi, true),
                    (tr("One-time"), !d.multi, false),
                ],
                c,
                cx.listener(|this, multi: &bool, _, cx| {
                    if let Some(d) = &mut this.draft {
                        d.multi = *multi;
                    }
                    cx.notify();
                }),
            ))
            .when(d.multi, |card| {
                card.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(label(tr("Name")))
                        .child(Input::new(&self.name)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(label(tr("Expires")))
                        .child(choices(
                            "ttl",
                            &[
                                (tr("No expiry"), d.ttl.is_none(), None),
                                (tr("7 days"), d.ttl == Some(168), Some(168)),
                                (tr("30 days"), d.ttl == Some(720), Some(720)),
                            ],
                            c,
                            cx.listener(|this, ttl: &Option<u64>, _, cx| {
                                if let Some(d) = &mut this.draft {
                                    d.ttl = *ttl;
                                }
                                cx.notify();
                            }),
                        )),
                )
            })
            .when(!d.multi, |card| {
                card.child(label(tr("One device can join once within 24 hours.")))
            })
            .child(
                self.buttons(
                    Button::new("create")
                        .debug_selector(|| "create".into())
                        .primary()
                        .label(tr("Create"))
                        .disabled(!ready)
                        .on_click(cx.listener(|this, _, _, cx| this.create(cx))),
                    cx,
                ),
            )
            .into_any_element()
    }

    fn clearing_form(&self, c: Colors, cx: &mut Context<Self>) -> Option<AnyElement> {
        let d = self.clearing.as_ref()?;
        let Some(Ok(s)) = &self.status else {
            return None;
        };
        let mut count = 0;
        let rows: Vec<_> = server::joined(s, d.invite.id)
            .map(|n| {
                // retaild keeps the hosting device in any case
                let (id, name) = (n.id, device(s, n));
                let me = self.me(s) == Some(id);
                let own = s.own == Some(id) || me;
                let goes = !own && !d.keep.contains(&id);
                count += usize::from(goes);
                let state = if me {
                    tr("This device").to_string()
                } else if n.online {
                    tr("Connected").to_string()
                } else {
                    server::last_seen(n.last_seen)
                };
                row(c)
                    .child(
                        div().debug_selector(move || format!("clear-{id}")).child(
                            Checkbox::new(SharedString::from(format!("clear-{id}")))
                                .checked(goes)
                                .disabled(own)
                                .accessibility_label(name.clone())
                                .on_change(cx.listener(move |this, goes: &bool, _, cx| {
                                    if let Some(d) = &mut this.clearing {
                                        d.keep.retain(|k| *k != id);
                                        if !*goes {
                                            d.keep.push(id);
                                        }
                                    }
                                    cx.notify();
                                })),
                        ),
                    )
                    .child(two_lines(name, format!("{} · {state}", n.ip), c))
                    .into_any_element()
            })
            .collect();
        let name = match &d.invite.name {
            Some(n) => n.clone(),
            None => format!("#{}", d.invite.id),
        };
        let form = div()
            .w(px(440.))
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(prose(trf("Remove the devices of '{name}'", &[("name", &name)]))),
            )
            .child(div().text_sm().text_color(c.dim).child(prose(tr(
                "The invite expires and the devices ticked here are disconnected. They need a new invite to come back.",
            ))))
            .child(
                div()
                    .id("clear-list")
                    .max_h(px(260.))
                    .overflow_y_scroll()
                    .child(table([], rows, c)),
            )
            .child(
                self.buttons(
                    Button::new("clear")
                        .debug_selector(|| "clear".into())
                        .danger()
                        .label(trf("Expire and remove {n}", &[("n", &count)]))
                        .disabled(self.busy || count == 0)
                        .on_click(cx.listener(|this, _, _, cx| this.clear(cx))),
                    cx,
                ),
            );
        Some(form.into_any_element())
    }

    fn phone_form(&self, s: &ServerStatus, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let ready = !self.busy && !self.chosen.is_empty() && self.phone_name(cx).is_some();
        let label = |text| div().text_sm().text_color(c.dim).child(text);
        div()
            .w(px(440.))
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(tr("Add phone")),
            )
            .child(label(tr(
                "iPhone and Android phones join with the free WireGuard app, through this device. They connect while it is on.",
            )))
            .child(self.choice(s, tr("Groups"), c, cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(label(tr("Name (English letters and digits)")))
                    .child(Input::new(&self.phone)),
            )
            .child(
                self.buttons(
                    Button::new("add-phone")
                        .debug_selector(|| "add-phone".into())
                        .primary()
                        .label(tr("Create"))
                        .disabled(!ready)
                        .on_click(cx.listener(|this, _, _, cx| this.add_phone(cx))),
                    cx,
                ),
            )
            .into_any_element()
    }

    /// A code with its QR code
    fn on_screen(
        &self,
        status: &ServerStatus,
        s: &Shown,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let code = s.code.clone();
        let phone = s.phone.is_some();
        let hint = if phone {
            tr("Install WireGuard on the phone, tap + and scan this QR code.")
        } else {
            tr("Paste it into retail settings on the other device to join.")
        };
        let once = tr(
            "It is shown only now, and is for one phone. A new one can be made in the device list.",
        );
        div()
            .debug_selector(|| "code".into())
            .w(px(340.))
            .flex()
            .flex_col()
            .items_center()
            .gap_4()
            .text_center()
            .child(
                div()
                    .w_full()
                    .truncate()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(s.title.clone()),
            )
            .child(qr(&s.code))
            .child(
                div()
                    .text_sm()
                    .text_color(c.dim)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(hint)
                    .children(groups::joined_as(status, &s.groups, phone))
                    .children(s.expires_at.map(server::one_time_left))
                    .when(phone, |d| d.child(once)),
            )
            .children(
                s.phone
                    .and_then(server::phone_reach)
                    .map(|t| notice(t, c.amber)),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("close-code")
                            .outline()
                            .label(tr("Close"))
                            .on_click(cx.listener(|this, _, _, cx| this.close_over(cx))),
                    )
                    .child(
                        Button::new("copy-code")
                            .primary()
                            .icon(IconName::Copy)
                            .label(if phone {
                                tr("Copy settings")
                            } else {
                                tr("Copy code")
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if phone {
                                    cx.write_to_clipboard(ClipboardItem::new_string(code.clone()));
                                    let said = tr("Settings copied. They let a device into your network, so keep them private.");
                                    cx.emit(Said(said.into(), false));
                                } else {
                                    this.copy_code(code.clone(), cx);
                                }
                            })),
                    ),
            )
            .into_any_element()
    }

    fn back(&self, c: Colors, cx: &Context<Self>) -> impl IntoElement + use<> {
        side_button("back", IconName::ArrowLeft, tr("Back"), c)
            .debug_selector(|| "back".into())
            .on_click(cx.listener(|_, _, _, cx| cx.emit(Back)))
    }

    fn web_button(&self, cx: &mut Context<Self>) -> Button {
        Button::new("web")
            .icon(IconName::Globe)
            .label(tr("Manage on the web"))
            .on_click(cx.listener(|this, _, _, cx| this.open_web(cx)))
    }

    /// No server runs here: what one is for, and the button to open it
    fn idle(&self, s: &ServerStatus, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let other = (self.used.as_ref()).and_then(|used| server::other_network(used, s));
        let moves = other.map(|other| {
            trf(
                "This device is connected to {other}. Opening a server moves it to the new network; {other} stays in the server list in Settings.",
                &[("other", &other)],
            )
        });
        self.alone(c, cx)
            .child(
                div()
                    .size(px(56.))
                    .rounded(px(16.))
                    .bg(c.accent.opacity(0.14))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Icon::new(IconName::Network).large().text_color(c.accent)),
            )
            .child(
                div()
                    .text_2xl()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(tr("Open a network")),
            )
            .child(div().max_w(px(480.)).text_center().text_color(c.dim).child(tr(
                "Run the server for your own network on this device. Other devices join with an invite code or QR code; retail opens the ports on your router automatically where it can.",
            )))
            .children(moves.map(|t| notice(t, c.amber).max_w(px(480.))))
            .children(s.last_error.clone().map(|e| notice(e, c.red).max_w(px(480.))))
            .child(
                div()
                    .mt_2()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("open-server")
                            .debug_selector(|| "open-server".into())
                            .primary()
                            .label(if self.busy {
                                tr("Opening…")
                            } else {
                                tr("Open server")
                            })
                            .loading(self.busy)
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let req = ServerStartRequest {
                                    join: true,
                                    ..Default::default()
                                };
                                this.change("/server/start".into(), req, cx);
                            })),
                    )
                    .child(self.restore_button(cx))
                    .child(self.web_button(cx).outline()),
            )
            .into_any_element()
    }

    /// The whole page, for one thing in its middle
    fn alone(&self, c: Colors, cx: &mut Context<Self>) -> gpui::Div {
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .p_8()
            .child(
                div()
                    .absolute()
                    .top_2()
                    .left_2()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(self.back(c, cx))
                    .when(self.there || self.choice_of_two(), |d| {
                        d.child(self.which(cx))
                    }),
            )
    }

    fn running(&self, s: &ServerStatus, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let content = match self.part {
            Part::Devices => self.devices(s, c, cx),
            Part::Groups => self.groups(s, c, cx),
            Part::Invites => self.invites(s, c, cx),
            Part::Security => self.security(s, c, cx),
            Part::Connection => self.connection(s, c, cx),
            Part::Backup => self.backup(c, cx),
        };
        div()
            .size_full()
            .flex()
            .child(self.sidebar(s, c, cx))
            .child(
                div().flex_1().min_w_0().h_full().child(
                    div()
                        .id(("part", self.part as usize))
                        .size_full()
                        .child(div().p_6().flex().flex_col().gap_4().child(content))
                        .overflow_y_scrollbar(),
                ),
            )
            .into_any_element()
    }

    fn sidebar(&self, s: &ServerStatus, c: Colors, cx: &mut Context<Self>) -> impl IntoElement {
        let parts = [
            (Part::Devices, IconName::HardDrive, s.nodes.len()),
            (Part::Groups, IconName::LayoutDashboard, s.groups.len()),
            (
                Part::Invites,
                IconName::CircleUser,
                server::invites(s).len(),
            ),
            (Part::Security, IconName::CircleCheck, 0),
            (Part::Connection, IconName::Globe, 0),
            (Part::Backup, IconName::Inbox, 0),
        ];
        // Backups are made and restored on the server's own device only
        let there = matches!(self.at(), At::There(_));
        let parts = (parts.into_iter()).filter(|p| !there || p.0 != Part::Backup);
        let rows = parts.map(|(part, icon, count)| {
            let label = match part {
                Part::Devices => tr("Devices"),
                Part::Groups => tr("Groups"),
                Part::Invites => tr("Invites"),
                Part::Security => tr("Security"),
                Part::Connection => tr("Connection"),
                Part::Backup => tr("Backup"),
            };
            // Something there keeps devices from reaching the server
            let trouble = part == Part::Connection && s.notice.is_some();
            side_button(label, icon, label, c)
                .debug_selector(move || format!("{part:?}"))
                .when(self.part == part, |d| d.bg(c.accent.opacity(0.14)))
                .child(div().flex_1())
                .when(count > 0, |d| {
                    d.child(div().text_xs().text_color(c.dim).child(count.to_string()))
                })
                .when(trouble, |d| d.child(dot(c.amber)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.part = part;
                    this.armed = None;
                    cx.notify();
                }))
        });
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
            .child(self.back(c, cx))
            .child(self.which(cx))
            .children(rows)
            .child(div().flex_1())
            .child(
                side_button("web", IconName::ExternalLink, tr("Manage on the web"), c)
                    .on_click(cx.listener(|this, _, _, cx| this.open_web(cx))),
            )
    }

    fn new_invite(&self, cx: &mut Context<Self>) -> Button {
        Button::new("new-invite")
            .debug_selector(|| "new-invite".into())
            .primary()
            .icon(IconName::Plus)
            .label(tr("Create invite"))
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| this.open_draft(window, cx)))
    }

    fn devices(&self, s: &ServerStatus, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let online = s.nodes.iter().filter(|n| n.online).count();
        let count = trf(
            "{online} of {total} connected",
            &[("online", &online), ("total", &s.nodes.len())],
        );
        let rows: Vec<_> = (s.nodes.iter())
            .map(|n| self.node_row(s, n, c, cx))
            .collect();
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                title(tr("Devices"), Some(count), c)
                    .child(
                        Button::new("new-phone")
                            .debug_selector(|| "new-phone".into())
                            .outline()
                            .label(tr("Add phone"))
                            .disabled(self.busy)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.open_phone(window, cx)),
                            ),
                    )
                    .child(self.new_invite(cx)),
            )
            .child(if rows.is_empty() {
                empty(tr("No devices yet. Create an invite to add one."), c)
            } else {
                let names = [
                    (tr("Name"), None),
                    (tr("Groups"), Some(GROUPS)),
                    (tr("Address"), Some(ADDRESS)),
                    (tr("Status"), Some(STATUS)),
                    ("", Some(MENU)),
                ];
                table(names, rows, c)
            })
            .children(
                server::removal_note(s).map(|note| prose(note).px_1().text_xs().text_color(c.dim)),
            )
            .into_any_element()
    }

    fn unfold(&mut self, row: (Part, i64), cx: &mut Context<Self>) {
        self.unfolded = (self.unfolded != Some(row)).then_some(row);
        cx.notify();
    }

    /// A name with the arrow that opens its row, and more below it
    fn folded(
        &self,
        key: (Part, i64),
        name: String,
        below: Option<gpui::Div>,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let id = format!("unfold-{:?}-{}", key.0, key.1);
        let selector = id.clone();
        let icon = if self.unfolded == Some(key) {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        };
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap_1()
            .child(
                div().flex_none().ml(px(-6.)).text_color(c.dim).child(
                    Button::new(SharedString::from(id))
                        .debug_selector(move || selector.clone())
                        .ghost()
                        .xsmall()
                        .icon(icon)
                        .accessibility_label(name.clone())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            // Not once more for the row around it
                            cx.stop_propagation();
                            this.unfold(key, cx);
                        })),
                ),
            )
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .child(div().truncate().child(name))
                    .children(below),
            )
    }

    /// A row whose `cells` open it, with `facts` below while it is
    fn folding(
        &self,
        key: (Part, i64),
        cells: gpui::Div,
        menu: impl IntoElement,
        facts: impl FnOnce() -> Vec<Detail>,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let cells = cells
            .id(SharedString::from(format!("row-{:?}-{}", key.0, key.1)))
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(GAP))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| this.unfold(key, cx)));
        div()
            .child(row(c).child(cells).child(menu))
            .when(self.unfolded == Some(key), |d| {
                d.child(
                    div()
                        .debug_selector(|| "facts".into())
                        .flex()
                        .flex_col()
                        .gap_2()
                        .pl(px(38.))
                        .pr_4()
                        .pb_3()
                        .text_sm()
                        .children(facts().into_iter().map(|f| {
                            div()
                                .flex()
                                .gap(px(GAP))
                                .child(cell(FACT).text_color(c.dim).child(prose(f.label)))
                                .child(
                                    said(f.value, c)
                                        .flex_1()
                                        .min_w_0()
                                        .when(f.warns, |d| d.text_color(c.amber)),
                                )
                        })),
                )
            })
            .into_any_element()
    }

    /// What can be done with a row, as the last thing in it
    fn more(
        &self,
        id: String,
        name: String,
        items: impl Fn(PopupMenu) -> PopupMenu + 'static,
    ) -> impl IntoElement {
        let selector = id.clone();
        Button::new(SharedString::from(id))
            .debug_selector(move || selector.clone())
            .ghost()
            .small()
            .icon(IconName::Ellipsis)
            .accessibility_label(name)
            .disabled(self.busy)
            .dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |menu, _, _| items(menu))
    }

    fn node_row(
        &self,
        s: &ServerStatus,
        n: &ServerNode,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let me = self.me(s) == Some(n.id);
        let own = s.own == Some(n.id) || me;
        let seen = if me {
            tr("This device").to_string()
        } else if n.online {
            tr("Connected").to_string()
        } else {
            server::last_seen(n.last_seen)
        };
        let (id, phone, name) = (n.id, n.wireguard, device(s, n));
        let armed = [Step::Remove(id), Step::RemoveBoth(id), Step::NewPhone(id)]
            .into_iter()
            .find(|s| self.is_armed(*s));
        // One that still works would let it, or whoever has it now, back in
        let invite = s.invites.iter().find(|i| Some(i.id) == n.invite_id);
        let open = invite.is_some_and(|i| i.reusable && server::usable(i));
        let acts = self.acts(s, n);
        let this = cx.entity();
        let menu = self.more(format!("node-{id}"), name.clone(), move |menu| {
            let menu = menu.item(item(&this, tr("Change groups…"), move |s, _, cx| {
                s.open_regroup(Whose::Node(id), cx)
            }));
            let menu = if phone {
                menu.item(item(&this, tr("New QR"), move |s, _, cx| {
                    s.step(Step::NewPhone(id), cx)
                }))
            } else {
                menu
            };
            let menu = acts.iter().fold(menu, |menu, &(label, act)| {
                menu.item(item(&this, label, move |s, window, cx| {
                    s.act(id, act, window, cx)
                }))
            });
            // Without the server's device there is no network, and without
            // this one nobody manages it from here
            if own {
                return menu;
            }
            let menu = menu
                .separator()
                .item(item(&this, tr("Remove"), move |s, _, cx| {
                    s.step(Step::Remove(id), cx)
                }));
            if !open {
                return menu;
            }
            let both = tr("Remove and expire its invite");
            menu.item(item(&this, both, move |s, _, cx| {
                s.step(Step::RemoveBoth(id), cx)
            }))
        });
        let key = (Part::Devices, id);
        let cells = div()
            .child(self.folded(key, name, Some(more::below(s, n, c)), c, cx))
            // The words of the second click take the place of the rest
            .map(|d| match armed {
                Some(step) => d.child(apart(
                    self.danger("again", "", step, cx)
                        .debug_selector(move || format!("again-{id}"))
                        .small(),
                )),
                None => d
                    .child(cell(GROUPS).child(groups::names_cell(s, &n.groups, c)))
                    .child(cell(ADDRESS).child(n.ip.to_string()))
                    .child({
                        let on = if n.online { c.accent } else { c.gray };
                        more::state(n, seen, dot(on).into_any_element(), c)
                    }),
            });
        self.folding(key, cells, menu, || server::about(s, n), c, cx)
    }

    fn invites(&self, s: &ServerStatus, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let list = server::invites(s);
        let rows: Vec<_> = list
            .iter()
            .map(|i| {
                let joined = server::joined(s, i.id).next().is_some();
                self.invite_row(s, i, joined, c, cx)
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(title(tr("Invites"), None, c).child(self.new_invite(cx)))
            .children(installer(Sends::global(cx).read(cx).installer.as_ref(), c))
            .child(if rows.is_empty() {
                empty(tr("No invites yet. Create one to add devices."), c)
            } else {
                let names = [
                    (tr("Name"), None),
                    (tr("Devices that join go in"), None),
                    ("", Some(CODE)),
                    ("", Some(MENU)),
                ];
                table(names, rows, c)
            })
            .child(self.programs_panel(c, cx))
            .into_any_element()
    }

    fn invite_row(
        &self,
        s: &ServerStatus,
        i: &ServerInvite,
        joined: bool,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (id, named) = (i.id, i.name.is_some());
        let armed = [Step::Revoke(id), Step::NewCode(id)]
            .into_iter()
            .find(|s| self.is_armed(*s));
        let (this, at) = (cx.entity(), self.at());
        let menu = self.more(
            format!("invite-{id}"),
            server::invite_title(i),
            move |menu| {
                let mut menu = menu.item(item(&this, tr("Change groups…"), move |s, _, cx| {
                    s.open_regroup(Whose::Invite(id), cx)
                }));
                if named {
                    menu = menu
                        .separator()
                        .item(item(&this, tr("Copy code"), move |s, _, cx| {
                            s.code(id, true, cx)
                        }))
                        .item(item(&this, tr("New code"), move |s, _, cx| {
                            s.step(Step::NewCode(id), cx)
                        }))
                        .separator();
                    for (variant, os) in server::CLIENTS {
                        let label = trf("Installer for {os}", &[("os", &os)]);
                        menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                            Sends::global(cx).update(cx, |s, cx| s.save(at, id, variant, cx));
                        }));
                    }
                }
                menu = menu
                    .separator()
                    .item(item(&this, tr("Expire"), move |s, _, cx| {
                        s.step(Step::Revoke(id), cx)
                    }));
                if joined {
                    menu = menu.item(item(&this, tr("Remove its devices…"), move |s, _, cx| {
                        s.open_clearing(id, cx)
                    }));
                }
                menu
            },
        );
        let key = (Part::Invites, id);
        let state = div()
            .text_xs()
            .text_color(c.dim)
            .child(prose(server::invite_state(i)));
        let cells = div()
            .child(self.folded(key, server::invite_title(i), Some(state), c, cx))
            .map(|d| match armed {
                Some(step) => d.child(apart(self.danger("again", "", step, cx).small())),
                None => d.child(groups::names_cell(s, &i.groups, c).flex_1()).child(
                    cell(CODE).flex().justify_end().when(named, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("show-{id}")))
                                .debug_selector(move || format!("show-{id}"))
                                .outline()
                                .small()
                                .label(tr("Show code and QR"))
                                .disabled(self.busy)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    // The row stays as it is
                                    cx.stop_propagation();
                                    this.code(id, false, cx);
                                })),
                        )
                    }),
                ),
            });
        let facts = || {
            vec![Detail {
                label: tr("Groups"),
                value: Value::List(retail_client::groups::list(&s.groups, &i.groups)),
                warns: false,
            }]
        };
        self.folding(key, cells, menu, facts, c, cx)
    }

    /// Where the server is reached, the tunnel, what stands in the way, and
    /// closing it
    fn connection(&self, s: &ServerStatus, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let color = |tone| match tone {
            Tone::Good => c.text,
            Tone::Fair => c.amber,
            Tone::Off => c.dim,
            Tone::Bad => c.red,
        };
        let facts = server::facts(s).into_iter().map(|f| {
            row(c)
                .child(cell(LABEL).text_color(c.dim).child(f.label))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(color(f.tone))
                        .child(prose(f.value)),
                )
                .into_any_element()
        });
        let tunnel = server::tunnel(s);
        let on = s.tunnel.is_some();
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(title(tr("Connection"), None, c))
            .children(s.notice.as_ref().map(|n| {
                let mut text = server::notice_text(n);
                if !on {
                    text.push('\n');
                    text.push_str(tr(
                        "Or turn on the internet tunnel: devices then reach this server through Cloudflare from any network.",
                    ));
                }
                notice(text, c.amber)
            }))
            .child(table([], facts.collect(), c))
            .child(
                panel(c)
                    .child(two_lines(tunnel.label.into(), tunnel.value, c))
                    .child(
                        Switch::new("tunnel")
                            .checked(on)
                            .disabled(self.busy)
                            .accessibility_label(tr("Internet tunnel"))
                            .on_change(cx.listener(|this, on: &bool, _, cx| {
                                let req = TunnelRequest { on: *on };
                                this.change("/server/tunnel".into(), req, cx);
                            })),
                    ),
            )
            .child(self.range(s, c, cx))
            // Only its own device could open it again
            .when(matches!(self.at(), At::Here(_)), |d| {
                d.child(
                    panel(c)
                        .child(two_lines(
                            tr("Close server").into(),
                            tr("No device can join until you open it again.").into(),
                            c,
                        ))
                        .child(
                            self.danger("stop", tr("Close server"), Step::Stop, cx)
                                .debug_selector(|| "stop".into()),
                        ),
                )
            })
            .into_any_element()
    }

    /// Red once the first click was made, and saying what the second does
    fn danger(
        &self,
        id: impl Into<SharedString>,
        label: &'static str,
        step: Step,
        cx: &mut Context<Self>,
    ) -> Button {
        let button = Button::new(id.into())
            .disabled(self.busy)
            .on_click(cx.listener(move |this, _, _, cx| this.step(step, cx)));
        if self.is_armed(step) {
            button.danger().label(match step {
                Step::Stop => tr("Click again to close the server"),
                Step::Remove(_) => tr("Click again to remove"),
                Step::RemoveBoth(_) => tr("Click again to remove both"),
                Step::Revoke(_) => tr("Click again to expire"),
                Step::NewCode(_) => tr("Click again to replace the code"),
                Step::NewPhone(_) => tr("Click again to replace the QR"),
                Step::DeleteGroup(_) => tr("Click again to delete"),
            })
        } else {
            button.outline().label(label)
        }
    }
}

impl Render for Server {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = Colors::new(cx.theme().mode.is_dark());
        match &self.status {
            None => self
                .alone(c, cx)
                .child(div().text_color(c.dim).child(tr("Checking…")))
                .into_any_element(),
            Some(Err(e)) => self
                .alone(c, cx)
                .child(notice(e.clone(), c.red))
                .into_any_element(),
            Some(Ok(s)) if s.running => self.running(s, c, cx),
            Some(Ok(s)) => self.idle(s, c, cx),
        }
    }
}

/// Widths of the columns beside the first, which takes the rest
/// A text, or names each in a frame of its own: a name may take several words
fn said(value: Value, c: Colors) -> gpui::Div {
    match value {
        Value::Text(t) => prose(t),
        Value::List(names) if names.is_empty() => div().text_color(c.dim).child(tr("None")),
        Value::List(names) => div()
            .flex()
            .flex_wrap()
            .gap(px(6.))
            .children(names.into_iter().map(|n| {
                div()
                    .max_w_full()
                    .px_2()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(c.border)
                    .bg(c.bg)
                    .child(prose(n))
            })),
    }
}

/// What is in a row that opens on a click, but does something else itself
fn apart(what: impl IntoElement) -> impl IntoElement {
    div()
        .id("apart")
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(what)
}

/// The labels of what a row unfolds
const FACT: f32 = 150.;
const GROUPS: f32 = 128.;
const ADDRESS: f32 = 108.;
const STATUS: f32 = 112.;
/// For "Show code and QR"
const CODE: f32 = 140.;
const MENU: f32 = 24.;
pub const LABEL: f32 = 120.;
const GAP: f32 = 12.;

pub fn cell(width: f32) -> gpui::Div {
    div().w(px(width)).flex_none()
}

pub fn row(c: Colors) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap(px(GAP))
        .px_4()
        .py_2()
        .min_h(px(44.))
        .border_color(c.border)
}

/// Rows with lines between them, under the names of the columns if any
pub fn table<const N: usize>(
    names: [(&'static str, Option<f32>); N],
    rows: Vec<AnyElement>,
    c: Colors,
) -> AnyElement {
    let head = (N > 0).then(|| {
        row(c)
            .min_h(px(32.))
            .py_1()
            .text_xs()
            .text_color(c.dim)
            .children(names.map(|(name, width)| match width {
                Some(w) => cell(w).child(name),
                None => div().flex_1().min_w_0().child(name),
            }))
            .into_any_element()
    });
    div()
        .rounded(px(12.))
        .bg(c.surface)
        .border_1()
        .border_color(c.border)
        .children(head.into_iter().chain(rows).enumerate().map(|(i, r)| {
            div()
                .when(i > 0, |d| d.border_t_1().border_color(c.border))
                .child(r)
        }))
        .into_any_element()
}

/// A box for one setting: its name, a line about it and its switch or button
pub fn panel(c: Colors) -> gpui::Div {
    row(c).py_3().rounded(px(12.)).bg(c.surface).border_1()
}

pub fn title(text: &'static str, more: Option<String>, c: Colors) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap_3()
        .min_h(px(36.))
        .child(
            div()
                .text_2xl()
                .font_weight(FontWeight::SEMIBOLD)
                .child(text),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(c.dim)
                .children(more),
        )
}

fn empty(text: &'static str, c: Colors) -> AnyElement {
    div()
        .py(px(56.))
        .rounded(px(12.))
        .border_1()
        .border_dashed()
        .border_color(c.border)
        .text_color(c.dim)
        .child(centered(text))
        .into_any_element()
}

pub fn two_lines(first: String, second: String, c: Colors) -> impl IntoElement {
    div()
        .flex_1()
        .min_w_0()
        .child(div().truncate().child(first))
        .child(div().truncate().text_xs().text_color(c.dim).child(second))
}

/// The same with a second line that is a sentence, and so not cut off
pub fn explained(first: String, about: String, c: Colors) -> impl IntoElement {
    div()
        .flex_1()
        .min_w_0()
        .child(div().truncate().child(first))
        .child(prose(about).text_xs().text_color(c.dim))
}

pub fn notice(text: String, color: gpui::Hsla) -> gpui::Div {
    div()
        .px_4()
        .py_3()
        .rounded(px(10.))
        .bg(color.opacity(0.12))
        .text_sm()
        .child(prose(text))
}

/// An entry of a row's menu
fn item(
    page: &Entity<Server>,
    label: &'static str,
    run: impl Fn(&mut Server, &mut Window, &mut Context<Server>) + 'static,
) -> PopupMenuItem {
    let page = page.clone();
    PopupMenuItem::new(label)
        .on_click(move |_, window, cx| page.update(cx, |page, cx| run(page, window, cx)))
}

/// One of a few; a click on the chosen one keeps it
pub fn choices<T: Copy + 'static>(
    id: &'static str,
    options: &[(&'static str, bool, T)],
    c: Colors,
    choose: impl Fn(&T, &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    let was: Vec<bool> = options.iter().map(|o| o.1).collect();
    let values: Vec<T> = options.iter().map(|o| o.2).collect();
    ToggleGroup::new(id)
        .segmented()
        .single()
        .outline()
        .children(options.iter().enumerate().map(|(i, (label, on, _))| {
            Toggle::new(SharedString::from(format!("{id}-{i}")))
                .label(*label)
                .checked(*on)
                .when(*on, |t| t.bg(c.accent.opacity(0.18)).text_color(c.accent))
        }))
        .on_click(move |now, window, cx| {
            let new = now.iter().zip(&was).position(|(now, was)| *now && !was);
            if let Some(i) = new {
                choose(&values[i], window, cx);
            }
        })
}

/// How saving an installer goes
fn installer(state: Option<&Installer>, c: Colors) -> Option<AnyElement> {
    Some(match state? {
        Installer::Saving => notice(
            tr("Preparing the installer… The first one for another system is fetched from GitHub and takes a while.").into(),
            c.accent,
        )
        .into_any_element(),
        Installer::Failed(e) => notice(e.clone(), c.red).into_any_element(),
        Installer::Saved(path) => {
            let file = path.clone();
            notice(server::saved_note(path), c.accent)
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div().child(
                        Button::new("reveal")
                            .outline()
                            .small()
                            .label(tr("Show in folder"))
                            .on_click(move |_, _, _| server::reveal(&file)),
                    ),
                )
                .into_any_element()
        }
    })
}

/// Dark on a white tile, which scanners want
fn qr(data: &str) -> impl IntoElement {
    let code =
        qrcode::QrCode::with_error_correction_level(data.as_bytes(), qrcode::EcLevel::M).ok();
    div()
        .flex_none()
        .p_2()
        .rounded(px(8.))
        .bg(rgb(0xffffff))
        .child(
            canvas(
                |_, _, _| (),
                move |b, _, window, _| {
                    let Some(code) = code else { return };
                    let n = code.width();
                    // Edges on whole pixels of the screen: no seams between
                    // squares
                    let scale = window.scale_factor();
                    let at = |i: usize| {
                        let side = f32::from(b.size.width) * scale;
                        px((side * i as f32 / n as f32).round() / scale)
                    };
                    for (i, color) in code.to_colors().iter().enumerate() {
                        if *color == qrcode::Color::Dark {
                            let (x, y) = (i % n, i / n);
                            let origin = b.origin + point(at(x), at(y));
                            let size = size(at(x + 1) - at(x), at(y + 1) - at(y));
                            window.paint_quad(fill(gpui::Bounds { origin, size }, rgb(0x000000)));
                        }
                    }
                },
            )
            .size(px(220.)),
        )
}

#[cfg(test)]
impl Server {
    /// What retaild would answer
    pub fn answer(&mut self, s: ServerStatus, cx: &mut Context<Self>) {
        self.status = Some(Ok(s));
        self.settle(cx);
    }

    pub fn show_clearing(&mut self, id: i64, cx: &mut Context<Self>) {
        self.open_clearing(id, cx);
    }

    /// The devices that would stay
    pub fn kept(&self) -> Option<Vec<i64>> {
        self.clearing.as_ref().map(|d| d.keep.clone())
    }

    /// The groups ticked in the open form
    pub fn ticked(&self) -> Vec<i64> {
        self.chosen.clone()
    }

    /// The group in the editor
    pub fn edited_group(&self) -> Option<Group> {
        self.editing.as_ref().map(|e| e.group.clone())
    }

    pub fn show_code(&mut self, code: &str, cx: &mut Context<Self>) {
        self.show(Shown {
            title: "a".into(),
            code: code.into(),
            expires_at: None,
            phone: None,
            groups: Vec::new(),
        });
        cx.notify();
    }

    /// (a code is on screen, the form is open, a step waits for its click)
    pub fn open_parts(&self) -> (bool, bool, bool) {
        (
            self.shown.is_some(),
            self.draft.is_some()
                || self.adding_phone
                || self.clearing.is_some()
                || self.regrouping.is_some()
                || self.editing.is_some()
                || self.form.is_some(),
            self.armed.is_some(),
        )
    }
}
