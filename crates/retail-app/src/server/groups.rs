//! Groups of devices on the server page: their table, the editor of one, and
//! the choice of groups in the forms for invites, phones and devices.

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    Styled, Window, div, prelude::FluentBuilder, px,
};
use gpui_component::button::{Button, ButtonVariants, Toggle, ToggleVariants};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::Input;
use gpui_component::scroll::ScrollableElement;
use gpui_component::switch::Switch;
use gpui_component::{Disableable, Icon, IconName, Sizable};
use retail_client::groups::{self, Value, Whose};
use retail_client::i18n::{tr, trf};
use retail_client::server::{Detail, invite_title};
use retail_client::words;
use retail_proto::api::ServerStatus;
use retail_proto::group::{self, Group, MINE, Reach};

use super::{
    Editing, MENU, Part, Said, Server, Step, cell, explained, item, notice, row, said, table, title,
};
use crate::view::{Colors, prose};

/// Widths of the columns beside the group's name and what it reaches
const FILES: f32 = 52.;
const SSH: f32 = 36.;
const EXIT: f32 = 72.;
const COUNT: f32 = 48.;
/// Characters of a group to choose: that many of the widest fit in a form
const NAME: usize = 28;
/// For what a permission is called
const PERMISSION: f32 = 176.;

/// What the form for its groups calls a device or an invite, unless it is gone
fn called(whose: Whose, s: &ServerStatus) -> Option<String> {
    match whose {
        Whose::Node(id) => (s.nodes.iter().find(|n| n.id == id)).map(|n| groups::device(s, n)),
        Whose::Invite(id) => (s.invites.iter().find(|i| i.id == id)).map(invite_title),
    }
}

/// A server from before groups lets every device do everything, and is shown
/// to. It has no guests: whoever joined as one could do everything as well.
pub fn fill_in(s: &mut ServerStatus) {
    if !s.groups.is_empty() {
        return;
    }
    s.groups = groups::all(s);
    for n in &mut s.nodes {
        n.groups = vec![MINE];
    }
    for i in &mut s.invites {
        i.groups = vec![MINE];
    }
}

/// A column that may list a lot: the first, and how many more there are
fn first_of(names: &[String], none: &'static str, c: Colors) -> gpui::Div {
    let Some(first) = names.first() else {
        return div().text_sm().text_color(c.dim).child(none);
    };
    let more = names.len() - 1;
    div()
        .min_w_0()
        .flex()
        .text_sm()
        .child(div().min_w_0().truncate().child(first.clone()))
        .when(more > 0, |d| {
            d.child(div().flex_none().child(words::and_more("", more)))
        })
}

/// The groups `ids` as a column of a table
pub fn names_cell(s: &ServerStatus, ids: &[i64], c: Colors) -> gpui::Div {
    first_of(&groups::list(&s.groups, ids), tr("No group"), c)
}

/// What a group allows and who is in it, once its row is opened
fn facts(s: &ServerStatus, g: &Group) -> Vec<Detail> {
    let fact = |label, value| Detail {
        label,
        value,
        warns: false,
    };
    let mut facts = Vec::new();
    if g.id != MINE {
        let allowed = groups::permissions(s, None, &[g.id]).into_iter();
        facts.extend(allowed.map(|p| fact(p.label, p.what)));
    }
    let members = groups::members(s, g.id).map(|n| groups::device(s, n));
    facts.push(fact(tr("Devices"), Value::List(members.collect())));
    facts
}

/// Said with a code: the groups of whoever joins with it
pub fn joined_as(s: &ServerStatus, ids: &[i64], phone: bool) -> Option<String> {
    let names = groups::names(&s.groups, ids);
    let label = if phone {
        tr("Groups")
    } else {
        tr("Devices that join go in")
    };
    (!names.is_empty()).then(|| format!("{label}: {names}"))
}

/// Why the group `id` cannot be called `name`, if it cannot
fn name_problem(all: &[Group], id: i64, name: &str) -> Option<&'static str> {
    // As the names are shown: none may pass for "My devices" in any language
    let taken = |g: &Group| g.id != id && groups::name(g).to_lowercase() == name.to_lowercase();
    if all.iter().any(taken) {
        return Some(tr("There is a group with this name already."));
    }
    (group::check_name(name).is_err())
        .then(|| tr("Choose another name: up to 40 characters, no commas, not only digits."))
}

fn heading(text: String) -> gpui::Div {
    div()
        .text_lg()
        .font_weight(FontWeight::SEMIBOLD)
        .child(prose(text))
}

fn small(text: &'static str, c: Colors) -> gpui::Div {
    prose(text).text_sm().text_color(c.dim)
}

impl Server {
    /// What went away while a form was open is no longer ticked in it. A form
    /// for what is gone itself closes.
    pub(super) fn forget_gone(&mut self, cx: &mut Context<Self>) {
        let Some(Ok(s)) = &self.status else { return };
        let there = |id: &i64| s.groups.iter().any(|g| g.id == *id);
        let invite = |id: i64| s.invites.iter().any(|i| i.id == id);
        let gone = (self.regrouping.as_ref()).is_some_and(|(whose, _)| whose.groups(s).is_none())
            || (self.editing.as_ref()).is_some_and(|e| e.group.id != 0 && !there(&e.group.id))
            || (self.clearing.as_ref()).is_some_and(|d| !invite(d.invite.id));
        if gone {
            self.clear_over();
            let said = tr("It was deleted in the meantime.");
            return cx.emit(Said(said.into(), false));
        }
        self.chosen.retain(there);
        if let Some(Editing { group, .. }) = &mut self.editing {
            group.reach.groups.retain(there);
            (group.reach.nodes).retain(|id| s.nodes.iter().any(|n| n.id == *id));
        }
    }

    pub(super) fn open_regroup(&mut self, whose: Whose, cx: &mut Context<Self>) {
        self.close_over(cx);
        if let Some(Ok(s)) = &self.status
            && let Some(ids) = whose.groups(s)
        {
            self.listed = false;
            self.chosen = ids.to_vec();
            self.regrouping = Some((whose, ids.to_vec()));
        }
    }

    /// A device may be in no group, an invite needs one
    fn regroup_ready(&self) -> bool {
        match self.regrouping {
            Some((Whose::Node(_), _)) => true,
            Some((Whose::Invite(_), _)) => !self.chosen.is_empty(),
            None => false,
        }
    }

    fn regroup(&mut self, cx: &mut Context<Self>) {
        if self.regroup_ready()
            && let Some((whose, opened)) = self.regrouping.clone()
        {
            let mine = self.chosen.clone();
            let at = self.at();
            self.save(move || groups::save_choice(at, whose, &opened, &mine), cx);
        }
    }

    fn open_group(&mut self, g: Group, window: &mut Window, cx: &mut Context<Self>) {
        self.close_over(cx);
        self.group_name.update(cx, |n, cx| {
            n.set_value(g.name.clone(), window, cx);
            if !g.built_in() {
                n.focus(window, cx);
            }
        });
        self.editing = Some(Editing {
            opened: g.clone(),
            group: g,
        });
    }

    /// The group in the editor with the name typed there, and what is wrong
    /// with that name
    fn edited(&self, cx: &Context<Self>) -> Option<(Group, Option<&'static str>)> {
        let mut g = self.editing.as_ref()?.group.clone();
        let Some(Ok(s)) = &self.status else {
            return None;
        };
        if g.built_in() {
            return Some((g, None));
        }
        g.name = self.group_name.read(cx).value().trim().to_string();
        let problem = name_problem(&s.groups, g.id, &g.name);
        Some((g, problem))
    }

    pub(super) fn save_group(&mut self, cx: &mut Context<Self>) {
        if let Some((mine, None)) = self.edited(cx)
            && let Some(Editing { opened, .. }) = &self.editing
        {
            let (at, opened) = (self.at(), opened.clone());
            self.save(move || groups::save(at, &opened, &mine), cx);
        }
    }

    /// Has `work` save what the open form says. It stays open if that is
    /// refused.
    fn save(
        &mut self,
        work: impl FnOnce() -> Result<ServerStatus, String> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        self.ask_with(work, cx, |this, s, cx| {
            this.status = Some(Ok(s));
            this.close_over(cx);
            this.settle(cx);
        });
    }

    fn delete_group(&mut self, id: i64, cx: &mut Context<Self>) {
        let needed = match &self.status {
            Some(Ok(s)) => groups::needed_by(s, id),
            _ => None,
        };
        match needed {
            Some(text) => cx.emit(Said(text, false)),
            None => self.step(Step::DeleteGroup(id), cx),
        }
    }

    // --- Drawing ---

    pub(super) fn groups(&self, s: &ServerStatus, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let rows = (s.groups.iter())
            .map(|g| self.group_row(s, g, c, cx))
            .collect();
        let names = [
            (tr("Name"), None),
            (tr("Connects to"), None),
            (tr("Files"), Some(FILES)),
            ("SSH", Some(SSH)),
            (tr("Exit nodes"), Some(EXIT)),
            (tr("Devices"), Some(COUNT)),
            ("", Some(MENU)),
        ];
        let about =
            tr("A device can be in several groups and may do everything any of them allows.");
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                title(tr("Groups"), None, c).child(
                    Button::new("new-group")
                        .debug_selector(|| "new-group".into())
                        .primary()
                        .icon(IconName::Plus)
                        .label(tr("New group"))
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_group(Group::default(), window, cx)
                        })),
                ),
            )
            .children(groups::rules_note(s).map(|t| notice(t.into(), c.amber)))
            .child(small(about, c))
            .child(table(names, rows, c))
            .into_any_element()
    }

    fn group_row(
        &self,
        s: &ServerStatus,
        g: &Group,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = g.id;
        let name = groups::name(g);
        if self.is_armed(Step::DeleteGroup(id)) {
            let lost = tr("Devices in it lose what it allows.");
            return row(c)
                .child(explained(name, lost.into(), c))
                .child(
                    self.danger("again", "", Step::DeleteGroup(id), cx)
                        .debug_selector(move || format!("again-{id}"))
                        .small(),
                )
                .into_any_element();
        }
        let mark = |width, on: bool| {
            cell(width).child(if on {
                Icon::new(IconName::Check)
                    .small()
                    .text_color(c.accent)
                    .into_any_element()
            } else {
                div().text_color(c.dim).child("—").into_any_element()
            })
        };
        let menu = (id != MINE).then(|| {
            let (this, g) = (cx.entity(), g.clone());
            self.more(format!("group-{id}"), name.clone(), move |menu| {
                let edited = g.clone();
                let menu = menu.item(item(&this, tr("Edit group"), move |s, window, cx| {
                    s.open_group(edited.clone(), window, cx)
                }));
                if g.built_in() {
                    return menu;
                }
                menu.separator()
                    .item(item(&this, tr("Delete group"), move |s, _, cx| {
                        s.delete_group(id, cx)
                    }))
            })
        });
        let key = (Part::Groups, id);
        let cells = div()
            .map(|d| {
                if id == MINE {
                    let always = tr("Every permission, always. This group can't be changed.");
                    let always = prose(always).text_xs().text_color(c.dim);
                    return d.child(self.folded(key, name, Some(always), c, cx));
                }
                d.child(self.folded(key, name, None, c, cx))
                    .child(first_of(&groups::targets(s, g), tr("None"), c).flex_1())
            })
            .child(mark(FILES, g.files))
            .child(mark(SSH, g.ssh))
            .child(mark(EXIT, g.exit_node))
            .child(cell(COUNT).child(groups::members(s, id).count().to_string()));
        let menu = cell(MENU).children(menu);
        self.folding(key, cells, menu, || facts(s, g), c, cx)
    }

    /// The groups to choose from, those chosen in blue
    fn toggles(&self, s: &ServerStatus, c: Colors, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_wrap()
            .gap_2()
            // A click leaves the keyboard with the name, where Enter goes on
            .capture_any_mouse_down(|_, window, _| window.prevent_default())
            .children(s.groups.iter().map(|g| {
                let (id, on) = (g.id, self.chosen.contains(&g.id));
                div()
                    .debug_selector(move || format!("choose-{id}"))
                    .max_w_full()
                    .child(
                        Toggle::new(SharedString::from(format!("choose-{id}")))
                            .outline()
                            // It would not get shorter by itself
                            .label(words::cut(&groups::name(g), NAME))
                            .checked(on)
                            .when(on, |t| {
                                t.bg(c.accent.opacity(0.18))
                                    .border_color(c.accent)
                                    .text_color(c.accent)
                            })
                            .on_click(cx.listener(move |this, _: &bool, _, cx| {
                                groups::toggle(&mut this.chosen, id);
                                cx.notify();
                            })),
                    )
            }))
    }

    /// The choice of groups for new devices, and what to mind about it
    pub(super) fn choice(
        &self,
        s: &ServerStatus,
        label: &'static str,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let note = groups::note(&s.groups, &self.chosen);
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(small(label, c))
            .child(self.toggles(s, c, cx))
            .when(self.chosen.is_empty(), |d| {
                d.child(small(tr("Choose at least one group."), c))
            })
            .children(note.map(|n| notice(n.text, if n.warning { c.amber } else { c.gray })))
    }

    /// The form for the groups of a device or an invite
    pub(super) fn regroup_form(
        &self,
        s: &ServerStatus,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (whose, had) = self.regrouping.as_ref()?;
        let name = called(*whose, s)?;
        let about =
            tr("A device can be in several groups and may do everything any of them allows.");
        let form =
            div()
                .w(px(560.))
                .flex()
                .flex_col()
                .gap_4()
                .child(heading(trf("Groups of '{name}'", &[("name", &name)])))
                .map(|d| match *whose {
                    Whose::Node(id) => {
                        let note = groups::note(&s.groups, &self.chosen)
                            .filter(|n| n.warning && !had.contains(&MINE));
                        let way_back = groups::way_back(s, id, &self.chosen);
                        d.child(small(about, c))
                            .child(self.toggles(s, c, cx))
                            .children(note.map(|n| notice(n.text, c.amber)))
                            .children(way_back.map(|text| {
                                notice(text, c.amber).debug_selector(|| "way-back".into())
                            }))
                            .child(self.allowed(s, id, c, cx))
                    }
                    Whose::Invite(_) => d
                        .child(self.choice(s, tr("Devices that join go in"), c, cx))
                        .child(small(
                            tr("Devices that joined with it before keep their groups."),
                            c,
                        )),
                })
                .child(
                    self.buttons(
                        Button::new("regroup")
                            .debug_selector(|| "regroup".into())
                            .primary()
                            .label(tr("Save"))
                            .disabled(self.busy || !self.regroup_ready())
                            .on_click(cx.listener(|this, _, _, cx| this.regroup(cx))),
                        cx,
                    ),
                );
        Some(form.into_any_element())
    }

    /// What the device `of` may do in the groups chosen, and which of them
    /// allows it
    fn allowed(&self, s: &ServerStatus, of: i64, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        if self.chosen.is_empty() {
            let none = tr("In no group, a device can only answer others.");
            return notice(none.into(), c.gray).into_any_element();
        }
        let list = div().flex().flex_col().gap_2().child(
            div().flex().ml(px(-8.)).child(
                Button::new("listed")
                    .debug_selector(|| "listed".into())
                    .ghost()
                    .small()
                    .icon(if self.listed {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .label(tr("Permissions"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.listed = !this.listed;
                        cx.notify();
                    })),
            ),
        );
        if !self.listed {
            return list.into_any_element();
        }
        let permissions = groups::permissions(s, Some(of), &self.chosen);
        let rows = permissions.into_iter().map(|p| {
            let value = div().flex_1().min_w_0();
            row(c)
                .items_start()
                .child(cell(PERMISSION).text_color(c.dim).child(prose(p.label)))
                .child({
                    let from = (p.what != Value::List(vec![]))
                        .then(|| trf("from {groups}", &[("groups", &p.from)]));
                    value
                        .child(said(p.what, c))
                        .children(from.map(|t| prose(t).mt_1().text_xs().text_color(c.dim)))
                })
                .into_any_element()
        });
        list.child(table([], rows.collect(), c))
            .children(groups::rules_note(s).map(|t| small(t, c)))
            .into_any_element()
    }

    /// The editor of a group
    pub(super) fn group_form(
        &self,
        s: &ServerStatus,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (g, problem) = self.edited(cx)?;
        let heading_text = match g.id {
            0 => tr("New group").to_string(),
            _ if g.built_in() => format!("{} · {}", tr("Edit group"), groups::name(&g)),
            _ => tr("Edit group").to_string(),
        };
        let form = div()
            .w(px(560.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(heading(heading_text))
            .when(!g.built_in(), |d| {
                // Nothing is wrong with a name yet to be typed
                let problem = problem.filter(|_| !g.name.is_empty());
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(small(tr("Name"), c))
                        .child(Input::new(&self.group_name))
                        .children(problem.map(|t| prose(t).text_sm().text_color(c.amber))),
                )
            })
            .child(self.reach(s, &g.reach, c, cx))
            .child(self.permission(
                "may-files",
                (
                    tr("May send files"),
                    tr("Whoever gets a file still decides whether to accept it."),
                ),
                (g.files, |g| &mut g.files),
                c,
                cx,
            ))
            .child(self.permission(
                "may-ssh",
                (
                    tr("Open terminals (SSH)"),
                    tr("The receiving device still decides."),
                ),
                (g.ssh, |g| &mut g.ssh),
                c,
                cx,
            ))
            .child(self.permission(
                "may-exit",
                (
                    tr("May use exit nodes"),
                    tr("Uses the internet through those of the devices above that are exit nodes."),
                ),
                (g.exit_node, |g| &mut g.exit_node),
                c,
                cx,
            ))
            .children(groups::rules_note(s).map(|t| small(t, c)))
            .child(
                self.buttons(
                    Button::new("save-group")
                        .debug_selector(|| "save-group".into())
                        .primary()
                        .label(tr("Save"))
                        .disabled(self.busy || problem.is_some())
                        .on_click(cx.listener(|this, _, _, cx| this.save_group(cx))),
                    cx,
                ),
            );
        Some(form.into_any_element())
    }

    /// The devices a group reaches: all, or those of the groups and the
    /// devices ticked
    fn reach(
        &self,
        s: &ServerStatus,
        reach: &Reach,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tick = |id: String, name: String, on: bool, turn: Box<dyn Fn(&mut Reach)>| {
            let selector = id.clone();
            div().debug_selector(move || selector.clone()).child(
                Checkbox::new(SharedString::from(id))
                    .label(name)
                    .checked(on)
                    .on_change(cx.listener(move |this, _: &bool, _, cx| {
                        if let Some(e) = &mut this.editing {
                            turn(&mut e.group.reach);
                        }
                        cx.notify();
                    })),
            )
        };
        let part = |name: &'static str| {
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_2()
                .child(div().text_xs().text_color(c.dim).child(name))
        };
        let groups = s.groups.iter().map(|g| {
            let id = g.id;
            tick(
                format!("reach-group-{id}"),
                groups::name(g),
                reach.groups.contains(&id),
                Box::new(move |r| groups::toggle(&mut r.groups, id)),
            )
        });
        let nodes = s.nodes.iter().map(|n| {
            let id = n.id;
            tick(
                format!("reach-node-{id}"),
                groups::device(s, n),
                reach.nodes.contains(&id),
                Box::new(move |r| groups::toggle(&mut r.nodes, id)),
            )
        });
        let listed = (!reach.all).then(|| {
            let list = div()
                // The form just fits the usual window, unless access rules are
                // on: then there is more to say, and it scrolls
                .max_h(px(104.))
                .flex()
                .gap_4()
                .px_4()
                .py_3()
                .child(part(tr("Devices of these groups")).children(groups))
                .child(part(tr("These devices")).children(nodes));
            div()
                .border_t_1()
                .border_color(c.border)
                .child(list.overflow_y_scrollbar())
        });
        let all = tick(
            "reach-all".into(),
            tr("Every device, later ones too").into(),
            reach.all,
            Box::new(|r| r.all = !r.all),
        );
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(small(tr("Connects to"), c))
            .child(
                div()
                    .rounded(px(12.))
                    .bg(c.surface)
                    .border_1()
                    .border_color(c.border)
                    .child(all.px_4().py_3())
                    .children(listed),
            )
            .children(groups::networks_note(s, reach).map(|text| {
                notice(text, c.amber)
                    .mt_1()
                    .debug_selector(|| "networks".into())
            }))
    }

    /// Something a group may allow with the devices it reaches
    fn permission(
        &self,
        id: &'static str,
        (name, about): (&'static str, &'static str),
        (on, of): (bool, fn(&mut Group) -> &mut bool),
        c: Colors,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .gap_3()
            .child(div().flex_1().min_w_0().child(name).child(small(about, c)))
            .child(
                div().debug_selector(move || id.into()).child(
                    Switch::new(id)
                        .checked(on)
                        .accessibility_label(name)
                        .on_change(cx.listener(move |this, on: &bool, _, cx| {
                            if let Some(e) = &mut this.editing {
                                *of(&mut e.group) = *on;
                            }
                            cx.notify();
                        })),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_group_goes_by_a_name_of_its_own() {
        let mut all = Group::defaults();
        all.push(Group {
            id: 10,
            name: "Games".into(),
            ..Default::default()
        });
        let ok = |id, name| name_problem(&all, id, name).is_none();
        assert!(ok(0, "Family") && ok(10, "games"));
        for taken in ["games", "my devices", "Guests"] {
            assert!(!ok(0, taken), "{taken}");
        }
        assert!(!ok(0, "") && !ok(0, "a,b"));
    }

    #[test]
    fn a_server_without_groups_shows_what_it_allows() {
        let mut s = ServerStatus {
            nodes: serde_json::from_value(serde_json::json!([{
                "id": 7, "hostname": "mac", "os": "macos", "ip": "100.64.0.1", "online": true,
                "exit_node": false,
            }]))
            .unwrap(),
            ..Default::default()
        };
        fill_in(&mut s);
        assert_eq!(s.nodes[0].groups, [MINE]);
        assert!(s.groups.iter().all(|g| g.id == MINE) && s.groups.len() == 1);
        // One with groups is left as it is
        s.nodes[0].groups.clear();
        fill_in(&mut s);
        assert!(s.nodes[0].groups.is_empty());
    }
}
