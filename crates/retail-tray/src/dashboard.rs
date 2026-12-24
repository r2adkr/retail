//! Hosting a network on this device. Opening the window does not start the
//! server.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use retail_client::groups::{self, Note};
use retail_client::server;
use retail_client::words::Tone;
use retail_proto::api::{ServerInvite, ServerStatus};
use retail_proto::group::Group;
use tiny_skia::{Color, Pixmap, Rect};

use crate::draw::{Canvas, Theme, contains, shade, with_alpha};
use crate::i18n::{tr, trf};
use crate::input::TextInput;
use crate::page::{HEADER_H, ListWheel, Page, Turn};
use crate::text::{Fonts, Weight};

pub const WIDTH: f32 = 460.0;
const PAD: f32 = 24.0;
const BUTTON_H: f32 = 34.0;
const ROW_H: f32 = 44.0;
const QR_SIZE: f32 = 150.0;
/// Devices shown at once; more scroll
const MAX_ROWS: usize = 6;
/// Invites shown at once; more scroll
const MAX_INVITES: usize = 4;
const FIELD_H: f32 = 36.0;
const CHIP_H: f32 = 30.0;
/// From a chip's left edge to its name, past the box to tick
const CHIP_NAME: f32 = 32.0;
const MENU_ITEM_H: f32 = 34.0;
#[derive(Clone, Debug, PartialEq)]
pub enum DashAction {
    Start,
    Stop,
    Remove(i64),
    OpenWeb,
    /// Turns the internet tunnel on or off
    Tunnel(bool),
    /// Opens the form for a new invite
    NewInvite,
    /// In the form: several devices (named) or one
    DraftMulti(bool),
    /// In the form: expiry in hours, `None` for never
    DraftTtl(Option<u64>),
    /// In the form: a group chosen, or no longer
    DraftGroup(i64),
    FocusName,
    CreateInvite,
    CancelDraft,
    /// Opens or closes the ⋯ menu of an invite
    InviteMenu(i64),
    ShowCode(i64),
    CopyCode(i64),
    NewCode(i64),
    /// First click arms, second expires
    Revoke(i64),
    /// Saves the installer of a named invite for one system
    Download(i64, &'static str),
    CopyShown,
    CloseShown,
    /// Shows the saved installer in the file manager
    Reveal,
}

/// A code on screen with its QR code
#[derive(Clone)]
pub struct Shown {
    pub title: String,
    pub code: String,
    /// One-time invites expire; named ones say so in the list
    pub expires_at: Option<i64>,
}

/// The new-invite form
pub struct Draft {
    pub multi: bool,
    pub ttl: Option<u64>,
    /// Groups the devices that join go in
    pub groups: Vec<i64>,
    pub name: TextInput,
    pub focused: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Style {
    Primary,
    Secondary,
    Danger,
    /// Like Secondary, with red words: a step that cannot be taken back
    DangerOutline,
}

/// The lists that scroll
#[derive(PartialEq)]
enum List {
    Nodes,
    Invites,
}

pub struct Dashboard {
    pub dark: bool,
    pub cursor: Option<(f32, f32)>,
    /// Latest server status (`None` until the first answer)
    pub status: Option<Result<ServerStatus, String>>,
    /// Host of the server this device is connected to, if it is not the one
    /// hosted here.
    pub other_network: Option<String>,
    /// The code on screen
    pub shown: Option<Shown>,
    pub draft: Option<Draft>,
    /// The invite whose ⋯ menu is open
    pub invite_menu: Option<i64>,
    pub confirm_revoke: Option<(i64, Instant)>,
    pub invite_scroll: usize,
    invites_area: Option<Rect>,
    /// About the invites (an installer saved, a code copied): (text, is_error)
    pub invite_note: Option<(String, bool)>,
    /// The installer saved last, for "Show in folder"
    pub saved: Option<PathBuf>,
    /// Title of the invite being made, and whether it is one-time
    pub creating: Option<(String, bool)>,
    pub busy: Option<Instant>,
    /// What went wrong, and whether only in looking at the server: that goes
    /// away by itself once it is seen again
    pub message: Option<(String, bool)>,
    pub confirm_stop: Option<Instant>,
    pub confirm_remove: Option<(i64, Instant)>,
    /// The first device shown, when there are more than fit
    pub node_scroll: usize,
    /// Where the device list was drawn, for the mouse wheel
    nodes_area: Option<Rect>,
    pub page: Page,
    wheel: ListWheel,
    height: f32,
    /// The form or a code was just opened above the invites: the page scrolls
    /// to it
    pub bring_into_view: bool,
    /// Where the invites start, once drawn
    invites_top: Option<f32>,
    regions: Vec<(Rect, DashAction)>,
}

impl Dashboard {
    pub fn new(dark: bool) -> Self {
        Dashboard {
            dark,
            cursor: None,
            status: None,
            other_network: None,
            shown: None,
            draft: None,
            invite_menu: None,
            confirm_revoke: None,
            invite_scroll: 0,
            invites_area: None,
            invite_note: None,
            saved: None,
            creating: None,
            node_scroll: 0,
            nodes_area: None,
            busy: None,
            message: None,
            confirm_stop: None,
            confirm_remove: None,
            page: Page::new(),
            wheel: ListWheel::default(),
            height: 420.0,
            bring_into_view: false,
            invites_top: None,
            regions: Vec::new(),
        }
    }

    pub fn view_height(&self) -> f32 {
        self.page.view_height(self.height)
    }

    pub fn is_busy(&self) -> bool {
        self.busy
            .is_some_and(|t| t.elapsed() < Duration::from_secs(30))
    }

    /// How a command went
    pub fn done(&mut self, result: Result<ServerStatus, String>) {
        self.busy = None;
        match result {
            Ok(s) => {
                self.message = None;
                self.on_status(s);
            }
            // Keeps the last status
            Err(e) => self.message = Some((e, false)),
        }
    }

    /// What was seen meanwhile, which may be from before a command
    pub fn looked(&mut self, result: Result<ServerStatus, String>) {
        match result {
            Ok(s) => {
                self.message.take_if(|(_, looking)| *looking);
                self.on_status(s);
            }
            Err(e) if matches!(self.status, Some(Ok(_))) => {
                // Not in place of why a command failed
                if !matches!(self.message, Some((_, false))) {
                    self.message = Some((e, true));
                }
            }
            Err(e) => self.status = Some(Err(e)),
        }
    }

    fn on_status(&mut self, s: ServerStatus) {
        if !s.running {
            self.shown = None;
            self.draft = None;
        }
        self.status = Some(Ok(s));
        // One chosen may be gone by now
        let all = self.groups();
        if let Some(draft) = self.draft.as_mut() {
            draft.groups.retain(|id| all.iter().any(|g| g.id == *id));
        }
    }

    pub fn stop_armed(&self) -> bool {
        self.confirm_stop
            .is_some_and(|t| t.elapsed() < Duration::from_secs(4))
    }

    pub fn remove_armed(&self, id: i64) -> bool {
        self.confirm_remove
            .is_some_and(|(i, t)| i == id && t.elapsed() < Duration::from_secs(4))
    }

    pub fn revoke_armed(&self, id: i64) -> bool {
        self.confirm_revoke
            .is_some_and(|(i, t)| i == id && t.elapsed() < Duration::from_secs(4))
    }

    pub fn action_at(&self, x: f32, y: f32) -> Option<DashAction> {
        // Last drawn is on top (an open menu)
        self.regions
            .iter()
            .rev()
            .find(|(r, _)| contains(r, x, y))
            .map(|(_, a)| a.clone())
    }

    pub fn invite_name(&self, id: i64) -> Option<String> {
        let Some(Ok(s)) = &self.status else {
            return None;
        };
        s.invites.iter().find(|i| i.id == id)?.name.clone()
    }

    fn invites(&self) -> Vec<ServerInvite> {
        match &self.status {
            Some(Ok(s)) => server::invites(s),
            _ => Vec::new(),
        }
    }

    /// The groups to choose from
    pub fn groups(&self) -> Vec<Group> {
        match &self.status {
            Some(Ok(s)) => groups::all(s),
            _ => Vec::new(),
        }
    }

    /// The groups `ids` for the end of a row, if the server has groups
    fn in_groups(&self, ids: &[i64]) -> String {
        match &self.status {
            Some(Ok(s)) if !s.groups.is_empty() => {
                let names = groups::names(&s.groups, ids);
                let none = names.is_empty();
                format!(" · {}", if none { tr("No group") } else { &names })
            }
            _ => String::new(),
        }
    }

    /// Whether the form can be sent: a group is chosen, and a named invite
    /// has its name
    pub fn draft_ready(&self) -> bool {
        let Some(d) = &self.draft else { return false };
        let named = !d.multi || !d.name.trimmed().is_empty();
        named && !d.groups.is_empty() && !self.is_busy()
    }

    fn hovered(&self, r: &Rect) -> bool {
        self.cursor.is_some_and(|(x, y)| contains(r, x, y))
    }

    /// Draws the page scrolled into `pix` (the window's content). Returns true
    /// if its height changed, in which case it must be drawn again
    pub fn render_view(&mut self, fonts: &Fonts, pix: &mut Pixmap, scale: f32) -> bool {
        let height = self.height;
        let Some(mut page) = self.page.whole(pix, height, scale) else {
            return self.render(fonts, pix, scale);
        };
        let changed = self.render(fonts, &mut page, scale);
        let mut c = Canvas { pix, fonts, scale };
        (self.page).show(&page, height, &mut c, &Theme::new(self.dark));
        changed
    }

    fn render(&mut self, fonts: &Fonts, pix: &mut Pixmap, scale: f32) -> bool {
        let t = Theme::new(self.dark);
        let mut c = Canvas { pix, fonts, scale };
        self.regions.clear();
        self.nodes_area = None;
        self.invites_area = None;
        self.invites_top = None;
        c.fill_rect(0.0, 0.0, WIDTH, self.height.max(2000.0), t.bg);
        let mut y = 44.0;
        let status = self.status.clone();
        let running = matches!(&status, Some(Ok(s)) if s.running);
        c.text(
            if running {
                tr("My network")
            } else {
                tr("Open a network")
            },
            PAD,
            y,
            20.0,
            Weight::Semibold,
            t.text,
            None,
        );
        y += 24.0;

        match status {
            None => {
                c.text(
                    tr("Checking…"),
                    PAD,
                    y + 20.0,
                    13.0,
                    Weight::Regular,
                    t.dim,
                    None,
                );
                y += 40.0;
            }
            Some(Err(e)) => {
                y = paragraph(&mut c, &e, PAD, y + 20.0, WIDTH - 2.0 * PAD, 13.0, t.red);
            }
            Some(Ok(s)) if !s.running => y = self.idle(&mut c, &t, &s, y),
            Some(Ok(s)) => y = self.running(&mut c, &t, &s, y),
        }
        if let Some((msg, _)) = self.message.clone() {
            y = paragraph(&mut c, &msg, PAD, y + 18.0, WIDTH - 2.0 * PAD, 12.5, t.red);
        }
        // An open invite menu may reach below the rest
        if let Some(bottom) = self.invite_popover(&mut c, &t) {
            y = y.max(bottom - 12.0);
        }
        let h = (y + 24.0).ceil();
        let changed = (h - self.height).abs() > 0.5;
        self.height = h;
        let px = match self.invites_top {
            Some(top) if self.bring_into_view => {
                self.bring_into_view = false;
                top - HEADER_H - self.page.scroll
            }
            _ => 0.0,
        };
        self.page.scroll_by(px, h, &mut self.cursor);
        changed
    }

    fn idle(&mut self, c: &mut Canvas, t: &Theme, s: &ServerStatus, y: f32) -> f32 {
        let w = WIDTH - 2.0 * PAD;
        let mut y = paragraph(
            c,
            tr(
                "Run the server for your own network on this device. Other devices join with an invite code or QR code; retail opens the ports on your router automatically where it can.",
            ),
            PAD,
            y + 22.0,
            w,
            13.0,
            t.dim,
        );
        if let Some(other) = &self.other_network {
            let note = trf(
                "This device is connected to {other}. Opening a server moves it to the new network; {other} stays in the server list in Settings.",
                &[("other", other)],
            );
            y = paragraph(c, &note, PAD, y + 26.0, w, 12.5, t.amber);
        }
        if let Some(e) = &s.last_error {
            y = paragraph(c, e, PAD, y + 14.0, w, 12.5, t.red);
        }
        let busy = self.is_busy();
        let label = if busy {
            tr("Opening…")
        } else {
            tr("Open server")
        };
        self.button(
            c,
            t,
            label,
            PAD,
            y + 18.0,
            150.0,
            Style::Primary,
            !busy,
            DashAction::Start,
        );
        self.button(
            c,
            t,
            tr("Manage on the web"),
            PAD + 158.0,
            y + 18.0,
            w - 158.0,
            Style::Secondary,
            !busy,
            DashAction::OpenWeb,
        );
        y + 18.0 + BUTTON_H
    }

    fn running(&mut self, c: &mut Canvas, t: &Theme, s: &ServerStatus, y: f32) -> f32 {
        let w = WIDTH - 2.0 * PAD;
        let (x, ix) = (PAD, PAD + 16.0);
        let color = |tone| match tone {
            Tone::Good => t.text,
            Tone::Fair => t.amber,
            Tone::Off => t.dim,
            Tone::Bad => t.red,
        };
        let mut rows = server::facts(s);
        // Last, with its switch on the right
        rows.push(server::tunnel(s));
        let tunnel_switch = if s.tunnel.is_none() {
            (tr("Turn on"), DashAction::Tunnel(true))
        } else {
            (tr("Turn off"), DashAction::Tunnel(false))
        };
        let card_h = 16.0 + rows.len() as f32 * 42.0;
        let cy = y + 18.0;
        c.fill_rrect(x, cy, w, card_h, 12.0, t.surface);
        let mut ry = cy + 8.0;
        let last = rows.len() - 1;
        for (i, server::Fact { label, value, tone }) in rows.into_iter().enumerate() {
            let mut value_w = w - 32.0;
            if i == last {
                let (switch, action) = tunnel_switch.clone();
                let sw = c.measure(switch, 12.5, Weight::Regular) + 20.0;
                let r = Rect::from_xywh(x + w - 10.0 - sw, ry + 10.0, sw, 28.0).unwrap();
                if self.hovered(&r) {
                    c.fill_rrect(r.x(), r.y(), r.width(), r.height(), 6.0, t.hover);
                }
                c.text(
                    switch,
                    r.x() + 10.0,
                    ry + 29.0,
                    12.5,
                    Weight::Regular,
                    t.accent,
                    None,
                );
                self.regions.push((r, action));
                value_w -= sw + 8.0;
            }
            c.text(label, ix, ry + 16.0, 11.5, Weight::Regular, t.dim, None);
            c.text(
                &value,
                ix,
                ry + 34.0,
                13.5,
                Weight::Regular,
                color(tone),
                Some(value_w),
            );
            ry += 42.0;
        }
        let mut y = cy + card_h;
        if let Some(notice) = &s.notice {
            y = paragraph(
                c,
                &server::notice_text(notice),
                x + 4.0,
                y + 18.0,
                w - 8.0,
                12.0,
                t.amber,
            );
            if s.tunnel.is_none() {
                y = paragraph(
                    c,
                    tr(
                        "Or turn on the internet tunnel above: devices then reach this server through Cloudflare from any network.",
                    ),
                    x + 4.0,
                    y + 26.0,
                    w - 8.0,
                    12.0,
                    t.amber,
                );
            }
        }

        y += 34.0;
        y = self.invite_section(c, t, x, y, w);

        y += 34.0;
        let online = s.nodes.iter().filter(|n| n.online).count();
        c.text(
            tr("Devices"),
            x + 4.0,
            y,
            10.5,
            Weight::Semibold,
            t.dim,
            None,
        );
        let count = trf(
            "{online} of {total} connected",
            &[("online", &online), ("total", &s.nodes.len())],
        );
        let cw = c.measure(&count, 11.0, Weight::Regular);
        c.text(
            &count,
            x + w - 4.0 - cw,
            y,
            11.0,
            Weight::Regular,
            t.dim,
            None,
        );
        y += 8.0;
        if s.nodes.is_empty() {
            c.text(
                tr("No devices yet. Create an invite to add one."),
                x + 4.0,
                y + 28.0,
                12.5,
                Weight::Regular,
                t.dim,
                Some(w - 8.0),
            );
            y += ROW_H;
        }
        let total = s.nodes.len();
        self.node_scroll = self.node_scroll.min(total.saturating_sub(MAX_ROWS));
        let first = self.node_scroll;
        if total > 0 {
            self.nodes_area = Rect::from_xywh(x, y, w, total.min(MAX_ROWS) as f32 * ROW_H);
        }
        if total > MAX_ROWS {
            // Scroll bar along the right edge of the list
            let track_h = MAX_ROWS as f32 * ROW_H - 8.0;
            let thumb_h = (track_h * MAX_ROWS as f32 / total as f32).max(24.0);
            let ty = y + 4.0 + (track_h - thumb_h) * first as f32 / (total - MAX_ROWS) as f32;
            c.fill_rrect(x + w + 8.0, ty, 3.0, thumb_h, 1.5, with_alpha(t.dim, 0.5));
        }
        for n in s.nodes.iter().skip(first).take(MAX_ROWS) {
            c.circle(
                x + 9.0,
                y + ROW_H / 2.0,
                4.0,
                if n.online { t.accent } else { t.gray },
            );
            // Without this device there is no network
            let own = s.own == Some(n.id);
            let armed = !own && self.remove_armed(n.id);
            let label = if own {
                tr("This device")
            } else if armed {
                tr("Click again to remove")
            } else {
                tr("Remove")
            };
            let lw = c.measure(label, 12.5, Weight::Regular) + 20.0;
            let mut name = groups::device(s, n);
            if n.exit_node {
                name = format!("{name} · {}", tr("Exit node"));
            }
            c.text(
                &name,
                x + 24.0,
                y + 20.0,
                13.5,
                Weight::Regular,
                t.text,
                Some(w - 24.0 - lw - 4.0),
            );
            let seen = if n.online {
                tr("Connected").to_string()
            } else {
                server::last_seen(n.last_seen)
            };
            c.text(
                &format!("{} · {} · {seen}{}", n.ip, n.os, self.in_groups(&n.groups)),
                x + 24.0,
                y + 37.0,
                11.5,
                Weight::Regular,
                t.dim,
                Some(w - 24.0 - lw - 4.0),
            );
            let r = Rect::from_xywh(x + w - lw, y + 8.0, lw, 28.0).unwrap();
            if armed || !own && self.hovered(&r) {
                c.fill_rrect(
                    r.x(),
                    r.y(),
                    r.width(),
                    r.height(),
                    6.0,
                    if armed {
                        with_alpha(t.red, 0.14)
                    } else {
                        t.hover
                    },
                );
            }
            c.text(
                label,
                r.x() + 10.0,
                y + 27.0,
                12.5,
                Weight::Regular,
                if own { t.dim } else { t.red },
                None,
            );
            if !own {
                self.regions.push((r, DashAction::Remove(n.id)));
            }
            y += ROW_H;
        }
        if let Some(note) = server::removal_note(s) {
            y = paragraph(c, &note, x + 4.0, y + 22.0, w - 8.0, 12.0, t.dim);
        }

        y += 20.0;
        let (label, style) = if self.stop_armed() {
            (tr("Click again to close the server"), Style::Danger)
        } else {
            (tr("Close server"), Style::DangerOutline)
        };
        // The everyday button first; closing the server, which cuts every
        // device off, apart at the other end and in red
        let web = tr("Manage on the web");
        let ww = c.measure(web, 13.0, Weight::Semibold) + 32.0;
        self.button(
            c,
            t,
            web,
            x,
            y,
            ww,
            Style::Secondary,
            true,
            DashAction::OpenWeb,
        );
        let lw = c.measure(label, 13.0, Weight::Semibold) + 32.0;
        self.button(
            c,
            t,
            label,
            x + w - lw,
            y,
            lw,
            style,
            !self.is_busy(),
            DashAction::Stop,
        );
        y + BUTTON_H
    }

    /// Opens a code, in place of the form
    pub fn show(&mut self, shown: Shown) {
        self.shown = Some(shown);
        self.draft = None;
        self.bring_into_view = true;
    }

    /// The pointer is at `at` on the page, or not in the window
    pub fn point(&mut self, at: Option<(f32, f32)>) {
        let before = self.list();
        self.cursor = at;
        if self.list() != before {
            self.wheel.reset();
        }
    }

    /// The list under the pointer. An open menu covers them, and the page
    /// scrolls to the rest of it.
    fn list(&self) -> Option<List> {
        let (x, y) = self.cursor.filter(|_| self.invite_menu.is_none())?;
        let over = |area: Option<Rect>| area.is_some_and(|r| contains(&r, x, y));
        if over(self.nodes_area) {
            Some(List::Nodes)
        } else {
            over(self.invites_area).then_some(List::Invites)
        }
    }

    /// Scrolls the list under the pointer, or else the page, when the window
    /// is shorter than it; true if anything moved
    pub fn scroll(&mut self, turn: Turn) -> bool {
        let moved = match (self.list(), &self.status) {
            (Some(List::Nodes), Some(Ok(s))) => {
                let last = s.nodes.len().saturating_sub(MAX_ROWS);
                self.wheel.turn(turn, &mut self.node_scroll, last)
            }
            (Some(List::Invites), Some(Ok(s))) => {
                let last = server::invites(s).len().saturating_sub(MAX_INVITES);
                self.wheel.turn(turn, &mut self.invite_scroll, last)
            }
            _ => None,
        };
        moved.unwrap_or_else(|| (self.page).scroll_by(turn.px, self.height, &mut self.cursor))
    }

    /// Invites: the form or the code on screen, then the list
    fn invite_section(&mut self, c: &mut Canvas, t: &Theme, x: f32, mut y: f32, w: f32) -> f32 {
        c.text(
            tr("Invites"),
            x + 4.0,
            y,
            10.5,
            Weight::Semibold,
            t.dim,
            None,
        );
        let busy = self.is_busy();
        if self.draft.is_none() {
            let label = format!("+  {}", tr("Create invite"));
            let bw = c.measure(&label, 13.0, Weight::Semibold) + 28.0;
            self.button(
                c,
                t,
                &label,
                x + w - bw,
                y - 22.0,
                bw,
                Style::Secondary,
                !busy,
                DashAction::NewInvite,
            );
        }
        self.invites_top = Some(y - 22.0);
        y += 26.0;

        if self.draft.is_some() {
            y = self.draft_form(c, t, x, y, w) + 16.0;
        } else if let Some(shown) = self.shown.clone() {
            c.fill_rrect(x, y, w, QR_SIZE + 24.0, 12.0, t.surface);
            // White tile because scanners want dark-on-light
            let (qx, qy) = (x + 12.0, y + 12.0);
            c.fill_rrect(qx, qy, QR_SIZE, QR_SIZE, 8.0, Color::WHITE);
            draw_qr(c, &shown.code, qx + 8.0, qy + 8.0, QR_SIZE - 16.0);
            let tx = qx + QR_SIZE + 16.0;
            let tw = x + w - tx - 12.0;
            c.text(
                &shown.title,
                tx,
                y + 30.0,
                13.0,
                Weight::Semibold,
                t.text,
                Some(tw - 20.0),
            );
            let ty = paragraph(
                c,
                tr("Paste it into retail settings on the other device to join."),
                tx,
                y + 50.0,
                tw,
                12.0,
                t.dim,
            );
            if let Some(at) = shown.expires_at {
                let expiry = server::one_time_left(at);
                c.text(
                    &expiry,
                    tx,
                    ty + 24.0,
                    11.5,
                    Weight::Regular,
                    t.dim,
                    Some(tw),
                );
            }
            self.button(
                c,
                t,
                tr("Copy code"),
                tx,
                y + QR_SIZE - 28.0,
                104.0,
                Style::Secondary,
                true,
                DashAction::CopyShown,
            );
            // Close
            let r = Rect::from_xywh(x + w - 34.0, y + 8.0, 26.0, 26.0).unwrap();
            if self.hovered(&r) {
                c.fill_rrect(r.x(), r.y(), r.width(), r.height(), 6.0, t.hover);
            }
            let (cx, cy) = (r.x() + 13.0, r.y() + 13.0);
            c.line((cx - 5.0, cy - 5.0), (cx + 5.0, cy + 5.0), 1.6, t.dim);
            c.line((cx - 5.0, cy + 5.0), (cx + 5.0, cy - 5.0), 1.6, t.dim);
            self.regions.push((r, DashAction::CloseShown));
            y += QR_SIZE + 24.0 + 16.0;
        }

        let invites = self.invites();
        self.invite_scroll = self
            .invite_scroll
            .min(invites.len().saturating_sub(MAX_INVITES));
        let shown_rows = invites.len().clamp(1, MAX_INVITES);
        let card_h = 8.0 + shown_rows as f32 * ROW_H + 8.0;
        c.fill_rrect(x, y, w, card_h, 12.0, t.surface);
        let mut ry = y + 8.0;
        if invites.is_empty() {
            c.text(
                tr("No invites yet. Create one to add devices."),
                x + 16.0,
                ry + 27.0,
                12.5,
                Weight::Regular,
                t.dim,
                Some(w - 32.0),
            );
        } else {
            self.invites_area = Rect::from_xywh(x, y, w, card_h);
            if invites.len() > MAX_INVITES {
                let track_h = MAX_INVITES as f32 * ROW_H - 8.0;
                let thumb_h = (track_h * MAX_INVITES as f32 / invites.len() as f32).max(24.0);
                let ty = y
                    + 12.0
                    + (track_h - thumb_h) * self.invite_scroll as f32
                        / (invites.len() - MAX_INVITES) as f32;
                c.fill_rrect(x + w - 6.0, ty, 3.0, thumb_h, 1.5, with_alpha(t.dim, 0.5));
            }
            for inv in invites.iter().skip(self.invite_scroll).take(MAX_INVITES) {
                let title = server::invite_title(inv);
                c.text(
                    &title,
                    x + 16.0,
                    ry + 19.0,
                    13.5,
                    Weight::Regular,
                    t.text,
                    Some(w - 80.0),
                );
                let meta = server::invite_state(inv) + &self.in_groups(&inv.groups);
                c.text(
                    &meta,
                    x + 16.0,
                    ry + 36.0,
                    11.5,
                    Weight::Regular,
                    t.dim,
                    Some(w - 80.0),
                );
                let more = Rect::from_xywh(x + w - 48.0, ry + 7.0, 36.0, ROW_H - 14.0).unwrap();
                if self.invite_menu == Some(inv.id) || self.hovered(&more) {
                    c.fill_rrect(
                        more.x(),
                        more.y(),
                        more.width(),
                        more.height(),
                        6.0,
                        t.hover,
                    );
                }
                for k in -1..=1 {
                    c.circle(
                        more.x() + more.width() / 2.0 + k as f32 * 5.0,
                        ry + ROW_H / 2.0,
                        1.6,
                        t.dim,
                    );
                }
                self.regions.push((more, DashAction::InviteMenu(inv.id)));
                ry += ROW_H;
            }
        }
        y += card_h;
        if let Some((note, error)) = self.invite_note.clone() {
            let reveal = !error && self.saved.is_some();
            let nw = if reveal { w - 130.0 } else { w - 8.0 };
            let end = paragraph(
                c,
                &note,
                x + 4.0,
                y + 20.0,
                nw,
                12.0,
                if error { t.red } else { t.accent },
            );
            if reveal {
                let label = tr("Show in folder");
                let bw = c.measure(label, 13.0, Weight::Semibold) + 24.0;
                self.button(
                    c,
                    t,
                    label,
                    x + w - bw,
                    y + 6.0,
                    bw,
                    Style::Secondary,
                    true,
                    DashAction::Reveal,
                );
                y = (end + 8.0).max(y + 6.0 + BUTTON_H);
            } else {
                y = end + 4.0;
            }
        }
        y
    }

    /// The new-invite form
    fn draft_form(&mut self, c: &mut Canvas, t: &Theme, x: f32, y: f32, w: f32) -> f32 {
        let Some(d) = &self.draft else { return y };
        let (multi, ttl, focused) = (d.multi, d.ttl, d.focused);
        let name = d.name.value.clone();
        let (shown, caret) = d.name.display();
        let chosen = d.groups.clone();
        let (ix, iw) = (x + 16.0, w - 32.0);
        // The groups follow what only one of the two kinds asks for, and set
        // the height of the rest
        let asked = if multi {
            18.0 + FIELD_H + 12.0 + 18.0 + 40.0 + 12.0
        } else {
            34.0
        };
        let gy = y + 16.0 + 40.0 + 12.0 + asked;
        let all = self.groups();
        let chips = chips(c, &all, ix, gy + 18.0, iw);
        let chips_end = chips.last().map_or(gy, |(r, ..)| r.bottom());
        let note = groups::note(&all, &chosen).map(|n| match n.warning {
            true => n,
            // Groups are managed there, not in this window
            false => Note {
                text: tr("Devices in this group can't connect to others yet. Choose which ones they may reach with 'Manage on the web'.").into(),
                ..n
            },
        });
        let note = note.or_else(|| {
            chosen.is_empty().then(|| Note {
                text: tr("Choose at least one group.").into(),
                warning: false,
            })
        });
        let note_h = note.as_ref().map_or(0.0, |n| {
            6.0 + wrap(c, &n.text, iw, 12.0).len() as f32 * 12.0 * LINE
        });
        let buttons_y = chips_end + note_h + 16.0;
        let h = buttons_y + BUTTON_H + 16.0 - y;
        c.fill_rrect(x, y, w, h, 12.0, t.surface);
        let mut fy = y + 16.0;
        self.segmented(
            c,
            t,
            ix,
            fy,
            iw,
            &[
                (multi, tr("Multi-device"), DashAction::DraftMulti(true)),
                (!multi, tr("One-time"), DashAction::DraftMulti(false)),
            ],
        );
        fy += 40.0 + 12.0;
        if multi {
            c.text(
                tr("Name"),
                ix,
                fy + 12.0,
                12.0,
                Weight::Regular,
                t.dim,
                None,
            );
            fy += 18.0;
            let r = Rect::from_xywh(ix, fy, iw, FIELD_H).unwrap();
            c.fill_rrect(ix, fy, iw, FIELD_H, 8.0, t.bg);
            if focused {
                c.stroke_rrect_w(
                    ix + 0.75,
                    fy + 0.75,
                    iw - 1.5,
                    FIELD_H - 1.5,
                    8.0,
                    1.5,
                    t.accent,
                );
            } else {
                c.stroke_rrect(ix + 0.5, fy + 0.5, iw - 1.0, FIELD_H - 1.0, 8.0, t.border);
            }
            let baseline = fy + FIELD_H / 2.0 + 5.0;
            if name.is_empty() {
                c.text(
                    tr("e.g. Family"),
                    ix + 12.0,
                    baseline,
                    13.5,
                    Weight::Regular,
                    with_alpha(t.dim, 0.7),
                    Some(iw - 24.0),
                );
            } else {
                c.text(
                    &shown,
                    ix + 12.0,
                    baseline,
                    13.5,
                    Weight::Regular,
                    t.text,
                    Some(iw - 24.0),
                );
            }
            if focused {
                let before: String = shown.chars().take(caret).collect();
                let cx = ix + 12.0 + c.measure(&before, 13.5, Weight::Regular).min(iw - 24.0);
                c.fill_rect(cx, fy + 9.0, 1.5, FIELD_H - 18.0, t.text);
            }
            self.regions.push((r, DashAction::FocusName));
            fy += FIELD_H + 12.0;
            c.text(
                tr("Expires"),
                ix,
                fy + 12.0,
                12.0,
                Weight::Regular,
                t.dim,
                None,
            );
            fy += 18.0;
            let opts = [
                (None, tr("No expiry")),
                (Some(168), tr("7 days")),
                (Some(720), tr("30 days")),
            ]
            .map(|(v, l)| (ttl == v, l, DashAction::DraftTtl(v)));
            self.segmented(c, t, ix, fy, iw, &opts);
        } else {
            c.text(
                tr("One device can join once within 24 hours."),
                ix,
                fy + 20.0,
                12.5,
                Weight::Regular,
                t.dim,
                Some(iw),
            );
        }
        c.text(
            tr("Devices that join go in"),
            ix,
            gy + 12.0,
            12.0,
            Weight::Regular,
            t.dim,
            None,
        );
        for (r, name, id) in chips {
            self.chip(c, t, r, &name, chosen.contains(&id), id);
        }
        if let Some(n) = note {
            let color = if n.warning { t.amber } else { t.dim };
            paragraph(c, &n.text, ix, chips_end + 20.0, iw, 12.0, color);
        }
        let create = tr("Create");
        let cw = c.measure(create, 13.0, Weight::Semibold).max(56.0) + 40.0;
        self.button(
            c,
            t,
            create,
            ix + iw - cw,
            buttons_y,
            cw,
            Style::Primary,
            self.draft_ready(),
            DashAction::CreateInvite,
        );
        let cancel = tr("Cancel");
        let kw = c.measure(cancel, 13.0, Weight::Semibold).max(56.0) + 32.0;
        self.button(
            c,
            t,
            cancel,
            ix + iw - cw - 8.0 - kw,
            buttons_y,
            kw,
            Style::Secondary,
            true,
            DashAction::CancelDraft,
        );
        y + h
    }

    /// A group in the form: a box to tick and its name
    fn chip(&mut self, c: &mut Canvas, t: &Theme, r: Rect, name: &str, on: bool, id: i64) {
        let (x, y, w) = (r.x(), r.y(), r.width());
        let bg = if self.hovered(&r) {
            shade(t.bg, if self.dark { 1.1 } else { 0.96 })
        } else {
            t.bg
        };
        c.fill_rrect(x, y, w, CHIP_H, 8.0, bg);
        let (bx, by) = (x + 10.0, y + 8.0);
        if on {
            c.fill_rrect(x, y, w, CHIP_H, 8.0, with_alpha(t.accent, 0.1));
            c.stroke_rrect_w(
                x + 0.75,
                y + 0.75,
                w - 1.5,
                CHIP_H - 1.5,
                8.0,
                1.5,
                t.accent,
            );
            c.fill_rrect(bx, by, 14.0, 14.0, 4.0, t.accent);
            c.line(
                (bx + 3.4, by + 7.4),
                (bx + 6.0, by + 10.0),
                1.6,
                Color::WHITE,
            );
            c.line(
                (bx + 6.0, by + 10.0),
                (bx + 10.6, by + 4.4),
                1.6,
                Color::WHITE,
            );
        } else {
            c.stroke_rrect(x + 0.5, y + 0.5, w - 1.0, CHIP_H - 1.0, 8.0, t.border);
            c.stroke_rrect(bx + 0.5, by + 0.5, 13.0, 13.0, 4.0, t.gray);
        }
        c.text(
            name,
            x + CHIP_NAME,
            y + CHIP_H / 2.0 + 4.5,
            13.0,
            Weight::Regular,
            t.text,
            Some(w - CHIP_NAME - 8.0),
        );
        self.regions.push((r, DashAction::DraftGroup(id)));
    }

    /// A row of choices: (selected, label, action) each
    fn segmented(
        &mut self,
        c: &mut Canvas,
        t: &Theme,
        x: f32,
        y: f32,
        w: f32,
        options: &[(bool, &str, DashAction)],
    ) {
        c.fill_rrect(x, y, w, 40.0, 10.0, t.bg);
        let seg = (w - 8.0) / options.len() as f32;
        for (i, (selected, label, action)) in options.iter().enumerate() {
            let sx = x + 4.0 + i as f32 * seg;
            let r = Rect::from_xywh(sx, y + 4.0, seg, 32.0).unwrap();
            if *selected {
                c.fill_rrect(
                    sx,
                    y + 4.0,
                    seg,
                    32.0,
                    7.0,
                    if self.dark { t.hover } else { t.surface },
                );
                c.stroke_rrect(sx + 0.5, y + 4.5, seg - 1.0, 31.0, 7.0, t.border);
            } else if self.hovered(&r) {
                c.fill_rrect(sx, y + 4.0, seg, 32.0, 7.0, with_alpha(t.hover, 0.6));
            }
            let weight = if *selected {
                Weight::Semibold
            } else {
                Weight::Regular
            };
            let lw = c.measure(label, 13.0, weight);
            c.text(
                label,
                sx + (seg - lw) / 2.0,
                y + 25.0,
                13.0,
                weight,
                if *selected { t.text } else { t.dim },
                None,
            );
            self.regions.push((r, action.clone()));
        }
    }

    /// The ⋯ menu of an invite, under its button; returns its bottom edge
    fn invite_popover(&mut self, c: &mut Canvas, t: &Theme) -> Option<f32> {
        let id = self.invite_menu?;
        let area = self.invites_area?;
        let invites = self.invites();
        let row = invites
            .iter()
            .skip(self.invite_scroll)
            .take(MAX_INVITES)
            .position(|i| i.id == id)?;
        let inv = invites.iter().find(|i| i.id == id)?.clone();
        let mut items: Vec<(String, DashAction, bool)> = Vec::new();
        if inv.name.is_some() {
            items.push((
                tr("Show code and QR").into(),
                DashAction::ShowCode(id),
                false,
            ));
            items.push((tr("Copy code").into(), DashAction::CopyCode(id), false));
            items.push((tr("New code").into(), DashAction::NewCode(id), false));
            for (variant, label) in server::CLIENTS {
                items.push((
                    trf("Installer for {os}", &[("os", &label)]),
                    DashAction::Download(id, variant),
                    false,
                ));
            }
        }
        let expire = if self.revoke_armed(id) {
            tr("Click again to expire")
        } else {
            tr("Expire")
        };
        items.push((expire.into(), DashAction::Revoke(id), true));
        let w = items
            .iter()
            .map(|(l, _, _)| c.measure(l, 13.0, Weight::Regular))
            .fold(160.0f32, f32::max)
            + 32.0;
        let h = items.len() as f32 * MENU_ITEM_H + 8.0;
        let x = area.x() + area.width() - 12.0 - w;
        let y = area.y() + 8.0 + (row as f32 + 1.0) * ROW_H - 6.0;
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
        // The card catches clicks between items
        self.regions.push((
            Rect::from_xywh(x, y, w, h).unwrap(),
            DashAction::InviteMenu(id),
        ));
        for (i, (label, action, danger)) in items.into_iter().enumerate() {
            let iy = y + 4.0 + i as f32 * MENU_ITEM_H;
            let r = Rect::from_xywh(x + 4.0, iy, w - 8.0, MENU_ITEM_H).unwrap();
            if self.hovered(&r) {
                c.fill_rrect(r.x(), r.y(), r.width(), r.height(), 7.0, t.hover);
            }
            c.text(
                &label,
                x + 14.0,
                iy + 22.0,
                13.0,
                Weight::Regular,
                if danger { t.red } else { t.text },
                None,
            );
            self.regions.push((r, action));
        }
        Some(y + h)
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
        action: DashAction,
    ) {
        let r = Rect::from_xywh(x, y, w, BUTTON_H).unwrap();
        let hover = enabled && self.hovered(&r);
        let (bg, fg, border) = match style {
            Style::Primary => (t.accent, Color::WHITE, None),
            Style::Danger => (t.red, Color::WHITE, None),
            Style::Secondary => (t.bg, t.text, Some(t.border)),
            Style::DangerOutline => (t.bg, t.red, Some(t.border)),
        };
        let bg = if hover {
            shade(
                bg,
                if self.dark || !matches!(style, Style::Secondary | Style::DangerOutline) {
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

/// Where the chips of groups go, with their names and ids: side by side from
/// (x, y), on as many lines of width `w` as they need
fn chips(c: &Canvas, all: &[Group], x: f32, y: f32, w: f32) -> Vec<(Rect, String, i64)> {
    let (mut cx, mut cy) = (x, y);
    let place = |g: &Group| {
        let name = groups::name(g);
        let cw = (CHIP_NAME + c.measure(&name, 13.0, Weight::Regular) + 12.0).min(w);
        if cx > x && cx + cw > x + w {
            (cx, cy) = (x, cy + CHIP_H + 8.0);
        }
        let r = Rect::from_xywh(cx, cy, cw, CHIP_H).unwrap();
        cx += cw + 8.0;
        (r, name, g.id)
    };
    all.iter().map(place).collect()
}

/// From one line of a paragraph to the next, in font sizes
const LINE: f32 = 1.45;

/// Draws word-wrapped text and returns the baseline of the last line
pub(crate) fn paragraph(
    c: &mut Canvas,
    text: &str,
    x: f32,
    y: f32,
    w: f32,
    px: f32,
    color: Color,
) -> f32 {
    let mut baseline = y;
    for (i, l) in wrap(c, text, w, px).iter().enumerate() {
        if i > 0 {
            baseline += px * LINE;
        }
        c.text(l.trim_end(), x, baseline, px, Weight::Regular, color, None);
    }
    baseline
}

/// The lines of a text in width `w`. They break at spaces, or between any two
/// characters where a word is too long or the script has no spaces
/// (Japanese, Chinese).
fn wrap(c: &Canvas, text: &str, w: f32, px: f32) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for ch in text.chars() {
        line.push(ch);
        if c.measure(&line, px, Weight::Regular) <= w || line.chars().count() == 1 {
            continue;
        }
        // Back up to the last space if the line has one, else move just this character down
        let rest = match line.rfind(' ') {
            Some(i) if i > 0 && !is_wide(ch) => {
                let rest = line[i + 1..].to_string();
                line.truncate(i);
                rest
            }
            _ => {
                line.pop();
                // No line starts with a full stop: the character before it comes along
                let before = if ends(ch) { line.pop() } else { None };
                before.into_iter().chain([ch]).collect()
            }
        };
        lines.push(std::mem::replace(&mut line, rest.trim_start().to_string()));
    }
    if !line.trim().is_empty() {
        lines.push(line);
    }
    lines
}

/// Kana, CJK ideographs and full-width punctuation, which wrap anywhere
fn is_wide(ch: char) -> bool {
    matches!(ch as u32, 0x3000..=0x30ff | 0x3400..=0x9fff | 0xf900..=0xfaff | 0xff00..=0xffef)
}

/// Punctuation that belongs to what is before it
fn ends(ch: char) -> bool {
    matches!(
        ch,
        '。' | '、' | '，' | '：' | '；' | '！' | '？' | '」' | '）' | '”'
    )
}

fn draw_qr(c: &mut Canvas, data: &str, x: f32, y: f32, size: f32) {
    let Ok(code) = qrcode::QrCode::with_error_correction_level(data.as_bytes(), qrcode::EcLevel::M)
    else {
        return;
    };
    let n = code.width();
    let colors = code.to_colors();
    let cell = size / n as f32;
    for (i, color) in colors.iter().enumerate() {
        if *color == qrcode::Color::Dark {
            let (cx, cy) = ((i % n) as f32, (i / n) as f32);
            // A hair of overlap avoids seams between cells at fractional scales
            c.fill_rect(
                x + cx * cell,
                y + cy * cell,
                cell + 0.35,
                cell + 0.35,
                Color::BLACK,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use retail_proto::group::{GUESTS, MINE};

    fn hosting(names: &[&str]) -> Dashboard {
        let mut s = ServerStatus {
            running: true,
            groups: Group::defaults(),
            ..Default::default()
        };
        s.groups.extend((10..).zip(names).map(|(id, name)| Group {
            id,
            name: name.to_string(),
            ..Default::default()
        }));
        let mut d = Dashboard::new(false);
        d.status = Some(Ok(s));
        d
    }

    fn open_form(d: &mut Dashboard, multi: bool) {
        d.draft = Some(Draft {
            multi,
            ttl: None,
            groups: Vec::new(),
            name: TextInput::new("", false),
            focused: true,
        });
        d.bring_into_view = true;
    }

    #[test]
    fn looking_ends_no_command() {
        let mut d = hosting(&[]);
        let seen = |running: bool| ServerStatus {
            running,
            ..Default::default()
        };
        // Stopping: what is seen until then is from before
        d.busy = Some(Instant::now());
        d.looked(Ok(seen(true)));
        assert!(d.is_busy());
        d.done(Ok(seen(false)));
        assert!(!d.is_busy() && matches!(&d.status, Some(Ok(s)) if !s.running));
        // Why it failed stays, until another works
        d.done(Err("no".into()));
        d.looked(Err("gone".into()));
        d.looked(Ok(seen(false)));
        assert_eq!(d.message.as_ref().unwrap().0, "no");
        d.done(Ok(seen(true)));
        assert!(d.message.is_none());
        // Not seen for a moment
        d.looked(Err("slow".into()));
        d.looked(Err("gone".into()));
        assert_eq!(d.message.as_ref().unwrap().0, "gone", "the latest");
        assert!(matches!(d.status, Some(Ok(_))));
        d.looked(Ok(seen(true)));
        assert!(d.message.is_none());
    }

    fn hosting_many() -> Dashboard {
        let mut d = hosting(&[]);
        let Some(Ok(s)) = &mut d.status else {
            unreachable!()
        };
        s.nodes = (0..9)
            .map(|id| {
                serde_json::from_value(serde_json::json!({
                    "id": id, "hostname": format!("pc-{id}"), "os": "linux", "ip": "100.64.0.1",
                    "online": true, "exit_node": false,
                }))
                .unwrap()
            })
            .collect();
        s.invites = (0..6)
            .map(|id| ServerInvite {
                id,
                reusable: true,
                used: false,
                expires_at: i64::MAX,
                created_at: 0,
                name: Some(format!("invite {id}")),
                uses: 0,
                groups: vec![GUESTS],
            })
            .collect();
        d
    }

    /// A trackpad scroll down the page
    fn swipe(px: f64) -> Turn {
        let delta = winit::dpi::PhysicalPosition::new(0.0, -px);
        Turn::new(winit::event::MouseScrollDelta::PixelDelta(delta), 1.0)
    }

    fn middle(r: Rect) -> Option<(f32, f32)> {
        Some((r.x() + r.width() / 2.0, r.y() + r.height() / 2.0))
    }

    /// Lays the window out, as large as it wants to be
    fn draw(d: &mut Dashboard, fonts: &Fonts) {
        let mut pix = Pixmap::new(1, 1).unwrap();
        while d.render_view(fonts, &mut pix, 1.0) {}
    }

    fn region(d: &Dashboard, action: DashAction) -> Option<Rect> {
        (d.regions.iter().find(|(_, a)| *a == action)).map(|(r, _)| *r)
    }

    fn choose(d: &mut Dashboard, id: i64) {
        groups::toggle(&mut d.draft.as_mut().unwrap().groups, id);
    }

    #[test]
    fn an_invite_needs_a_group_chosen() {
        let fonts = Fonts::load().unwrap();
        let mut d = hosting(&["Games"]);
        for multi in [true, false] {
            open_form(&mut d, multi);
            d.draft.as_mut().unwrap().name.set("Family");
            draw(&mut d, &fonts);
            assert!(!d.draft_ready());
            assert_eq!(region(&d, DashAction::CreateInvite), None);
            for id in [MINE, GUESTS, 10] {
                let r = region(&d, DashAction::DraftGroup(id)).unwrap();
                let at = d.action_at(r.x() + 4.0, r.y() + 4.0);
                assert_eq!(at, Some(DashAction::DraftGroup(id)));
            }
            choose(&mut d, 10);
            draw(&mut d, &fonts);
            assert!(d.draft_ready());
            assert!(region(&d, DashAction::CreateInvite).is_some());
            choose(&mut d, 10);
            assert!(!d.draft_ready());
        }
        // A named one still needs its name
        open_form(&mut d, true);
        choose(&mut d, GUESTS);
        assert!(!d.draft_ready());
    }

    #[test]
    fn the_form_grows_with_its_groups_and_stays_in_reach() {
        let fonts = Fonts::load().unwrap();
        let long = "가".repeat(retail_proto::group::MAX_NAME);
        let mut d = hosting(&["Games", &long, "Office", &long]);
        draw(&mut d, &fonts);
        open_form(&mut d, false);
        choose(&mut d, MINE);
        d.page.max_view = 500.0;
        draw(&mut d, &fonts);
        let chips: Vec<Rect> = (d.regions.iter())
            .filter(|(_, a)| matches!(a, DashAction::DraftGroup(_)))
            .map(|(r, _)| *r)
            .collect();
        assert_eq!(chips.len(), 6);
        for (i, a) in chips.iter().enumerate() {
            assert!(a.left() >= PAD + 16.0 && a.right() <= WIDTH - PAD - 16.0 + 0.01);
            assert!(chips[..i].iter().all(|b| a.intersect(b).is_none()));
        }
        // Below the last of them and the warning, and inside the page
        let create = region(&d, DashAction::CreateInvite).unwrap();
        assert!(create.top() > chips[5].bottom() + 2.0 * 12.0 * LINE);
        assert!(create.bottom() < d.height);
        // The window fits its screen. The form came into view by itself, and
        // the button is where the pointer finds it.
        assert_eq!(d.view_height(), 500.0);
        assert!(d.page.scroll > 0.0);
        d.scroll(swipe((create.bottom() - d.page.scroll - 480.0).into()));
        let on_screen = (create.x() + 4.0, create.y() + 4.0 - d.page.scroll);
        assert!((HEADER_H..500.0).contains(&on_screen.1));
        let (x, y) = d.page.to_page(on_screen);
        assert_eq!(d.action_at(x, y), Some(DashAction::CreateInvite));
        // Closed, the page is not left scrolled past its end
        d.draft = None;
        draw(&mut d, &fonts);
        assert!(d.page.scroll <= d.height - d.view_height());
    }

    #[test]
    fn the_page_scrolls_once_the_list_under_the_pointer_is_through() {
        let fonts = Fonts::load().unwrap();
        let mut d = hosting_many();
        d.page.max_view = 500.0;
        draw(&mut d, &fonts);
        d.point(middle(d.nodes_area.unwrap()));
        for _ in 0..12 {
            d.scroll(swipe(10.0));
        }
        assert_eq!((d.node_scroll, d.page.scroll), (3, 0.0));
        assert!(d.scroll(swipe(10.0)));
        assert_eq!((d.node_scroll, d.page.scroll), (3, 10.0));
        // A list left halfway to the next row starts anew
        d.point(middle(d.invites_area.unwrap()));
        d.scroll(swipe(30.0));
        d.point(None);
        d.point(middle(d.invites_area.unwrap()));
        d.scroll(swipe(30.0));
        assert_eq!(d.invite_scroll, 0);
        d.scroll(swipe(30.0));
        assert_eq!(d.invite_scroll, 1);
    }

    #[test]
    fn an_open_menu_scrolls_with_the_page() {
        let fonts = Fonts::load().unwrap();
        let mut d = hosting_many();
        d.page.max_view = 500.0;
        d.invite_menu = Some(3);
        draw(&mut d, &fonts);
        let button = region(&d, DashAction::InviteMenu(3)).unwrap();
        d.point(middle(button));
        assert!(d.scroll(swipe(60.0)));
        assert_eq!((d.invite_scroll, d.page.scroll), (0, 60.0));
        assert_eq!(d.invite_menu, Some(3));
    }

    #[test]
    fn a_code_comes_into_view() {
        let fonts = Fonts::load().unwrap();
        let mut d = hosting_many();
        d.page.max_view = 400.0;
        draw(&mut d, &fonts);
        // In place of the form, and again while another is open
        open_form(&mut d, true);
        for _ in 0..2 {
            draw(&mut d, &fonts);
            d.scroll(swipe(1000.0));
            d.show(Shown {
                title: String::new(),
                code: "code".into(),
                expires_at: None,
            });
            draw(&mut d, &fonts);
            let close = region(&d, DashAction::CloseShown).unwrap();
            let y = d.page.to_view((close.x(), close.y())).1;
            assert!(y > HEADER_H && y + QR_SIZE < d.view_height(), "{y}");
        }
        // Once: from there it scrolls as one likes
        d.scroll(swipe(50.0));
        let scrolled = d.page.scroll;
        draw(&mut d, &fonts);
        assert_eq!(d.page.scroll, scrolled);
    }

    #[test]
    fn the_hosting_device_cannot_be_removed() {
        let fonts = Fonts::load().unwrap();
        let mut d = hosting_many();
        let Some(Ok(s)) = &mut d.status else {
            unreachable!()
        };
        s.own = Some(0);
        draw(&mut d, &fonts);
        assert!(region(&d, DashAction::Remove(0)).is_none());
        assert!(region(&d, DashAction::Remove(1)).is_some());
    }

    #[test]
    fn devices_not_told_of_a_removal_are_named() {
        let fonts = Fonts::load().unwrap();
        let mut d = hosting_many();
        draw(&mut d, &fonts);
        let before = region(&d, DashAction::Stop).unwrap().top();
        let Some(Ok(s)) = &mut d.status else {
            unreachable!()
        };
        s.nodes[8].removal_pending = true;
        draw(&mut d, &fonts);
        // Below the rows, with the buttons moved down for it
        let last = region(&d, DashAction::Remove(5)).unwrap();
        let after = region(&d, DashAction::Stop).unwrap().top();
        assert!(after > before + 12.0 && after > last.bottom() + 12.0);
    }

    #[test]
    fn a_server_from_before_groups_knows_only_own_devices() {
        let mut d = hosting(&[]);
        assert_ne!(d.in_groups(&[]), "");
        d.status = Some(Ok(ServerStatus::default()));
        assert_eq!(d.groups(), Group::defaults()[..1]);
        // but nothing is said of what its devices are in
        assert_eq!(d.in_groups(&[]), "");
    }

    #[test]
    fn no_line_starts_with_a_full_stop() {
        let fonts = Fonts::load().unwrap();
        let mut pix = Pixmap::new(1, 1).unwrap();
        let c = Canvas {
            pix: &mut pix,
            fonts: &fonts,
            scale: 1.0,
        };
        let text = "可连接所有设备、发送文件。";
        for w in 30..200 {
            let lines = wrap(&c, text, w as f32, 12.0);
            assert_eq!(lines.concat(), text);
            assert!(!lines.iter().any(|l| l.starts_with(ends)), "{lines:?}");
        }
    }
}
