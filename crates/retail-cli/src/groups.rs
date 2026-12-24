//! `retail server groups`, and the choice of groups for whoever joins (see
//! `retail_proto::group`).

use std::io::{IsTerminal, Write};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use ratatui::text::Line;
use retail_proto::api::{GroupsRequest, ServerInvite, ServerNode, ServerStatus};
use retail_proto::group::{GUESTS, Group, MINE, Reach};

use crate::{Client, find_device, lookup_device, now_unix};

const FULL_ACCESS: &str = "'My devices' has full access: every device, sending files, opening terminals, exit nodes. Choose it only for devices you use yourself.";
const NO_REACH: &str = "Devices in this group can't connect to others yet. Choose which ones they may reach: retail server groups set NAME --reach …";
const RULES: &str = "Access rules are on: a connection also needs a rule that allows it, whatever the groups say (`retail server acl`).";

#[derive(Subcommand)]
pub enum GroupsCmd {
    /// Make a group, such as: add Games --reach nas --files on
    ///
    /// It allows only what you say here. To let its members reach each other,
    /// make it first, then: set Games --reach Games
    Add {
        /// Its name, up to 40 characters
        name: String,
        #[command(flatten)]
        allow: Allow,
    },
    /// Change a group (only the options given are changed)
    Set {
        /// Group: name or id, `mine` or `guests`
        group: String,
        /// A new name for it
        #[arg(long)]
        name: Option<String>,
        #[command(flatten)]
        allow: Allow,
    },
    /// Delete a group. Its devices stay in the network, but lose what it allows.
    Remove {
        /// Group: name or id
        group: String,
        /// Do it without asking
        #[arg(long)]
        yes: bool,
    },
    /// Show what a device may do and from which group, or put it in other groups
    Device {
        /// Device: name, mesh IP or id
        device: String,
        /// The groups it is in from now on, all of them; `none` for none
        groups: Vec<String>,
        /// Put it in My devices without asking
        #[arg(long)]
        yes: bool,
    },
    /// Show the groups that devices joining with an invite go in, or change
    /// them. Devices that joined already stay in theirs.
    Invite {
        /// Invite: id or name
        invite: String,
        /// The groups from now on, all of them
        groups: Vec<String>,
        /// Choose My devices without asking
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Args)]
pub struct Allow {
    /// The devices its members may connect to: `all`, `none`, or names of
    /// devices and groups (`group:NAME` for a group named like a device)
    #[arg(long, value_name = "WHAT", num_args = 1..)]
    reach: Vec<String>,
    /// Whether they may offer those devices files; who gets one still decides
    #[arg(long, value_name = "on|off", value_parser = on_off)]
    files: Option<bool>,
    /// Whether they may ask those devices for a terminal (SSH); the receiving
    /// device still decides
    #[arg(long, value_name = "on|off", value_parser = on_off)]
    ssh: Option<bool>,
    /// Whether they may use the internet through those that are exit nodes
    #[arg(long, value_name = "on|off", value_parser = on_off)]
    exit_node: Option<bool>,
}

fn on_off(s: &str) -> Result<bool, &'static str> {
    match s {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err("give `on` or `off`"),
    }
}

impl Allow {
    /// Puts the options given in `g`
    fn apply(&self, st: &ServerStatus, g: &mut Group) -> Result<()> {
        if !self.reach.is_empty() {
            g.reach = parse_reach(st, &self.reach)?;
        }
        g.files = self.files.unwrap_or(g.files);
        g.ssh = self.ssh.unwrap_or(g.ssh);
        g.exit_node = self.exit_node.unwrap_or(g.exit_node);
        Ok(())
    }
}

/// The state of a running server that has groups
pub async fn status(client: &Client) -> Result<ServerStatus> {
    let st: ServerStatus = client.get("/server").await?;
    if !st.running {
        bail!("the server is not running (retail server start)");
    }
    if st.groups.is_empty() {
        bail!("this retaild has no groups yet: update it (retail update)");
    }
    Ok(st)
}

pub async fn run(client: &Client, cmd: Option<GroupsCmd>) -> Result<()> {
    let st = status(client).await?;
    match cmd {
        None => print!("{}", list(&st)),
        Some(GroupsCmd::Add { name, allow }) => {
            let mut g = Group {
                name: name.trim().into(),
                ..Default::default()
            };
            allow.apply(&st, &mut g)?;
            let st: ServerStatus = client.post("/server/groups", Some(&g)).await?;
            let made = st.groups.iter().find(|o| o.name == g.name);
            print!("{}", describe(&st, made.context("the group is gone")?));
        }
        Some(GroupsCmd::Set { group, name, allow }) => {
            let mut g = find_group(&st.groups, &group)?.clone();
            if g.id == MINE {
                bail!("My devices always has every permission; it cannot be changed");
            }
            if let Some(n) = name {
                if g.built_in() {
                    bail!("Guests cannot be renamed");
                }
                g.name = n;
            }
            allow.apply(&st, &mut g)?;
            let st: ServerStatus = client.post("/server/groups", Some(&g)).await?;
            print!(
                "{}",
                describe(&st, find_group(&st.groups, &g.id.to_string())?)
            );
        }
        Some(GroupsCmd::Remove { group, yes }) => {
            let g = find_group(&st.groups, &group)?;
            if g.built_in() {
                bail!("{} always exists; it cannot be deleted", name(g));
            }
            if let Some(i) = needed_by(&st, g.id, now_unix()) {
                bail!(
                    "{} adds devices to this group only: revoke it (`retail server revoke {id}`) or change its groups (`retail server groups invite {id} …`) first",
                    invite_name(i),
                    id = i.id
                );
            }
            confirm(&deletion(&st, g), yes)?;
            let path = format!("/server/groups/{}/delete", g.id);
            client.post::<(), ServerStatus>(&path, None).await?;
            println!("deleted the group {}", g.name);
        }
        Some(GroupsCmd::Device {
            device,
            groups,
            yes,
        }) => {
            let id = find_device(&st, &device)?;
            let of = |st: &ServerStatus| {
                let n = st.nodes.iter().find(|n| n.id == id);
                n.cloned().context("no such device")
            };
            let had = of(&st)?;
            if groups.is_empty() {
                print!("{}", may(&st, &had));
                return Ok(());
            }
            let groups = match &groups[..] {
                [none] if none == "none" => Vec::new(),
                _ => find_groups(&st.groups, &groups)?,
            };
            mind(&st, Some(&had), &groups, &had.groups, yes)?;
            let path = format!("/server/nodes/{id}/groups");
            let req = GroupsRequest { groups };
            let st: ServerStatus = client.post(&path, Some(&req)).await?;
            print!("{}", may(&st, &of(&st)?));
            if let Some(text) = way_back(&st, &had, &req.groups, now_unix()) {
                eprintln!("{text}");
            }
        }
        Some(GroupsCmd::Invite {
            invite,
            groups,
            yes,
        }) => {
            let i = find_invite(&st, &invite)?;
            if groups.is_empty() {
                println!("{}", joining(&st, &i.groups));
                return Ok(());
            }
            let groups = find_groups(&st.groups, &groups)?;
            mind(&st, None, &groups, &i.groups, yes)?;
            let path = format!("/server/invites/{}/groups", i.id);
            let req = GroupsRequest { groups };
            client.post::<_, ServerStatus>(&path, Some(&req)).await?;
            println!("{}", joining(&st, &req.groups));
        }
    }
    Ok(())
}

/// The groups for whoever joins: those given, or in a terminal those the user
/// types. None is ever chosen for them.
pub fn choose(st: &ServerStatus, given: &[String], yes: bool) -> Result<Vec<i64>> {
    let ids = if !given.is_empty() {
        find_groups(&st.groups, given)?
    } else if terminal() {
        ask_groups(st)?
    } else {
        bail!(
            "choose the groups for whoever joins with --group (several: --group a,b); there are: {}",
            words(&st.groups)
        );
    };
    mind(st, None, &ids, &[], yes)?;
    Ok(ids)
}

fn ask_groups(st: &ServerStatus) -> Result<Vec<i64>> {
    eprintln!("Which groups do new devices go in?");
    let width = st.groups.iter().map(|g| width(&name(g))).max().unwrap_or(0);
    for g in &st.groups {
        eprintln!("{:>4}  {}  {}", g.id, pad(&name(g), width), allows(st, g));
    }
    loop {
        let answer = ask("Names or numbers, several with commas: ")?;
        match find_groups(&st.groups, &[answer]) {
            Ok(ids) => return Ok(ids),
            Err(e) => eprintln!("{e}"),
        }
    }
}

/// Says what to mind about the groups `ids`, and asks before devices go in
/// My devices that were not in it (`had`): the one given, or those to come
fn mind(
    st: &ServerStatus,
    who: Option<&ServerNode>,
    ids: &[i64],
    had: &[i64],
    yes: bool,
) -> Result<()> {
    match note(&st.groups, ids) {
        Some((text, true)) if !had.contains(&MINE) => match who {
            Some(n) => confirm(&format!("{}\n{text}", into_mine(n)), yes),
            None => confirm(text, yes),
        },
        Some((text, false)) => {
            eprintln!("{text}");
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Which device is meant, as others may have a name much like it
fn into_mine(n: &ServerNode) -> String {
    let (device, id, ip) = (device(n), n.id, n.ip);
    format!("This puts {device} (id {id}, {ip}) in My devices.")
}

/// Goes on only if the user says so, in the terminal or with `--yes`
fn confirm(text: &str, yes: bool) -> Result<()> {
    eprintln!("{text}");
    if yes {
        return Ok(());
    }
    if !terminal() {
        bail!("nothing was changed: add --yes to go on");
    }
    match ask("Go on? [y/N] ")?.to_lowercase().as_str() {
        "y" | "yes" => Ok(()),
        _ => bail!("nothing was changed"),
    }
}

/// Someone is there to answer. Standard output may still go to a script.
fn terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

fn ask(prompt: &str) -> Result<String> {
    eprint!("{prompt}");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer)? == 0 {
        eprintln!();
        bail!("cancelled");
    }
    Ok(answer.trim().to_string())
}

pub fn name(g: &Group) -> String {
    match g.id {
        MINE => "My devices".into(),
        GUESTS => "Guests".into(),
        _ => g.name.clone(),
    }
}

/// The groups `ids` by name, `none` for none
pub fn names(all: &[Group], ids: &[i64]) -> String {
    // A server from before groups, where every device reaches every other
    if all.is_empty() {
        return "-".into();
    }
    let names: Vec<_> = (all.iter().filter(|g| ids.contains(&g.id)).map(name)).collect();
    if names.is_empty() {
        "none".into()
    } else {
        names.join(", ")
    }
}

/// What to type for each group
fn words(all: &[Group]) -> String {
    let word = |g: &Group| match g.id {
        MINE => "mine".into(),
        GUESTS => "guests".into(),
        _ => g.name.clone(),
    };
    all.iter().map(word).collect::<Vec<_>>().join(", ")
}

/// The group `s` means: a name in upper or lower case, an id, `mine` or `guests`
fn find_group<'a>(all: &'a [Group], s: &str) -> Result<&'a Group> {
    let s = s.trim().to_lowercase();
    let id = match s.as_str() {
        "mine" => Some(MINE),
        "guest" => Some(GUESTS),
        s => s.parse().ok(),
    };
    let found: Vec<_> = (all.iter())
        .filter(|g| Some(g.id) == id || name(g).to_lowercase() == s)
        .collect();
    match found[..] {
        [g] => Ok(g),
        [] => bail!("no group {s:?}; there are: {}", words(all)),
        _ => bail!("{s:?} is the name of several groups: give an id (`retail server groups`)"),
    }
}

/// The groups named, each once, several to an item with commas. At least one.
fn find_groups(all: &[Group], names: &[String]) -> Result<Vec<i64>> {
    let mut ids = Vec::new();
    for s in items(names) {
        let id = find_group(all, s)?.id;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    if ids.is_empty() {
        bail!("choose at least one group");
    }
    Ok(ids)
}

/// `a,b c` as typed, to `a`, `b` and `c`
fn items(typed: &[String]) -> impl Iterator<Item = &str> {
    let all = typed.iter().flat_map(|s| s.split(','));
    all.map(str::trim).filter(|s| !s.is_empty())
}

fn parse_reach(st: &ServerStatus, what: &[String]) -> Result<Reach> {
    let mut out = Reach::default();
    match items(what).collect::<Vec<_>>()[..] {
        [] => bail!("--reach takes `all`, `none`, or names of devices and groups"),
        ["all"] => {
            out.all = true;
            return Ok(out);
        }
        ["none"] => return Ok(out),
        _ => {}
    }
    for s in items(what) {
        if let Some(g) = s.strip_prefix("group:") {
            out.groups.push(find_group(&st.groups, g)?.id);
            continue;
        }
        // A number is a device's id, as in the other commands
        let number = s.parse::<i64>().is_ok();
        let group = find_group(&st.groups, s).ok().filter(|_| !number);
        match (group, lookup_device(st, s)?) {
            (Some(g), None) => out.groups.push(g.id),
            (None, Some(id)) => out.nodes.push(id),
            (Some(_), Some(id)) => {
                bail!("{s} is a group and a device: give group:{s}, or {id} for the device")
            }
            (None, None) => bail!(
                "no device or group {s} (see `retail server status` and `retail server groups`)"
            ),
        }
    }
    Ok(out)
}

fn find_invite<'a>(st: &'a ServerStatus, s: &str) -> Result<&'a ServerInvite> {
    let by_id = st.invites.iter().find(|i| i.id.to_string() == s);
    by_id
        .or_else(|| (st.invites.iter()).find(|i| i.name.as_deref() == Some(s)))
        .with_context(|| format!("no invite {s} (see `retail server status`)"))
}

fn invite_name(i: &ServerInvite) -> String {
    match &i.name {
        Some(n) => format!("the invite '{n}'"),
        None => format!("invite {}", i.id),
    }
}

/// What to do besides taking a device out of groups, if the invite it joined
/// with would let it back in: it was `n`, and is in `chosen` from now on
pub fn way_back(st: &ServerStatus, n: &ServerNode, chosen: &[i64], now: i64) -> Option<String> {
    let i = (st.invites.iter()).find(|i| Some(i.id) == n.invite_id)?;
    let lost: Vec<i64> = (n.groups.iter().copied())
        .filter(|g| i.groups.contains(g) && !chosen.contains(g))
        .collect();
    (i.reusable && i.usable(now) && !lost.is_empty()).then(|| {
        format!(
            "It joined with {}, which still adds devices to {}. To keep it out, change that invite's groups too (`retail server groups invite {id} …`), or expire it (`retail server revoke {id}`).",
            invite_name(i),
            names(&st.groups, &lost),
            id = i.id
        )
    })
}

/// The invite that keeps a group from being deleted: it would have none left
fn needed_by(st: &ServerStatus, id: i64, now: i64) -> Option<&ServerInvite> {
    st.invites
        .iter()
        .find(|i| i.groups == [id] && i.usable(now))
}

/// Something to know before devices go in the groups `ids`, and whether it is
/// a warning
pub fn note(all: &[Group], ids: &[i64]) -> Option<(&'static str, bool)> {
    if ids.contains(&MINE) {
        return Some((FULL_ACCESS, true));
    }
    let mut chosen = all.iter().filter(|g| ids.contains(&g.id)).peekable();
    (chosen.peek().is_some() && chosen.all(|g| g.reach.none())).then_some((NO_REACH, false))
}

/// Where new devices go, said with an invite's code
pub fn joining(st: &ServerStatus, ids: &[i64]) -> String {
    let names = names(&st.groups, ids);
    format!("New devices that join with it go in: {names}")
}

/// The name that tells a device from others of the same hostname
pub fn device(n: &ServerNode) -> &str {
    match n.dns_name.split('.').next() {
        Some(label) if !label.is_empty() => label,
        _ => &n.hostname,
    }
}

fn members(st: &ServerStatus, id: i64) -> String {
    let names: Vec<_> = (st.nodes.iter())
        .filter(|n| n.groups.contains(&id))
        .map(device)
        .collect();
    if names.is_empty() {
        "none".into()
    } else {
        names.join(", ")
    }
}

/// The devices a group reaches, in words; `None` for none
fn reach(st: &ServerStatus, g: &Group) -> Option<String> {
    if g.reach.all {
        return Some("every device".into());
    }
    let groups = st.groups.iter().filter(|o| g.reach.groups.contains(&o.id));
    let nodes = st.nodes.iter().filter(|n| g.reach.nodes.contains(&n.id));
    let groups = groups.map(|o| format!("devices in {}", name(o)));
    let all: Vec<_> = groups.chain(nodes.map(|n| device(n).to_string())).collect();
    (!all.is_empty()).then(|| all.join(", "))
}

/// Networks behind the devices a group reaches: who may connect to a device
/// gets to them, too. None for the device `of` itself; `None` for none.
fn networks(st: &ServerStatus, g: &Group, of: Option<i64>) -> Option<String> {
    let reached = (st.nodes.iter()).filter(|n| Some(n.id) != of && g.reach.covers(n.id, &n.groups));
    let all: Vec<_> = reached
        .flat_map(|n| (n.approved_routes.iter()).map(|net| format!("{net} through {}", device(n))))
        .collect();
    (!all.is_empty()).then(|| all.join(", "))
}

/// What a group allows, in a line for choosing one: short, as a terminal of
/// 80 columns cuts off the rest
pub fn allows(st: &ServerStatus, g: &Group) -> String {
    let Some(r) = reach(st, g) else {
        return "reaches no device yet".into();
    };
    let files = if g.files { "; files" } else { "" };
    let ssh = if g.ssh { "; terminals (SSH)" } else { "" };
    let exit = if g.exit_node { "; exit nodes" } else { "" };
    format!("reaches {r}{files}{ssh}{exit}")
}

fn describe(st: &ServerStatus, g: &Group) -> String {
    let on = |b| if b { "on" } else { "off" };
    let networks = networks(st, g, None).map(|n| format!("  networks:  {n}\n"));
    format!(
        "{} (id {})\n  devices:   {}\n  reach:     {}\n{}  files:     {}\n  ssh:       {}\n  exit node: {}\n",
        name(g),
        g.id,
        members(st, g.id),
        reach(st, g).unwrap_or_else(|| "none yet".into()),
        networks.unwrap_or_default(),
        on(g.files),
        on(g.ssh),
        on(g.exit_node)
    )
}

fn list(st: &ServerStatus) -> String {
    let mut out: Vec<_> = st.groups.iter().map(|g| describe(st, g)).collect();
    let alone: Vec<_> = (st.nodes.iter())
        .filter(|n| n.groups.is_empty())
        .map(device)
        .collect();
    if !alone.is_empty() {
        out.push(format!(
            "In no group, so they can only answer others: {}\n",
            alone.join(", ")
        ));
    }
    if st.acl.is_some() {
        out.push(format!("{RULES}\n"));
    }
    out.join("\n")
}

/// What a device may do, and from which of its groups
fn may(st: &ServerStatus, n: &ServerNode) -> String {
    let (device, id) = (device(n), n.id);
    if n.groups.is_empty() {
        return format!("{device} (id {id}) is in no group: it can only answer others\n");
    }
    let from = |allows: &dyn Fn(&Group) -> Option<String>| {
        let mut out = Vec::new();
        for g in (st.groups.iter()).filter(|g| n.groups.contains(&g.id)) {
            let Some(what) = allows(g) else { continue };
            let what = format!("{what} (from {})", name(g));
            // Every device is all there is to say
            if g.reach.all {
                return Some(what);
            }
            out.push(what);
        }
        (!out.is_empty()).then(|| out.join("; "))
    };
    let devices = |allowed: fn(&Group) -> bool| {
        from(&|g| reach(st, g).filter(|_| allowed(g))).unwrap_or_else(|| "no device".into())
    };
    let mut out = format!(
        "{device} (id {id}) is in: {}\n  may connect to:       {}\n",
        names(&st.groups, &n.groups),
        devices(|_| true)
    );
    if n.wireguard {
        out.push_str(
            "  The WireGuard app does nothing else: no files, terminals, exit nodes or networks\n",
        );
    } else {
        if let Some(nets) = from(&|g| networks(st, g, Some(id))) {
            out.push_str(&format!("  may reach networks:   {nets}\n"));
        }
        out.push_str(&format!(
            "  may send files to:    {}\n  may open SSH on:      {}\n  may use as exit node: {}\n",
            devices(|g| g.files),
            devices(|g| g.ssh),
            devices(|g| g.exit_node)
        ));
    }
    if st.acl.is_some() {
        out.push_str(&format!("{RULES}\n"));
    }
    out
}

fn deletion(st: &ServerStatus, g: &Group) -> String {
    format!(
        "Deletes the group '{}' for good. Devices that lose what it allows: {}",
        g.name,
        members(st, g.id)
    )
}

/// Columns a text takes in a terminal, where Korean letters take two
pub fn width(s: &str) -> usize {
    Line::raw(s).width()
}

/// `s` filled up to `to` columns
pub fn pad(s: &str, to: usize) -> String {
    format!("{s}{}", " ".repeat(to.saturating_sub(width(s))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> ServerStatus {
        let node = |id: i64, hostname: &str, groups: &[i64]| {
            serde_json::json!({
                "id": id, "hostname": hostname, "dns_name": format!("{hostname}.retail.internal"),
                "os": "linux", "ip": format!("100.64.0.{id}"), "online": true, "exit_node": false,
                "groups": groups,
            })
        };
        let invite = |id: i64, used: bool, groups: &[i64]| {
            serde_json::json!({
                "id": id, "reusable": false, "used": used, "expires_at": 100, "created_at": 0,
                "groups": groups,
            })
        };
        let games = Group {
            id: 10,
            name: "게임 친구".into(),
            reach: Reach {
                groups: vec![GUESTS],
                nodes: vec![3],
                all: false,
            },
            files: true,
            exit_node: false,
            ssh: false,
        };
        let mut st = ServerStatus {
            running: true,
            groups: Group::defaults(),
            ..Default::default()
        };
        st.groups.push(games);
        for n in [
            node(3, "nas", &[MINE]),
            node(4, "pc-kim", &[GUESTS, 10]),
            node(5, "guests", &[]),
        ] {
            st.nodes.push(serde_json::from_value(n).unwrap());
        }
        for i in [
            invite(6, true, &[10]),
            invite(7, false, &[GUESTS]),
            invite(8, false, &[GUESTS, 10]),
        ] {
            st.invites.push(serde_json::from_value(i).unwrap());
        }
        st
    }

    fn typed(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn groups_are_found_by_what_people_type() {
        let all = sample().groups;
        let find = |s: &[&str]| find_groups(&all, &typed(s));
        assert_eq!(find(&["mine"]).unwrap(), [MINE]);
        assert_eq!(find(&["my DEVICES", "1"]).unwrap(), [MINE]);
        assert_eq!(
            find(&["Guests, 게임 친구", "10"]).unwrap(),
            [GUESTS, 10],
            "commas, spaces and repeats"
        );
        assert!(find(&[""]).is_err() && find(&[" ,"]).is_err());
        let e = find(&["guests,office"]).unwrap_err().to_string();
        assert!(
            e.contains("office") && e.contains("mine, guests, 게임 친구"),
            "{e}"
        );
        // One that took the name of a built-in group is not mistaken for it
        let mut twice = all.clone();
        twice.push(Group {
            id: 11,
            name: "my devices".into(),
            ..Default::default()
        });
        assert!(find_group(&twice, "My devices").is_err());
        assert_eq!(find_group(&twice, "11").unwrap().id, 11);
    }

    #[test]
    fn reach_tells_devices_from_groups() {
        let st = sample();
        let reach = |s: &[&str]| parse_reach(&st, &typed(s));
        assert!(reach(&["all"]).unwrap().all);
        assert!(reach(&["none"]).unwrap().none());
        let r = reach(&["nas,게임 친구", "mine", "4"]).unwrap();
        assert_eq!((r.nodes, r.groups), (vec![3, 4], vec![10, MINE]));
        assert!(reach(&["guests"]).is_err(), "a device has that name too");
        assert_eq!(reach(&["group:guests"]).unwrap().groups, [GUESTS]);
        assert_eq!(reach(&["5"]).unwrap().nodes, [5]);
        // The number of a group is no device's
        assert!(reach(&["10"]).is_err());
        assert!(reach(&["all", "nas"]).is_err() && reach(&[","]).is_err());
        let mut twice = sample();
        for (n, label) in twice.nodes.iter_mut().zip(["pc-2", "pc-3"]) {
            n.hostname = "pc".into();
            n.dns_name = format!("{label}.retail.internal");
        }
        let e = parse_reach(&twice, &typed(&["pc"])).unwrap_err();
        assert!(e.to_string().contains("several devices"), "{e}");
    }

    #[test]
    fn who_reaches_a_router_reaches_its_networks() {
        let mut st = sample();
        assert!(!list(&st).contains("networks") && !may(&st, &st.nodes[1]).contains("networks"));
        st.nodes[0].approved_routes = vec!["192.168.1.0/24".parse().unwrap()];
        let text = describe(&st, &st.groups[2]);
        assert!(
            text.contains("\n  networks:  192.168.1.0/24 through nas\n"),
            "{text}"
        );
        assert!(!describe(&st, &st.groups[1]).contains("networks"));
        let text = may(&st, &st.nodes[1]);
        assert!(
            text.contains(
                "\n  may reach networks:   192.168.1.0/24 through nas (from 게임 친구)\n"
            ),
            "{text}"
        );
        let mut phone = st.nodes[1].clone();
        phone.wireguard = true;
        let text = may(&st, &phone);
        assert!(
            !text.contains("may reach") && !text.contains("may send"),
            "{text}"
        );
        // In a group that reaches every device, but the network is its own
        assert!(!may(&st, &st.nodes[0]).contains("networks"));
        // Reached as one of a group's devices
        st.groups[2].reach = parse_reach(&st, &typed(&["mine"])).unwrap();
        assert!(describe(&st, &st.groups[2]).contains("through nas"));
    }

    #[test]
    fn an_invite_still_open_is_a_way_back() {
        let mut st = sample();
        let mut n = st.nodes[1].clone();
        st.invites[2].reusable = true;
        let note = |st: &ServerStatus, n: &ServerNode, chosen: &[i64]| way_back(st, n, chosen, 50);
        assert_eq!(note(&st, &n, &[]), None, "joined with another");
        n.invite_id = Some(8);
        let text = note(&st, &n, &[GUESTS]).unwrap();
        assert!(
            text.contains("with invite 8,") && text.contains("devices to 게임 친구."),
            "{text}"
        );
        assert_eq!(note(&st, &n, &[10, GUESTS, MINE]), None, "it left none");
        assert_eq!(way_back(&st, &n, &[], 200), None, "expired");
        st.invites[2].reusable = false;
        assert_eq!(note(&st, &n, &[]), None, "for one device only");
    }

    #[test]
    fn says_what_a_device_may_do_and_why() {
        let mut st = sample();
        assert_eq!(
            may(&st, &st.nodes[1]),
            "pc-kim (id 4) is in: Guests, 게임 친구\n  \
             may connect to:       devices in Guests, nas (from 게임 친구)\n  \
             may send files to:    devices in Guests, nas (from 게임 친구)\n  \
             may open SSH on:      no device\n  \
             may use as exit node: no device\n"
        );
        st.nodes[1].groups.push(MINE);
        let text = may(&st, &st.nodes[1]);
        assert_eq!(text.matches("every device (from My devices)").count(), 4);
        assert!(may(&st, &st.nodes[2]).contains("in no group"));
        let text = list(&st);
        assert!(text.contains("Guests (id 2)\n  devices:   pc-kim\n  reach:     none yet\n"));
        assert!(text.contains("only answer others: guests\n") && !text.contains("rules"));
        st.acl = Some(Default::default());
        assert!(list(&st).contains("Access rules are on"));
    }

    #[test]
    fn warns_of_full_access_and_of_none() {
        let st = sample();
        let note = |ids: &[i64]| note(&st.groups, ids);
        assert_eq!(note(&[GUESTS, MINE]), Some((FULL_ACCESS, true)));
        assert_eq!(note(&[GUESTS]), Some((NO_REACH, false)));
        assert_eq!(note(&[GUESTS, 10]), None);
        assert_eq!(note(&[]), None);
        assert_eq!(
            allows(&st, &st.groups[0]),
            "reaches every device; files; terminals (SSH); exit nodes"
        );
        assert_eq!(allows(&st, &st.groups[1]), "reaches no device yet");
    }

    #[test]
    fn a_used_or_old_invite_does_not_hold_a_group() {
        let mut st = sample();
        assert!(needed_by(&st, 10, 50).is_none());
        assert_eq!(needed_by(&st, GUESTS, 50).map(|i| i.id), Some(7));
        assert!(needed_by(&st, GUESTS, 200).is_none());
        st.invites[1].name = Some("Family".into());
        assert_eq!(find_invite(&st, "Family").unwrap().id, 7);
        assert_eq!(find_invite(&st, "8").unwrap().id, 8);
        assert!(find_invite(&st, "9").is_err());
    }

    #[test]
    fn wide_letters_line_up() {
        assert_eq!(pad("친구", 6), "친구  ");
        assert_eq!(pad("nas", 2), "nas");
    }
}
