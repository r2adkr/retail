//! What the server page has besides devices, groups and invites: access rules
//! and keys, backups and the change log, the forms these need, and the choice
//! between the network hosted here and one another device lets this one manage.

use std::path::PathBuf;
use std::time::Duration;

use gpui::{
    AnyElement, Context, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputState};
use gpui_component::menu::{DropdownMenu, PopupMenuItem};
use gpui_component::{Disableable, IconName, Sizable};
use retail_client::groups::device;
use retail_client::i18n::{tr, trf};
use retail_client::manage::At;
use retail_client::server;
use retail_proto::acl::{AclPolicy, AclRule};
use retail_proto::api::{
    AclRequest, AdminRequest, AuditEntry, AuditResponse, BackupRequest, BackupResponse,
    ClientFiles, ExpiryRequest, HelperDeviceRequest, MeshCidrRequest, RenewRequest, RestoreRequest,
    RoutesRequest, ServerNode, ServerStatus, TagsRequest,
};
use retail_proto::route::Ipv4Net;

use super::{Said, Server, WAIT, cell, notice, panel, row, table, title, two_lines};
use crate::view::{Colors, api};

/// Shorter passphrases are refused
const PASSPHRASE: usize = 8;

/// A form over the window
pub(super) enum Form {
    /// The tags of a device
    Tags(i64),
    /// The addresses devices get
    Range,
    /// A new access rule
    Rule {
        from: String,
        to: String,
    },
    Backup,
    /// From this file
    Restore(Option<PathBuf>),
    Log(Vec<AuditEntry>),
    /// The programs installers are made of
    Programs(Vec<ClientFiles>),
    Sure(Sure),
}

/// A change that is explained first
pub(super) struct Sure {
    title: &'static str,
    text: String,
    path: String,
    body: serde_json::Value,
    /// Once it is done
    said: String,
}

fn json(body: impl serde::Serialize) -> serde_json::Value {
    serde_json::to_value(body).unwrap_or_default()
}

fn field(label: &'static str, input: &Entity<InputState>, c: Colors) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().text_sm().text_color(c.dim).child(label))
        .child(Input::new(input))
}

fn small(text: impl Into<SharedString>, c: Colors) -> gpui::Div {
    div().text_sm().text_color(c.dim).child(text.into())
}

fn split(text: &str) -> Vec<String> {
    let parts = text.split(',').map(|t| t.trim().to_ascii_lowercase());
    parts.filter(|t| !t.is_empty()).collect()
}

impl Server {
    // --- Which network ---

    /// Where what the page shows is managed
    pub(super) fn at(&self) -> At {
        match self.used.as_ref().and_then(|u| u.manage) {
            Some(host) if self.there => At::There(host),
            _ => At::Here(api()),
        }
    }

    /// This device in the network on the page
    pub(super) fn me(&self, s: &ServerStatus) -> Option<i64> {
        match self.at() {
            At::Here(_) => s.own,
            At::There(_) => {
                let ip = self.used.as_ref()?.self_node.as_ref()?.ip;
                s.nodes.iter().find(|n| n.ip == ip).map(|n| n.id)
            }
        }
    }

    /// What the network another device lets this one manage is called
    fn other(&self) -> Option<String> {
        let used = self.used.as_ref()?;
        let ip = *used.manage?.ip();
        let host = used.peers.iter().find(|p| p.ip == ip);
        let host = host.map_or_else(|| ip.to_string(), |p| p.hostname.clone());
        Some(trf("Network of {host}", &[("host", &host)]))
    }

    /// This device may manage a network besides its own
    pub(super) fn choice_of_two(&self) -> bool {
        self.used.as_ref().is_some_and(|u| u.manage.is_some())
    }

    pub fn go(&mut self, there: bool, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.picked = true;
        if self.there != there {
            self.turn_to(there, cx);
        }
    }

    fn turn_to(&mut self, there: bool, cx: &mut Context<Self>) {
        self.leave();
        self.there = there;
        self.misses = 0;
        self.status = None;
        self.refresh(cx);
        cx.notify();
    }

    /// Whether an answer only got lost on its way from another device: what
    /// is shown, and the form someone types in, stay until that goes on
    pub fn missed(&mut self, at: At, answer: &Result<ServerStatus, String>) -> bool {
        self.misses = match answer {
            Err(_) => self.misses.saturating_add(1),
            Ok(_) => 0,
        };
        let known = matches!(self.status, Some(Ok(_)));
        matches!(at, At::There(_)) && known && (1..3).contains(&self.misses)
    }

    /// Whether the page moved on by itself: to the other network if none is
    /// hosted here, and back once this device may not manage it any more
    pub(super) fn moved(&mut self, cx: &mut Context<Self>) -> bool {
        let may = self.used.as_ref().is_some_and(|u| u.manage.is_some());
        let idle = matches!(&self.status, Some(Ok(s)) if !s.running);
        // Closing the server here is no reason to show another
        self.picked |= !self.there && matches!(&self.status, Some(Ok(s)) if s.running);
        let there = if self.there {
            may
        } else {
            may && idle && !self.picked
        };
        if there == self.there || self.busy {
            return false;
        }
        self.turn_to(there, cx);
        true
    }

    /// The name of the network, a choice if there are two
    pub(super) fn which(&self, cx: &Context<Self>) -> AnyElement {
        let Some(other) = self.other() else {
            return div()
                .px_2()
                .py_2()
                .font_weight(FontWeight::SEMIBOLD)
                .child(tr("My network"))
                .into_any_element();
        };
        let here = tr("This device's network").to_string();
        let label = if self.there {
            other.clone()
        } else {
            here.clone()
        };
        let options = vec![(here, !self.there, false), (other, self.there, true)];
        self.picker("which", label, options, cx, Self::go)
            .w_full()
            .accessibility_label(tr("Network to manage"))
            .into_any_element()
    }

    /// A button that shows what is chosen and opens the other choices
    fn picker<T: Clone + 'static>(
        &self,
        id: &'static str,
        label: String,
        options: Vec<(String, bool, T)>,
        cx: &Context<Self>,
        choose: fn(&mut Self, T, &mut Context<Self>),
    ) -> Picker {
        let this = cx.entity();
        Picker(
            Button::new(id)
                .debug_selector(move || id.into())
                .outline()
                .label(label)
                .dropdown_caret(true)
                .disabled(self.busy),
            Box::new(move |menu| {
                options.iter().fold(menu, |menu, (label, on, value)| {
                    let (this, value) = (this.clone(), value.clone());
                    menu.item(PopupMenuItem::new(label.clone()).checked(*on).on_click(
                        move |_, _, cx| this.update(cx, |this, cx| choose(this, value.clone(), cx)),
                    ))
                })
            }),
        )
    }

    // --- Changes ---

    /// Has something changed, closes the form it came from and says `said`.
    /// The form stays if it is refused.
    pub(super) fn save_say(
        &mut self,
        path: String,
        body: impl serde::Serialize + Send + 'static,
        said: String,
        cx: &mut Context<Self>,
    ) {
        let at = self.at();
        let work = move || at.change(&path, &body, WAIT);
        self.ask_with(work, cx, move |this, s, cx| {
            this.status = Some(Ok(s));
            this.close_over(cx);
            this.settle(cx);
            cx.emit(Said(said, false));
        });
    }

    fn open_form(&mut self, form: Form, window: &mut Window, cx: &mut Context<Self>) {
        self.close_over(cx);
        let (text, hint) = match (&form, &self.status) {
            (Form::Tags(id), Some(Ok(s))) => {
                let n = s.nodes.iter().find(|n| n.id == *id);
                let tags = n.map(|n| n.tags.join(", ")).unwrap_or_default();
                (tags, tr("e.g. server, family"))
            }
            (Form::Range, Some(Ok(s))) => (s.mesh_cidr().to_string(), "10.88.0.0/24"),
            (Form::Rule { .. }, _) => (
                String::new(),
                tr("Ports, e.g. tcp:22, 443, udp:5000-5100 (empty: all)"),
            ),
            _ => (String::new(), ""),
        };
        self.text.update(cx, |i, cx| {
            i.set_placeholder(hint, window, cx);
            i.set_value(text, window, cx);
        });
        for i in [&self.pass, &self.again] {
            i.update(cx, |i, cx| i.set_value("", window, cx));
        }
        let first = match form {
            Form::Backup | Form::Restore(_) => Some(&self.pass),
            Form::Tags(_) | Form::Range => Some(&self.text),
            _ => None,
        };
        if let Some(first) = first {
            first.update(cx, |i, cx| i.focus(window, cx));
        }
        self.form = Some(form);
        cx.notify();
    }

    fn sure(&mut self, sure: Sure, cx: &mut Context<Self>) {
        self.close_over(cx);
        self.form = Some(Form::Sure(sure));
    }

    fn typed(&self, input: &Entity<InputState>, cx: &Context<Self>) -> String {
        input.read(cx).value().to_string()
    }

    /// What is wrong with the open form, `Some("")` if it is only not
    /// finished
    fn problem(&self, cx: &Context<Self>) -> Option<&'static str> {
        let Some(Ok(s)) = &self.status else {
            return Some("");
        };
        match self.form.as_ref()? {
            Form::Range => {
                let net: Result<Ipv4Net, _> = self.typed(&self.text, cx).trim().parse();
                (net.ok().is_none_or(|n| n == s.mesh_cidr())).then_some("")
            }
            Form::Backup => {
                let (a, b) = (self.typed(&self.pass, cx), self.typed(&self.again, cx));
                match () {
                    () if a.is_empty() => Some(""),
                    () if a.chars().count() < PASSPHRASE => Some(tr("At least 8 characters")),
                    () if b.is_empty() => Some(""),
                    () if a != b => Some(tr("The passphrases differ")),
                    () => None,
                }
            }
            Form::Restore(file) => {
                (file.is_none() || self.typed(&self.pass, cx).is_empty()).then_some("")
            }
            _ => None,
        }
    }

    /// Does what the open form is for
    pub(super) fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.problem(cx).is_some() {
            return;
        }
        let Some(Ok(s)) = &self.status else { return };
        let text = self.typed(&self.text, cx);
        match &self.form {
            Some(Form::Tags(id)) => {
                let req = TagsRequest { tags: split(&text) };
                let path = format!("/server/nodes/{id}/tags");
                self.save_say(path, req, tr("Tags saved").into(), cx);
            }
            Some(Form::Range) => {
                let mesh_cidr = text.trim().to_string();
                let req = MeshCidrRequest { mesh_cidr };
                // From another device the server may be out of reach at once
                let path = "/server/mesh-cidr".into();
                self.ask(path, req, cx, |this, _: serde_json::Value, cx| {
                    this.close_over(cx);
                    cx.emit(Said(tr("Settings saved").into(), false));
                });
            }
            Some(Form::Rule { from, to }) => {
                let mut acl = s.acl.clone().unwrap_or_default();
                acl.rules.push(AclRule {
                    from: vec![from.clone()],
                    to: vec![to.clone()],
                    ports: split(&text),
                });
                self.set_rules(Some(acl), tr("Rule added"), cx);
            }
            Some(Form::Backup) => {
                let at = self.at();
                let passphrase = self.typed(&self.pass, cx);
                let work = move || {
                    let req = BackupRequest { passphrase };
                    let r: BackupResponse = at.post("/server/backup", &req, WAIT)?;
                    server::save_backup(&r.backup)
                };
                self.ask_with(work, cx, |this, path, cx| {
                    this.close_over(cx);
                    let file = path.file_name().unwrap_or_default().to_string_lossy();
                    let said = trf(
                        "Backup saved as {file} in your downloads folder",
                        &[("file", &file)],
                    );
                    cx.emit(Said(said, false));
                    server::reveal(&path);
                });
            }
            Some(Form::Restore(Some(file))) => {
                let (at, file) = (self.at(), file.clone());
                let passphrase = self.typed(&self.pass, cx);
                let work = move || {
                    let backup = std::fs::read_to_string(&file)
                        .map_err(|e| format!("{}: {e}", file.display()))?;
                    let req = RestoreRequest { backup, passphrase };
                    at.change("/server/restore", &req, WAIT)
                };
                self.ask_with(work, cx, |this, s, cx| {
                    this.status = Some(Ok(s));
                    this.close_over(cx);
                    let said = tr("Restored. Turn the server on to continue.");
                    cx.emit(Said(said.into(), false));
                });
            }
            Some(Form::Sure(d)) => {
                let (path, body, said) = (d.path.clone(), d.body.clone(), d.said.clone());
                self.save_say(path, body, said, cx);
            }
            _ => {}
        }
    }

    fn set_rules(&mut self, acl: Option<AclPolicy>, said: &'static str, cx: &mut Context<Self>) {
        let req = AclRequest { acl };
        self.save_say("/server/acl".into(), req, said.into(), cx);
    }

    fn set_expiry(
        &mut self,
        keys: Option<Option<u32>>,
        idle: Option<Option<u32>>,
        cx: &mut Context<Self>,
    ) {
        let Some(Ok(s)) = &self.status else { return };
        let req = ExpiryRequest {
            key_expiry_days: keys.unwrap_or(s.key_expiry_days),
            remove_inactive_days: idle.unwrap_or(s.remove_inactive_days),
        };
        let said = tr("Settings saved").into();
        self.save_say("/server/expiry".into(), req, said, cx);
    }

    /// What the ⋯ menu of a device does besides its groups
    pub(super) fn act(&mut self, id: i64, act: Act, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Ok(s)) = &self.status else { return };
        let Some(n) = s.nodes.iter().find(|n| n.id == id) else {
            return;
        };
        let (path, host) = (format!("/server/nodes/{id}"), device(s, n));
        match act {
            Act::Tags => self.open_form(Form::Tags(id), window, cx),
            Act::Approve => {
                let mut routes = n.approved_routes.clone();
                let new = (n.advertised_routes.iter()).filter(|r| !n.approved_routes.contains(r));
                routes.extend(new.copied());
                let nets: Vec<_> = routes.iter().map(ToString::to_string).collect();
                let text = trf(
                    "{host} will route {nets} for the other devices. Devices with full access to {host} can then reach the hosts there. Continue?",
                    &[("host", &host), ("nets", &nets.join(", "))],
                );
                let sure = Sure {
                    title: tr("Approve routes"),
                    text,
                    path: path + "/routes",
                    body: json(RoutesRequest { routes }),
                    said: tr("Routes approved").into(),
                };
                self.sure(sure, cx);
            }
            Act::StopRoutes => {
                let said = tr("Routing stopped").into();
                self.save_say(path + "/routes", RoutesRequest::default(), said, cx);
            }
            Act::Renew { never } => {
                let said = tr("Key renewed").into();
                self.save_say(path + "/renew", RenewRequest { never }, said, cx);
            }
            Act::Admin(allowed) => {
                let said = match server::kept_from(s, n) {
                    _ if !allowed => tr("Management turned off").into(),
                    Some(host) => trf(
                        "Allowed to manage, but none of its groups lets it connect to {host}.",
                        &[("host", &host)],
                    ),
                    None => trf(
                        "{host} can manage this network in its retail app now",
                        &[("host", &host)],
                    ),
                };
                self.save_say(path + "/admin", AdminRequest { allowed }, said, cx);
            }
            Act::Helper(true) => {
                let text = trf(
                    "{host} will relay connections to this server for devices on other networks. It has to be reachable from the internet: a public address, or a router that opens ports for it. Continue?",
                    &[("host", &host)],
                );
                let sure = Sure {
                    title: tr("Use as helper node"),
                    text,
                    path: "/server/helper-device".into(),
                    body: json(HelperDeviceRequest { id: Some(id) }),
                    said: trf("{host} is the helper node now", &[("host", &host)]),
                };
                self.sure(sure, cx);
            }
            Act::Helper(false) => {
                let req = HelperDeviceRequest::default();
                let said = tr("Helper node removed").into();
                self.save_say("/server/helper-device".into(), req, said, cx);
            }
        }
    }

    /// Everything `act` can do with a device, in the order of its menu
    pub(super) fn acts(&self, s: &ServerStatus, n: &ServerNode) -> Vec<(&'static str, Act)> {
        let (host, me) = (s.own == Some(n.id), self.me(s) == Some(n.id));
        let mut acts = vec![(tr("Edit tags…"), Act::Tags)];
        if server::offers(n).is_some() {
            acts.push((tr("Approve routes"), Act::Approve));
        }
        if !n.approved_routes.is_empty() {
            acts.push((tr("Stop routing its networks"), Act::StopRoutes));
        }
        if !host && (n.expired || n.expires_at.is_some()) {
            acts.push((tr("Renew key"), Act::Renew { never: false }));
            acts.push((tr("Key never expires"), Act::Renew { never: true }));
        } else if !host && s.key_expiry_days.is_some() {
            let label = tr("Key expires as set for the network");
            acts.push((label, Act::Renew { never: false }));
        }
        if !host && !me {
            acts.push(if s.admins.contains(&n.id) {
                (tr("Stop allowing management"), Act::Admin(false))
            } else {
                (tr("Allow managing from this device"), Act::Admin(true))
            });
        }
        if s.helper_device == Some(n.id) {
            acts.push((tr("Stop using as helper node"), Act::Helper(false)));
        } else if !host && !n.wireguard {
            acts.push((tr("Use as helper node"), Act::Helper(true)));
        }
        acts
    }

    fn open_log(&mut self, cx: &mut Context<Self>) {
        let at = self.at();
        let work = move || match at {
            At::Here(api) => retail_client::local::call(
                api,
                "GET",
                "/server/audit?limit=200",
                None,
                Duration::from_secs(5),
            ),
            At::There(_) => Err(String::new()),
        };
        let visit = self.visit;
        self.ask_with(work, cx, move |this, r: AuditResponse, cx| {
            if this.visit == visit {
                this.close_over(cx);
                this.form = Some(Form::Log(r.entries));
            }
        });
    }

    fn open_programs(&mut self, cx: &mut Context<Self>) {
        let at = self.at();
        self.programs(move || Ok(()), at, cx);
    }

    /// Shows the programs after `work`
    fn programs(
        &mut self,
        work: impl FnOnce() -> Result<(), String> + Send + 'static,
        at: At,
        cx: &mut Context<Self>,
    ) {
        let visit = self.visit;
        let work = move || work().and_then(|()| at.clients());
        self.ask_with(work, cx, move |this, list, cx| {
            if this.visit == visit {
                this.close_over(cx);
                this.form = Some(Form::Programs(list));
            }
        });
    }

    fn supply(&mut self, variant: String, cx: &mut Context<Self>) {
        let (at, visit) = (self.at(), self.visit);
        self.choose_files(true, cx, move |this, files, cx| {
            if this.visit == visit {
                let work = move || files.iter().try_for_each(|f| at.supply(&variant, f));
                this.programs(work, at, cx);
            }
        });
    }

    fn choose_files(
        &mut self,
        multiple: bool,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Vec<PathBuf>, &mut Context<Self>) + 'static,
    ) {
        let chosen = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(files))) = chosen.await {
                let _ = this.update(cx, |this, cx| then(this, files, cx));
            }
        })
        .detach();
    }

    // --- Drawing ---

    pub(super) fn restore_button(&self, cx: &mut Context<Self>) -> Button {
        Button::new("restore")
            .debug_selector(|| "restore".into())
            .outline()
            .label(tr("Restore from a backup…"))
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_form(Form::Restore(None), window, cx);
            }))
    }

    pub(super) fn security(
        &self,
        s: &ServerStatus,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(title(tr("Security"), None, c))
            .child(self.rules(s, c, cx))
            .child(heading(tr("Device keys")))
            .child(self.keys(s, c, cx))
            .child(small(tr("A device whose key expired is cut off until you renew it here or it joins again with an invite. The server's device and the helper node never expire."), c))
            .into_any_element()
    }

    fn rules(&self, s: &ServerStatus, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let Some(acl) = &s.acl else {
            let about = tr(
                "Groups decide which devices connect to which. Access rules can narrow that, by device, tag or port.",
            );
            return panel(c)
                .border_color(c.border)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(tr("Access rules"))
                        .child(div().text_xs().text_color(c.dim).child(about)),
                )
                .child(
                    Button::new("rules-on")
                        .debug_selector(|| "rules-on".into())
                        .outline()
                        .label(tr("Turn on access rules"))
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            // One rule for everything, so nothing breaks until
                            // the rules change
                            let all = AclRule {
                                from: vec!["*".into()],
                                to: vec!["*".into()],
                                ports: Vec::new(),
                            };
                            let acl = AclPolicy { rules: vec![all] };
                            this.set_rules(Some(acl), tr("Access rules turned on"), cx);
                        })),
                )
                .into_any_element();
        };
        let side = |of: &[String]| {
            let names: Vec<_> = of.iter().map(|x| server::selector(s, x)).collect();
            names.join(", ")
        };
        let column = |text: String| div().flex_1().min_w_0().truncate().child(text);
        let rows = (acl.rules.iter().enumerate())
            .map(|(i, r)| {
                let ports = if r.ports.is_empty() {
                    tr("all ports").into()
                } else {
                    r.ports.join(", ")
                };
                row(c)
                    .child(column(side(&r.from)))
                    .child(column(side(&r.to)))
                    .child(column(ports).text_color(c.dim))
                    .child(
                        Button::new(SharedString::from(format!("rule-{i}")))
                            .debug_selector(move || format!("rule-{i}"))
                            .ghost()
                            .small()
                            .icon(IconName::Close)
                            .accessibility_label(tr("Remove rule"))
                            .disabled(self.busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(Ok(s)) = &this.status
                                    && let Some(mut acl) = s.acl.clone()
                                    && i < acl.rules.len()
                                {
                                    acl.rules.remove(i);
                                    this.set_rules(Some(acl), tr("Rule removed"), cx);
                                }
                            })),
                    )
                    .into_any_element()
            })
            .collect::<Vec<_>>();
        let none = rows.is_empty();
        let names = [
            (tr("From"), None),
            (tr("To"), None),
            (tr("Ports"), None),
            ("", Some(super::MENU)),
        ];
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                heading(tr("Access rules"))
                    .child(div().flex_1())
                    .child(
                        Button::new("rules-off")
                            .debug_selector(|| "rules-off".into())
                            .outline()
                            .label(tr("Turn off access rules"))
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let sure = Sure {
                                    title: tr("Turn off access rules"),
                                    text: tr("Turn off access rules? They are deleted, and groups alone decide which devices connect to which.").into(),
                                    path: "/server/acl".into(),
                                    body: json(AclRequest::default()),
                                    said: tr("Access rules turned off").into(),
                                };
                                this.sure(sure, cx);
                            })),
                    )
                    .child(
                        Button::new("add-rule")
                            .debug_selector(|| "add-rule".into())
                            .primary()
                            .icon(IconName::Plus)
                            .label(tr("Add rule"))
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                let (from, to) = ("*".into(), "*".into());
                                this.open_form(Form::Rule { from, to }, window, cx);
                            })),
                    ),
            )
            .child(small(
                tr("A connection needs a group and one of these rules to allow it. Replies always come back."),
                c,
            ))
            .map(|d| {
                if none {
                    let text = tr("No rules: devices cannot reach each other.");
                    d.child(notice(text.into(), c.amber))
                } else {
                    d.child(table(names, rows, c))
                }
            })
            .into_any_element()
    }

    fn keys(&self, s: &ServerStatus, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let label = |days: Option<u32>| match days {
            None => tr("Never").to_string(),
            Some(365) => tr("1 year").into(),
            Some(30) => tr("30 days").into(),
            Some(90) => tr("90 days").into(),
            Some(180) => tr("180 days").into(),
            Some(n) => trf("{n} days", &[("n", &n)]),
        };
        let options = |now: Option<u32>, all: &[Option<u32>]| {
            let mut all = all.to_vec();
            // Set from the command line
            if !all.contains(&now) {
                all.push(now);
            }
            (all.into_iter())
                .map(|d| (label(d), d == now, d))
                .collect::<Vec<_>>()
        };
        let days = [None, Some(30), Some(90), Some(180), Some(365)];
        let (keys, idle) = (s.key_expiry_days, s.remove_inactive_days);
        let line = |text| row(c).child(div().flex_1().min_w_0().child(text));
        let rows = vec![
            line(tr("Device keys expire after"))
                .child(self.picker(
                    "key-days",
                    label(keys),
                    options(keys, &days),
                    cx,
                    |this, d, cx| this.set_expiry(Some(d), None, cx),
                ))
                .into_any_element(),
            line(tr("Remove devices not seen for"))
                .child(self.picker(
                    "idle-days",
                    label(idle),
                    options(idle, &days[..4]),
                    cx,
                    |this, d, cx| this.set_expiry(None, Some(d), cx),
                ))
                .into_any_element(),
        ];
        table([], rows, c)
    }

    pub(super) fn backup(&self, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let about = tr(
            "A backup holds this server's devices, groups, invites, rules and keys. Restore it on another device to move the server there; the devices keep their addresses and names.",
        );
        let restoring = tr(
            "To restore one, close the server under Connection first. The button is then on this page.",
        );
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                title(tr("Backup"), None, c).child(
                    Button::new("make-backup")
                        .debug_selector(|| "make-backup".into())
                        .primary()
                        .label(tr("Make a backup…"))
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_form(Form::Backup, window, cx);
                        })),
                ),
            )
            .child(small(about, c))
            .child(small(restoring, c))
            .child(
                panel(c)
                    .border_color(c.border)
                    .child(two_lines(
                        tr("Change log").into(),
                        tr("Who joined, and what was changed on the server.").into(),
                        c,
                    ))
                    .child(
                        Button::new("log")
                            .debug_selector(|| "log".into())
                            .outline()
                            .label(tr("Show"))
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.open_log(cx))),
                    ),
            )
            .into_any_element()
    }

    /// The addresses devices get, on the page about the connection
    pub(super) fn range(
        &self,
        s: &ServerStatus,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        panel(c)
            .border_color(c.border)
            .child(two_lines(
                tr("VPN address range").into(),
                s.mesh_cidr().to_string(),
                c,
            ))
            .child(
                Button::new("range")
                    .debug_selector(|| "range".into())
                    .outline()
                    .label(tr("Change range…"))
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_form(Form::Range, window, cx);
                    })),
            )
    }

    /// Below the invites, whose installers are made of them
    pub(super) fn programs_panel(&self, c: Colors, cx: &mut Context<Self>) -> impl IntoElement {
        panel(c)
            .border_color(c.border)
            .child(div().flex_1().child(tr("Programs for installers")))
            .child(
                Button::new("programs")
                    .debug_selector(|| "programs".into())
                    .outline()
                    .label(tr("Show"))
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| this.open_programs(cx))),
            )
    }

    /// The form that is open
    pub(super) fn more_form(
        &self,
        s: &ServerStatus,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let form = self.form.as_ref()?;
        let problem = self.problem(cx);
        let done = |label: &'static str| {
            Button::new("submit")
                .debug_selector(|| "submit".into())
                .primary()
                .label(label)
                .disabled(self.busy || problem.is_some())
                .on_click(cx.listener(|this, _, _, cx| this.submit(cx)))
        };
        let head = |text: String| {
            div()
                .text_lg()
                .font_weight(FontWeight::SEMIBOLD)
                .child(text)
        };
        let card = |width: f32, text: String| {
            div()
                .debug_selector(|| "form".into())
                .w(px(width))
                .flex()
                .flex_col()
                .gap_4()
                .child(head(text))
        };
        let wrong = problem
            .filter(|p| !p.is_empty())
            .map(|p| div().text_sm().text_color(c.red).child(p));
        let card = match form {
            Form::Tags(id) => {
                let n = s.nodes.iter().find(|n| n.id == *id)?;
                let about =
                    tr("Separate them with commas. Access rules can name devices by their tags.");
                let host = device(s, n);
                card(440., trf("Tags of '{host}'", &[("host", &host)]))
                    .child(small(about, c))
                    .child(Input::new(&self.text))
                    .child(self.buttons(done(tr("Save")), cx))
            }
            Form::Range => {
                let there = matches!(self.at(), At::There(_));
                card(460., tr("Change VPN address range").into())
                    .child(small(tr("Changing the range can change the VPN addresses of devices already on this network. Update devices running older versions of retail before changing it."), c))
                    .when(there, |d| {
                        let text = tr("Changing it can cut this device off for a moment.");
                        d.child(notice(text.into(), c.amber))
                    })
                    .child(field(tr("Private IPv4 range (CIDR)"), &self.text, c))
                    .child(small(
                        tr("Use a private IPv4 network with a prefix length from /8 to /29."),
                        c,
                    ))
                    .child(self.buttons(done(tr("Save range")), cx))
            }
            Form::Rule { from, to } => {
                let all = server::selectors(s);
                let options = |now: &str| {
                    (all.iter())
                        .map(|x| (server::selector(s, x), x == now, x.clone()))
                        .collect::<Vec<_>>()
                };
                let from_pick = self.picker(
                    "rule-from",
                    server::selector(s, from),
                    options(from),
                    cx,
                    |this, x, cx| {
                        if let Some(Form::Rule { from, .. }) = &mut this.form {
                            *from = x;
                        }
                        cx.notify();
                    },
                );
                let to_pick = self.picker(
                    "rule-to",
                    server::selector(s, to),
                    options(to),
                    cx,
                    |this, x, cx| {
                        if let Some(Form::Rule { to, .. }) = &mut this.form {
                            *to = x;
                        }
                        cx.notify();
                    },
                );
                let side = |label, pick| {
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(small(label, c))
                        .child(pick)
                };
                card(460., tr("Add rule").into())
                    .child(
                        div()
                            .flex()
                            .gap_3()
                            .child(side(tr("From"), from_pick))
                            .child(side(tr("To"), to_pick)),
                    )
                    .child(field(tr("Ports"), &self.text, c))
                    .child(self.buttons(done(tr("Allow")), cx))
            }
            Form::Backup => card(440., tr("Make a backup").into())
                .child(small(tr("Choose a passphrase. The backup is encrypted with it and restoring needs it. Keep both safe: together they let anyone pose as this server."), c))
                .child(field(tr("Passphrase"), &self.pass, c))
                .child(field(tr("Repeat passphrase"), &self.again, c))
                .children(wrong)
                .child(self.buttons(done(tr("Save")), cx)),
            Form::Restore(file) => {
                let name = file.as_ref().and_then(|f| f.file_name());
                let name = name.map(|n| n.to_string_lossy().to_string());
                card(460., tr("Restore from a backup").into())
                    .child(small(tr("Replaces this device's server data with the backup's. The data it has now is kept in server.bak beside it. Stop the old server first: two servers with the same keys confuse the devices."), c))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(small(tr("Backup file"), c))
                            .child(div().flex_1().min_w_0().truncate().children(name))
                            .child(
                                Button::new("backup-file")
                                    .outline()
                                    .label(tr("Choose…"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.choose_files(false, cx, |this, files, cx| {
                                            if let Some(Form::Restore(f)) = &mut this.form {
                                                *f = files.into_iter().next();
                                            }
                                            cx.notify();
                                        });
                                    })),
                            ),
                    )
                    .child(field(tr("Passphrase"), &self.pass, c))
                    .child(self.buttons(done(tr("Restore")), cx))
            }
            Form::Sure(d) => card(440., d.title.into())
                .child(div().text_sm().child(d.text.clone()))
                .child(self.buttons(done(tr("Continue")), cx)),
            Form::Log(entries) => {
                let rows: Vec<_> = (entries.iter().rev())
                    .map(|e| {
                        let (what, whom) = server::event(e);
                        row(c)
                            .map(|d| match whom.is_empty() {
                                true => d.child(div().flex_1().child(what)),
                                false => d.child(two_lines(what, whom, c)),
                            })
                            .child(div().text_xs().text_color(c.dim).child(server::ago(e.t)))
                            .into_any_element()
                    })
                    .collect();
                card(520., tr("Change log").into())
                    .map(|d| match rows.is_empty() {
                        true => d.child(small(tr("Nothing has been changed yet."), c)),
                        false => d.child(
                            div()
                                .id("log-list")
                                .max_h(px(380.))
                                .overflow_y_scroll()
                                .child(table([], rows, c)),
                        ),
                    })
                    .child(self.closing(cx))
            }
            Form::Programs(list) => {
                let rows = (list.iter())
                    .map(|p| self.program_row(p, c, cx))
                    .collect::<Vec<_>>();
                card(560., tr("Programs for installers").into())
                    .child(table([], rows, c))
                    .when(self.busy, |d| d.child(small(tr("Fetching…"), c)))
                    .child(self.closing(cx))
            }
        };
        Some(card.into_any_element())
    }

    fn closing(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div().flex().justify_end().child(
            Button::new("close-form")
                .outline()
                .label(tr("Close"))
                .on_click(cx.listener(|this, _, _, cx| this.close_over(cx))),
        )
    }

    fn program_row(&self, p: &ClientFiles, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let state = match (p.missing.is_empty(), p.fetchable) {
            (true, _) => tr("Ready").to_string(),
            (false, true) => tr("Fetched from GitHub when needed").into(),
            (false, false) => trf("Missing: {files}", &[("files", &p.missing.join(", "))]),
        };
        let button = |what: &str, label, id: &String| {
            Button::new(SharedString::from(format!("{what}-{id}")))
                .outline()
                .small()
                .label(label)
                .disabled(self.busy)
        };
        let (fetch, add) = (p.id.clone(), p.id.clone());
        row(c)
            .child(two_lines(p.label.clone(), state, c))
            .when(!p.missing.is_empty() && p.fetchable, |d| {
                d.child(
                    button("fetch", tr("Fetch now"), &p.id).on_click(cx.listener(
                        move |this, _, _, cx| {
                            let (at, id) = (this.at(), fetch.clone());
                            this.programs(move || at.fetch(&id), at, cx);
                        },
                    )),
                )
            })
            .child(
                button("supply", tr("Add files…"), &p.id)
                    .on_click(cx.listener(move |this, _, _, cx| this.supply(add.clone(), cx))),
            )
            .into_any_element()
    }
}

/// What can be done with a device
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Act {
    Tags,
    Approve,
    StopRoutes,
    Renew { never: bool },
    Admin(bool),
    Helper(bool),
}

type Fill = Box<dyn Fn(gpui_component::menu::PopupMenu) -> gpui_component::menu::PopupMenu>;

/// A button with the choices it opens
struct Picker(Button, Fill);

impl Picker {
    fn w_full(self) -> Self {
        Picker(self.0.w_full(), self.1)
    }

    fn accessibility_label(self, label: &'static str) -> Self {
        Picker(self.0.accessibility_label(label), self.1)
    }
}

impl IntoElement for Picker {
    type Element = AnyElement;

    fn into_element(self) -> AnyElement {
        let fill = self.1;
        self.0
            .dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |menu, _, _| fill(menu))
            .into_any_element()
    }
}

/// Above a part of a page
fn heading(text: &'static str) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .text_lg()
        .child(div().font_weight(FontWeight::SEMIBOLD).child(text))
}

/// The name of a device and what it is and does, with what wants attention
pub(super) fn who(s: &ServerStatus, n: &ServerNode, me: bool, c: Colors) -> impl IntoElement {
    let host = s.own == Some(n.id) && !me;
    let kind = server::about(s, n);
    let kind = if host {
        format!("{kind} · {}", tr("Runs the server"))
    } else {
        kind
    };
    let kept = (s.admins.contains(&n.id)).then(|| server::kept_from(s, n));
    let kept = kept.flatten().map(|host| {
        trf(
            "Allowed to manage, but none of its groups lets it connect to {host}.",
            &[("host", &host)],
        )
    });
    div()
        .flex_1()
        .min_w_0()
        .child(div().truncate().child(device(s, n)))
        .child(div().text_xs().text_color(c.dim).child(kind))
        .children(
            (server::offers(n).into_iter().chain(kept))
                .map(|t| div().text_xs().text_color(c.amber).child(t)),
        )
}

/// Whether it is connected, and how long its key lasts
pub(super) fn state(n: &ServerNode, seen: String, dot: AnyElement, c: Colors) -> gpui::Div {
    cell(super::STATUS)
        .text_color(c.dim)
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(dot)
                .child(div().min_w_0().truncate().child(seen)),
        )
        .children(server::key_state(n).map(|t| {
            div()
                .text_xs()
                .when(n.expired, |d| d.text_color(c.red))
                .child(t)
        }))
}
