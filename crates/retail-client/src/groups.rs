//! Groups of devices (`retail_proto::group`) in words, for whoever manages the
//! server: names, what being in one allows, and what to mind before putting a
//! device in one.

use std::time::Duration;

use retail_proto::api::{GroupsRequest, ServerNode, ServerStatus};
use retail_proto::group::{GUESTS, Group, MINE, Reach, merged_ids};

use crate::i18n::{tr, trf};
use crate::manage::At;

pub fn name(g: &Group) -> String {
    match g.id {
        MINE => tr("My devices").into(),
        GUESTS => tr("Guests").into(),
        _ => g.name.clone(),
    }
}

/// The groups `ids`, by name, in the order the server lists them. Empty for
/// none.
pub fn names(all: &[Group], ids: &[i64]) -> String {
    list(all, ids).join(", ")
}

/// The same, one by one
pub fn list(all: &[Group], ids: &[i64]) -> Vec<String> {
    (all.iter().filter(|g| ids.contains(&g.id)).map(name)).collect()
}

/// Something said, or several names: these are shown apart from each other,
/// as a name may hold spaces and commas
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Text(String),
    /// Empty: nothing
    List(Vec<String>),
}

/// `id` put in or taken out of a choice of groups
pub fn toggle(ids: &mut Vec<i64>, id: i64) {
    match ids.iter().position(|x| *x == id) {
        Some(i) => {
            ids.remove(i);
        }
        None => ids.push(id),
    }
}

/// The groups to choose from. A server from before groups has none, and lets
/// whoever joins do everything: to it, every device is one's own.
pub fn all(s: &ServerStatus) -> Vec<Group> {
    if !s.groups.is_empty() {
        return s.groups.clone();
    }
    let mut own = Group::defaults();
    own.retain(|g| g.id == MINE);
    own
}

/// Something to know before a device goes in the groups chosen
#[derive(Debug, Clone, PartialEq)]
pub struct Note {
    pub text: String,
    /// It gives away a lot, rather than being good to know
    pub warning: bool,
}

/// What to say below a choice of groups for new devices
pub fn note(all: &[Group], ids: &[i64]) -> Option<Note> {
    if ids.contains(&MINE) {
        return Some(Note {
            text: tr("'My devices' has full access: every device, sending files, opening terminals, exit nodes. Choose it only for devices you use yourself.").into(),
            warning: true,
        });
    }
    let chosen = || all.iter().filter(|g| ids.contains(&g.id));
    (chosen().next().is_some() && chosen().all(|g| g.reach.none())).then(|| Note {
        text: tr("Devices in this group can't connect to others yet. Choose which ones they may reach under Groups.").into(),
        warning: false,
    })
}

/// What a permission covers, and the groups it comes from
#[derive(Debug, Clone, PartialEq)]
pub struct Permission {
    pub label: &'static str,
    pub what: Value,
    pub from: String,
}

/// What a device is called where its name alone would say which one is meant:
/// by the name it has in the network, if another goes by the same hostname
pub fn device(s: &ServerStatus, n: &ServerNode) -> String {
    let same = |o: &&ServerNode| o.hostname.eq_ignore_ascii_case(&n.hostname);
    match n.dns_name.split('.').next() {
        Some(label) if !label.is_empty() && s.nodes.iter().filter(same).count() > 1 => label.into(),
        _ => n.hostname.clone(),
    }
}

/// What the devices a group reaches are called
pub fn targets(s: &ServerStatus, g: &Group) -> Vec<String> {
    if g.reach.all {
        return vec![tr("Every device").into()];
    }
    let groups = (s.groups.iter()).filter(|o| g.reach.groups.contains(&o.id));
    let nodes = (s.nodes.iter()).filter(|n| g.reach.nodes.contains(&n.id));
    let groups = groups.map(|o| trf("devices in {group}", &[("group", &name(o))]));
    groups.chain(nodes.map(|n| device(s, n))).collect()
}

/// Networks behind the devices these cover, and through which: who may
/// connect to a device gets to them, too. None for the device `of` itself.
fn networks(s: &ServerStatus, reach: &[&Reach], of: Option<i64>) -> Vec<String> {
    let covered = (s.nodes.iter())
        .filter(|n| Some(n.id) != of && reach.iter().any(|r| r.covers(n.id, &n.groups)));
    covered
        .flat_map(|n| (n.approved_routes.iter()).map(|net| format!("{net} ({})", device(s, n))))
        .collect()
}

/// Said where one chooses what a group reaches
pub fn networks_note(s: &ServerStatus, reach: &Reach) -> Option<String> {
    let n = networks(s, &[reach], None);
    (!n.is_empty()).then(|| {
        trf(
            "This includes the networks behind those devices: {networks}",
            &[("networks", &n.join(", "))],
        )
    })
}

/// Everything the groups `ids` allow the device `of` together. The networks
/// come last, and only if there are any.
pub fn permissions(s: &ServerStatus, of: Option<i64>, ids: &[i64]) -> Vec<Permission> {
    let permission = |label, allows: fn(&Group) -> bool| {
        let mut from: Vec<&Group> = (s.groups.iter())
            .filter(|g| ids.contains(&g.id) && allows(g) && !targets(s, g).is_empty())
            .collect();
        // Every device is all there is to say
        if let Some(g) = from.iter().find(|g| g.reach.all) {
            from = vec![*g];
        }
        let mut what: Vec<String> = Vec::new();
        for t in from.iter().flat_map(|g| targets(s, g)) {
            if !what.contains(&t) {
                what.push(t);
            }
        }
        Permission {
            label: tr(label),
            what: Value::List(what),
            from: from.into_iter().map(name).collect::<Vec<_>>().join(", "),
        }
    };
    let connects = permission("Connects to", |_| true);
    // Which is all that the WireGuard app does
    if (s.nodes.iter()).any(|n| Some(n.id) == of && n.wireguard) {
        return vec![connects];
    }
    let mut out = vec![
        connects,
        permission("Sends files to", |g| g.files),
        permission("Opens terminals on", |g| g.ssh),
        permission("Uses the internet through", |g| g.exit_node),
    ];
    // Said once, unless it is as short as saying so
    let all = out[0].what.clone();
    for p in &mut out[1..] {
        if p.what == all && matches!(&all, Value::List(w) if w.len() > 1) {
            p.what = Value::Text(tr("The same devices").into());
        }
    }
    let mut from: Vec<&Group> = (s.groups.iter())
        .filter(|g| ids.contains(&g.id) && !networks(s, &[&g.reach], of).is_empty())
        .collect();
    if let Some(g) = from.iter().find(|g| g.reach.all) {
        from = vec![*g];
    }
    if !from.is_empty() {
        let reach: Vec<&Reach> = from.iter().map(|g| &g.reach).collect();
        out.push(Permission {
            label: tr("Reaches the networks"),
            what: Value::List(networks(s, &reach, of)),
            from: from.into_iter().map(name).collect::<Vec<_>>().join(", "),
        });
    }
    out
}

/// What to do besides taking a device out of a group, if the invite it joined
/// with would let it back in: its choice of groups becomes `chosen`
pub fn way_back(s: &ServerStatus, device: i64, chosen: &[i64]) -> Option<String> {
    let now = crate::server::unix_now();
    let n = s.nodes.iter().find(|n| n.id == device)?;
    let i =
        (s.invites.iter()).find(|i| Some(i.id) == n.invite_id && i.reusable && i.usable(now))?;
    let lost: Vec<i64> = (n.groups.iter().copied())
        .filter(|g| i.groups.contains(g) && !chosen.contains(g))
        .collect();
    (!lost.is_empty()).then(|| {
        trf(
            "It joined with the invite '{name}', which still adds devices to {groups}. To keep it out, change that invite's groups too, or expire it.",
            &[("name", &crate::server::invite_title(i)), ("groups", &names(&s.groups, &lost))],
        )
    })
}

/// Whose groups are changed
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Whose {
    Node(i64),
    Invite(i64),
}

impl Whose {
    /// The groups it has, unless it is gone
    pub fn groups(self, s: &ServerStatus) -> Option<&[i64]> {
        match self {
            Whose::Node(id) => (s.nodes.iter().find(|n| n.id == id)).map(|n| &n.groups[..]),
            Whose::Invite(id) => (s.invites.iter().find(|i| i.id == id)).map(|i| &i.groups[..]),
        }
    }
}

/// The group as it is `now`, but for what was changed in the editor since it
/// was `opened`
fn merged(opened: &Group, mine: &Group, now: &Group) -> Group {
    fn pick<T: PartialEq + Clone>(opened: &T, mine: &T, now: &T) -> T {
        if mine == opened { now } else { mine }.clone()
    }
    Group {
        id: now.id,
        name: pick(&opened.name, &mine.name, &now.name),
        reach: Reach {
            all: pick(&opened.reach.all, &mine.reach.all, &now.reach.all),
            groups: merged_ids(&opened.reach.groups, &mine.reach.groups, &now.reach.groups),
            nodes: merged_ids(&opened.reach.nodes, &mine.reach.nodes, &now.reach.nodes),
        },
        files: pick(&opened.files, &mine.files, &now.files),
        exit_node: pick(&opened.exit_node, &mine.exit_node, &now.exit_node),
        ssh: pick(&opened.ssh, &mine.ssh, &now.ssh),
    }
}

const WAIT: Duration = Duration::from_secs(15);

/// Saves what an editor made of the group it `opened`, which another window
/// or device may have changed since. A new one has the id 0.
pub fn save(at: At, opened: &Group, mine: &Group) -> Result<ServerStatus, String> {
    if mine.id == 0 {
        return at.change("/server/groups", mine, WAIT);
    }
    let s = at.status()?;
    let now = s.groups.iter().find(|g| g.id == mine.id);
    let now = now.ok_or_else(|| tr("It was deleted in the meantime.").to_string())?;
    at.change("/server/groups", &merged(opened, mine, now), WAIT)
}

/// Saves a choice of groups that was `opened` when it was shown
pub fn save_choice(
    at: At,
    whose: Whose,
    opened: &[i64],
    mine: &[i64],
) -> Result<ServerStatus, String> {
    let s = at.status()?;
    let now =
        (whose.groups(&s)).ok_or_else(|| tr("It was deleted in the meantime.").to_string())?;
    let groups = merged_ids(opened, mine, now);
    let path = match whose {
        Whose::Node(id) => format!("/server/nodes/{id}/groups"),
        Whose::Invite(id) => format!("/server/invites/{id}/groups"),
    };
    at.change(&path, &GroupsRequest { groups }, WAIT)
}

/// The invite that keeps a group from being deleted, as devices joining with
/// it would then be in none
pub fn needed_by(s: &ServerStatus, id: i64) -> Option<String> {
    let now = crate::server::unix_now();
    let invite = (s.invites.iter()).find(|i| i.groups == [id] && i.usable(now))?;
    let name = invite.name.clone();
    let name = name.unwrap_or_else(|| tr("One-time invite").into());
    Some(trf(
        "The invite '{name}' adds devices to this group only. Expire it or change its groups first.",
        &[("name", &name)],
    ))
}

pub fn members(s: &ServerStatus, id: i64) -> impl Iterator<Item = &ServerNode> {
    s.nodes.iter().filter(move |n| n.groups.contains(&id))
}

/// Said where groups are managed while access rules narrow what they allow
pub fn rules_note(s: &ServerStatus) -> Option<&'static str> {
    s.acl.is_some().then(|| {
        tr(
            "Access rules are on: a connection also needs a rule that allows it, whatever the groups say.",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn some(names: &[&str]) -> Value {
        Value::List(names.iter().map(ToString::to_string).collect())
    }
    use crate::i18n::{self, LangPref};
    use retail_proto::api::ServerInvite;
    use retail_proto::group::{BUILT_IN_NAMES, Reach};

    #[test]
    fn a_devices_permissions_say_where_they_come_from() {
        let _language = (i18n::tests::LANGUAGE.lock()).unwrap_or_else(|e| e.into_inner());
        i18n::set(LangPref::En);
        let mini = serde_json::json!({
            "id": 7, "hostname": "mac-mini", "os": "macos", "ip": "100.64.0.1", "online": true, "exit_node": false,
        });
        let mut s = ServerStatus {
            nodes: vec![serde_json::from_value(mini).unwrap()],
            ..Default::default()
        };
        s.groups = Group::defaults();
        s.groups.push(Group {
            id: 10,
            name: "Games".into(),
            reach: Reach {
                nodes: vec![7],
                groups: vec![GUESTS],
                all: false,
            },
            ..Default::default()
        });
        let p = permissions(&s, None, &[GUESTS, 10]);
        assert_eq!(p.len(), 4, "no networks to tell of");
        assert_eq!(p[0].what, some(&["devices in Guests", "mac-mini"]));
        assert_eq!(p[0].from, "Games");
        // Guests may send files, but reach no one
        assert!(p[1].what == some(&[]) && p[1].from.is_empty() && p[3].what == some(&[]));
        assert_eq!(p[2].what, some(&[]));
        s.groups[2].ssh = true;
        let p = permissions(&s, None, &[GUESTS, 10]);
        assert_eq!(p[2].label, "Opens terminals on");
        assert_eq!(p[2].what, Value::Text("The same devices".into()));
        assert_eq!(p[2].from, p[0].from);
        let p = permissions(&s, None, &[MINE, 10]);
        assert!(p.iter().all(|p| p.what == some(&["Every device"])));
        assert!(p.iter().all(|p| p.from == "My devices"));

        assert_eq!(names(&s.groups, &[10, MINE]), "My devices, Games");
        assert!(note(&s.groups, &[10, MINE]).unwrap().warning);
        assert!(!note(&s.groups, &[GUESTS]).unwrap().warning);
        assert_eq!(note(&s.groups, &[GUESTS, 10]), None);
        assert_eq!(note(&s.groups, &[]), None);

        // Only an invite that still lets devices in needs its group
        let invite = |used, expires_at| ServerInvite {
            id: 1,
            reusable: false,
            used,
            expires_at,
            created_at: 0,
            name: None,
            uses: 0,
            groups: vec![10],
        };
        s.invites = vec![invite(true, i64::MAX), invite(false, 1)];
        assert_eq!(needed_by(&s, 10), None);
        s.invites.push(invite(false, i64::MAX));
        assert!(needed_by(&s, 10).unwrap().contains("One-time invite"));
    }

    fn node(id: i64, hostname: &str, label: &str, groups: &[i64]) -> ServerNode {
        serde_json::from_value(serde_json::json!({
            "id": id, "hostname": hostname, "os": "linux", "ip": "100.64.0.1", "online": true,
            "exit_node": false, "dns_name": format!("{label}.retail.internal"), "groups": groups,
        }))
        .unwrap()
    }

    #[test]
    fn who_reaches_a_router_reaches_its_networks() {
        let _language = (i18n::tests::LANGUAGE.lock()).unwrap_or_else(|e| e.into_inner());
        i18n::set(LangPref::En);
        let mut s = ServerStatus {
            nodes: vec![
                node(7, "nas", "nas", &[MINE]),
                node(8, "NAS", "nas-1", &[GUESTS]),
            ],
            groups: Group::defaults(),
            ..Default::default()
        };
        s.nodes[0].approved_routes = vec!["192.168.1.0/24".parse().unwrap()];
        s.groups[1].reach.nodes = vec![7, 8];
        // Two of the same hostname are told apart
        let p = permissions(&s, None, &[GUESTS]);
        assert_eq!(p[0].what, some(&["nas", "nas-1"]));
        assert_eq!(p[4].what, some(&["192.168.1.0/24 (nas)"]));
        assert_eq!(p[4].from, "Guests");
        assert!(permissions(&s, Some(7), &[GUESTS]).len() == 4, "its own");
        assert!(permissions(&s, None, &[MINE]).len() == 5);
        s.nodes[1].wireguard = true;
        assert!(permissions(&s, Some(8), &[MINE]).len() == 1);
        assert!(
            networks_note(&s, &s.groups[1].reach)
                .unwrap()
                .ends_with("192.168.1.0/24 (nas)")
        );
        assert_eq!(networks_note(&s, &Reach::default()), None);
        s.nodes.pop();
        s.nodes[0].dns_name = "other.retail.internal".into();
        assert_eq!(device(&s, &s.nodes[0]), "nas", "the only one");
    }

    #[test]
    fn an_invite_still_open_is_a_way_back() {
        let _language = (i18n::tests::LANGUAGE.lock()).unwrap_or_else(|e| e.into_inner());
        i18n::set(LangPref::En);
        let mut s = ServerStatus {
            nodes: vec![node(7, "pc", "pc", &[MINE, GUESTS])],
            groups: Group::defaults(),
            invites: vec![ServerInvite {
                id: 3,
                reusable: true,
                used: false,
                expires_at: i64::MAX,
                created_at: 0,
                name: Some("home".into()),
                uses: 1,
                groups: vec![MINE],
            }],
            ..Default::default()
        };
        assert_eq!(way_back(&s, 7, &[]), None, "joined with another");
        s.nodes[0].invite_id = Some(3);
        let note = way_back(&s, 7, &[GUESTS]).unwrap();
        assert!(
            note.contains("'home'") && note.contains("My devices"),
            "{note}"
        );
        assert_eq!(way_back(&s, 7, &[MINE]), None, "stays in what it adds to");
        s.invites[0].expires_at = 1;
        assert_eq!(way_back(&s, 7, &[GUESTS]), None);
    }

    #[test]
    fn saving_keeps_what_others_changed_meanwhile() {
        let opened = Group {
            id: 10,
            name: "Games".into(),
            files: true,
            ..Default::default()
        };
        let mut mine = opened.clone();
        mine.exit_node = true;
        mine.reach.nodes = vec![7];
        let mut now = opened.clone();
        now.name = "Play".into();
        now.files = false;
        now.ssh = true;
        now.reach.nodes = vec![8];
        let saved = merged(&opened, &mine, &now);
        assert_eq!(
            (saved.name.as_str(), saved.files, saved.exit_node, saved.ssh),
            ("Play", false, true, true)
        );
        assert_eq!(saved.reach.nodes, [8, 7]);
        assert_eq!(merged(&opened, &opened, &now), now);
    }

    #[test]
    fn no_group_can_pose_as_a_built_in_one() {
        let _language = (i18n::tests::LANGUAGE.lock()).unwrap_or_else(|e| e.into_inner());
        for lang in LangPref::ALL {
            i18n::set(lang);
            for g in Group::defaults() {
                let shown = name(&g).to_lowercase();
                assert!(BUILT_IN_NAMES.contains(&shown.as_str()), "{shown}");
            }
        }
        i18n::set(LangPref::En);
    }
}
