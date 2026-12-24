//! The network hosted on this device, for the windows that manage it: its
//! state in words, and what the local API does for it.

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use retail_proto::api::{
    AuditEntry, RouterState, ServerInvite, ServerNode, ServerNotice, ServerStatus, StatusResponse,
    WireguardReach,
};

use crate::groups::Value;
use crate::i18n::{tr, trf};
use crate::local::{Stream, api_error, call};
use crate::words::Tone;

/// Systems an installer can be made for: (`<os>-<arch>`, label)
pub const CLIENTS: [(&str, &str); 5] = [
    ("windows-x86_64", "Windows"),
    ("linux-x86_64", "Linux"),
    ("linux-aarch64", "Linux ARM64"),
    ("macos-aarch64", "macOS (Apple silicon)"),
    ("macos-x86_64", "macOS (Intel)"),
];

/// One line about the server
pub struct Fact {
    pub label: &'static str,
    pub value: String,
    /// `Good` is nothing special
    pub tone: Tone,
}

impl Fact {
    fn new(label: &'static str, value: impl Into<String>, tone: Tone) -> Self {
        let value = value.into();
        Fact { label, value, tone }
    }
}

/// Where the server is reached and through what, but for the internet tunnel
pub fn facts(s: &ServerStatus) -> Vec<Fact> {
    let tunnelled = s.tunnel.as_ref().is_some_and(|t| t.url.is_some());
    let mut rows = vec![match &s.public {
        Some(p) => Fact::new(tr("Address"), p, Tone::Good),
        None if tunnelled => {
            Fact::new(tr("Address"), tr("Through the internet tunnel"), Tone::Good)
        }
        None => Fact::new(
            tr("Address"),
            tr("Not reachable from other networks"),
            Tone::Fair,
        ),
    }];
    if let Some(lan) = s.lan.first() {
        rows.push(Fact::new(tr("This network"), lan, Tone::Good));
    }
    match &s.router {
        Some(RouterState::Opened {
            method,
            tcp,
            udp,
            alt,
            wg,
        }) => {
            let (tcp, udp) = (tcp_ports(*tcp, *alt), tcp_ports(*udp, *wg));
            let opened = trf(
                "Opened with {method} (TCP {tcp}, UDP {udp})",
                &[("method", method), ("tcp", &tcp), ("udp", &udp)],
            );
            rows.push(Fact::new(tr("Router ports"), opened, Tone::Good));
        }
        Some(RouterState::Unavailable) => rows.push(Fact::new(
            tr("Router ports"),
            tr("Could not open automatically"),
            Tone::Fair,
        )),
        None => {}
    }
    if let Some(site) = &s.reality {
        let on = trf("On · looks like {site}", &[("site", site)]);
        rows.push(Fact::new("REALITY", on, Tone::Good));
    }
    if let Some(helper) = &s.helper {
        let (state, tone) = if s.helper_linked {
            (tr("Connected"), Tone::Good)
        } else {
            (tr("Not connected"), Tone::Fair)
        };
        rows.push(Fact::new(
            tr("Helper node"),
            format!("{helper} · {state}"),
            tone,
        ));
    }
    if !s.fronts.is_empty() {
        rows.push(Fact::new("CDN", s.fronts.join(", "), Tone::Good));
    }
    rows
}

pub fn tunnel(s: &ServerStatus) -> Fact {
    let (value, tone) = match &s.tunnel {
        None => (tr("Off · through Cloudflare, from any network"), Tone::Off),
        Some(t) => match (&t.url, &t.error) {
            (Some(u), _) => (u.trim_start_matches("https://"), Tone::Good),
            (None, Some(e)) => (e.as_str(), Tone::Fair),
            (None, None) => (tr("Starting…"), Tone::Off),
        },
    };
    Fact::new(tr("Internet tunnel"), value, tone)
}

/// The invites to list: named ones first, then one-time ones still open,
/// newest first
pub fn invites(s: &ServerStatus) -> Vec<ServerInvite> {
    let now = unix_now();
    let mut list: Vec<ServerInvite> = s
        .invites
        .iter()
        .filter(|i| i.name.is_some() || i.usable(now))
        .cloned()
        .collect();
    list.sort_by(|a, b| {
        b.name
            .is_some()
            .cmp(&a.name.is_some())
            .then(b.id.cmp(&a.id))
    });
    list
}

/// The devices that joined with an invite
pub fn joined(s: &ServerStatus, invite: i64) -> impl Iterator<Item = &ServerNode> {
    s.nodes.iter().filter(move |n| n.invite_id == Some(invite))
}

/// Names the devices that have yet to hear of a removal
pub fn removal_note(s: &ServerStatus) -> Option<String> {
    let hosts: Vec<_> = s
        .nodes
        .iter()
        .filter(|n| n.removal_pending)
        .map(|n| crate::groups::device(s, n))
        .collect();
    (!hosts.is_empty()).then(|| {
        trf(
            "Not told of the last removal yet: {hosts}. They will be as soon as they reach the server; until then they may still talk to the removed device directly.",
            &[("hosts", &hosts.join(", "))],
        )
    })
}

/// Whether devices can still join with an invite
pub fn usable(i: &ServerInvite) -> bool {
    i.usable(unix_now())
}

pub fn invite_title(i: &ServerInvite) -> String {
    match &i.name {
        Some(n) => n.clone(),
        None if i.reusable => format!("{} #{}", tr("Reusable invite"), i.id),
        None => format!("{} #{}", tr("One-time invite"), i.id),
    }
}

/// How far it was used and how long it lasts
pub fn invite_state(i: &ServerInvite) -> String {
    let joined = trf("{n} joined", &[("n", &i.uses)]);
    let expires = expires(i.expires_at);
    match &i.name {
        Some(_) => format!("{} · {joined} · {expires}", tr("Multi-device")),
        None if i.reusable => format!("{joined} · {expires}"),
        None => format!("{} · {expires}", tr("Not used yet")),
    }
}

/// Under the code of a one-time invite
pub fn one_time_left(expires_at: i64) -> String {
    let hours = ((expires_at - unix_now()).max(0) + 1800) / 3600;
    trf("One-time · expires in {hours} h", &[("hours", &hours)])
}

/// What keeps a phone from connecting from any network, if anything
pub fn phone_reach(r: WireguardReach) -> Option<String> {
    match r {
        WireguardReach::Internet => None,
        WireguardReach::Forward { port } => Some(trf(
            "To connect from other networks, have the router forward UDP port {port} to this device.",
            &[("port", &port)],
        )),
        WireguardReach::LocalOnly => Some(
            tr("This device has no public address, so the phone connects only on the same Wi-Fi.")
                .into(),
        ),
    }
}

/// Host of the server this device uses, unless it is the network hosted here
pub fn other_network(s: &StatusResponse, hosted: &ServerStatus) -> Option<String> {
    let server = s.server.as_deref()?;
    (!hosted.own_in_use && !server.starts_with("https://127.0.0.1:"))
        .then(|| server.split("://").nth(1).unwrap_or(server).to_string())
}

/// Opens the web admin page, signed in
pub fn open_web(addr: SocketAddr) -> Result<(), String> {
    let wait = Duration::from_secs(30);
    let v: serde_json::Value = call(addr, "POST", "/web/login", Some("{}"), wait)?;
    let url = v["url"].as_str().ok_or("malformed response")?;
    // A private page that posts the sign-in, keeping the link off the
    // browser's command line
    let page = retail_proto::local::sign_in_page(url).map_err(|e| e.to_string())?;
    open_browser(&page.display().to_string());
    Ok(())
}

/// Saves the installer of a named invite for `variant` in `dir`
pub fn package(addr: SocketAddr, id: i64, variant: &str, dir: &Path) -> Result<PathBuf, String> {
    crate::manage::At::Here(addr).package(id, variant, dir)
}

/// Saves a backup of the server in the downloads folder
pub fn save_backup(backup: &str) -> Result<PathBuf, String> {
    let (y, m, d) = date(unix_now());
    let name = format!("retail-server-{y}-{m:02}-{d:02}.retail-backup");
    let path = free_name(&downloads_dir(), &name);
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
    open.open(&path)
        .and_then(|mut f| f.write_all(backup.as_bytes()).and_then(|()| f.sync_all()))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

/// The day of a time, in UTC (Howard Hinnant's `civil_from_days`)
fn date(unix: i64) -> (i64, i64, i64) {
    let z = unix.div_euclid(86400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, doy - (153 * mp + 2) / 5 + 1)
}

/// What a device runs, below its name
pub fn system(n: &ServerNode) -> &str {
    match n.os.as_str() {
        "macos" => "macOS",
        "windows" => "Windows",
        "linux" => "Linux",
        "wireguard" => "WireGuard",
        other => other,
    }
}

/// Something about a device or a group, shown once its row is opened
#[derive(Debug, PartialEq)]
pub struct Detail {
    pub label: &'static str,
    pub value: Value,
    /// Wants the administrator's attention
    pub warns: bool,
}

/// All there is to know about a device besides what its row says
pub fn about(s: &ServerStatus, n: &ServerNode) -> Vec<Detail> {
    let mut details = Vec::new();
    let mut add = |label, value, warns| {
        let empty = match &value {
            Value::Text(t) => t.is_empty(),
            Value::List(l) => l.is_empty(),
        };
        if !empty {
            details.push(Detail {
                label: tr(label),
                value,
                warns,
            });
        }
    };
    let groups = crate::groups::list(&s.groups, &n.groups);
    let groups = if groups.is_empty() {
        Value::Text(tr("No group").into())
    } else {
        Value::List(groups)
    };
    add("Groups", groups, false);
    let roles = [
        (s.own == Some(n.id), "Runs the server"),
        (n.exit_node, "Exit node"),
        (s.helper_device == Some(n.id), "Helper node"),
        (s.admins.contains(&n.id), "Can manage"),
    ];
    let roles = (roles.iter())
        .filter(|(on, _)| *on)
        .map(|(_, role)| tr(role).into());
    add("Role", Value::List(roles.collect()), false);
    if let Some(host) = cut_off(s, n) {
        let text = "Allowed to manage, but none of its groups lets it connect to {host}.";
        add("Role", Value::Text(trf(text, &[("host", &host)])), true);
    }
    let tags = n.tags.iter().map(|t| format!("#{t}")).collect();
    add("Tags", Value::List(tags), false);
    let live = (n.advertised_routes.iter())
        .filter(|r| n.approved_routes.contains(r))
        .map(ToString::to_string);
    add("Routes", Value::List(live.collect()), false);
    add("Waiting for approval", Value::List(waiting(n)), true);
    add(
        "Name on the network",
        Value::Text(n.dns_name.clone()),
        false,
    );
    let key = key_state(n).unwrap_or_default();
    add("Key", Value::Text(key), n.expired);
    details
}

/// What wants attention about a device, in a few words for its row
pub fn attention(s: &ServerStatus, n: &ServerNode) -> Option<&'static str> {
    if !waiting(n).is_empty() {
        Some(tr("Routes to approve"))
    } else {
        cut_off(s, n).map(|_| tr("Can't manage yet"))
    }
}

/// The hosting device, if this one may manage the network but not reach it
fn cut_off(s: &ServerStatus, n: &ServerNode) -> Option<String> {
    (s.admins.contains(&n.id))
        .then(|| kept_from(s, n))
        .flatten()
}

/// Whether to say on the row itself how long the key lasts
pub fn key_soon(n: &ServerNode) -> bool {
    n.expired || n.expires_at.is_some_and(|t| t - unix_now() < 7 * 24 * 3600)
}

/// Networks a device offers to route that wait for approval
pub fn waiting(n: &ServerNode) -> Vec<String> {
    (n.advertised_routes.iter())
        .filter(|r| !n.approved_routes.contains(r))
        .map(ToString::to_string)
        .collect()
}

/// What the hosting device is called, if none of a device's groups lets it
/// connect there: it could not manage the network then
pub fn kept_from(s: &ServerStatus, n: &ServerNode) -> Option<String> {
    let host = s.nodes.iter().find(|h| Some(h.id) == s.own)?;
    let mut groups = s.groups.iter().filter(|g| n.groups.contains(&g.id));
    (!groups.any(|g| g.reach.covers(host.id, &host.groups))).then(|| crate::groups::device(s, host))
}

/// When a device's key expires, if it does
pub fn key_state(n: &ServerNode) -> Option<String> {
    if n.expired {
        return Some(tr("Key expired").into());
    }
    let h = ((n.expires_at? - unix_now()).max(0) + 1800) / 3600;
    Some(if h < 48 {
        trf("Key expires in {n} h", &[("n", &h)])
    } else {
        trf("Key expires in {n} d", &[("n", &((h + 12) / 24))])
    })
}

/// A side of an access rule: every device, those with a tag, or one
pub fn selector(s: &ServerStatus, sel: &str) -> String {
    if sel == "*" {
        return tr("Everyone").into();
    }
    if let Some(tag) = sel.strip_prefix("tag:") {
        return format!("#{tag}");
    }
    let id = sel.strip_prefix("id:").and_then(|i| i.parse().ok());
    (s.nodes.iter().find(|n| Some(n.id) == id))
        .map_or_else(|| sel.into(), |n| crate::groups::device(s, n))
}

/// All a rule can name
pub fn selectors(s: &ServerStatus) -> Vec<String> {
    let mut tags: Vec<_> = (s.nodes.iter().flat_map(|n| &n.tags))
        .map(|t| format!("tag:{t}"))
        .collect();
    tags.sort();
    tags.dedup();
    let nodes = s.nodes.iter().map(|n| format!("id:{}", n.id));
    std::iter::once("*".to_string())
        .chain(tags)
        .chain(nodes)
        .collect()
}

/// An entry of the change log: what happened, and to what
pub fn event(e: &AuditEntry) -> (String, String) {
    let what = match e.event.as_str() {
        "acl_changed" => tr("Access rules changed"),
        "device_joined" => tr("Device joined"),
        "device_removed" => tr("Removed a device"),
        "expiry_changed" => tr("Expiry of device keys changed"),
        "group_removed" => tr("Group deleted"),
        "groups_changed" => tr("Groups changed"),
        "helper_device_changed" => tr("Helper node changed"),
        "invite_created" => tr("Invite created"),
        "invite_revoked" => tr("Invite expired by hand"),
        "join_refused" => tr("Refused to join"),
        "key_renewed" => tr("Renewed a key"),
        "mesh_range_changed" => tr("Address range changed"),
        "routes_approved" => tr("Approved routes"),
        "server_started" => tr("Server opened"),
        "server_stopped" => tr("Server closed"),
        "tags_changed" => tr("Tags changed"),
        other => return (other.into(), detail(e)),
    };
    (what.into(), detail(e))
}

fn detail(e: &AuditEntry) -> String {
    let node = match (&e.name, e.node) {
        (Some(n), _) => Some(n.clone()),
        (None, id) => id.map(|id| format!("#{id}")),
    };
    let invite = e.invite.map(|i| format!("{} #{i}", tr("Invite")));
    let parts: Vec<String> = [node, invite, e.detail.clone()]
        .into_iter()
        .flatten()
        .collect();
    parts.join(" · ")
}

/// How long ago something was
pub fn ago(at: i64) -> String {
    let m = (unix_now() - at).max(0) / 60;
    match m {
        0 => tr("just now").into(),
        1..60 => trf("{n} min ago", &[("n", &m)]),
        60..1440 => trf("{n} h ago", &[("n", &(m / 60))]),
        _ => trf("{n} d ago", &[("n", &(m / 1440))]),
    }
}

/// Said once an installer is saved
pub fn saved_note(path: &Path) -> String {
    let file = path.file_name().unwrap_or_default().to_string_lossy();
    let dir = path.parent().unwrap_or(path).display();
    trf(
        "Saved {file} in {dir}. Send it to the person joining; running it is all they do.",
        &[("file", &file), ("dir", &dir)],
    )
}

/// The same wording as the web admin page
pub fn notice_text(n: &ServerNotice) -> String {
    match n {
        ServerNotice::Cgnat { router_ip } => trf(
            "The router's external address ({router_ip}) is private (CGNAT), so devices on other networks can't reach this server directly. Pick a device they can reach and choose \"Use as helper node\" in its ⋯ menu. Devices on the same network can join as they are.",
            &[("router_ip", router_ip)],
        ),
        ServerNotice::ForwardPorts { tcp, udp, alt, wg } => trf(
            "The router did not open ports automatically. For devices on other networks to connect, forward TCP {tcp} and UDP {udp} to this computer on the router, or set a domain.",
            &[
                ("tcp", &tcp_ports(*tcp, *alt)),
                ("udp", &tcp_ports(*udp, *wg)),
            ],
        ),
    }
}

/// `443` or `443, 24581`: the server port and the second one
fn tcp_ports(tcp: u16, alt: Option<u16>) -> String {
    match alt {
        Some(a) => format!("{tcp}, {a}"),
        None => tcp.to_string(),
    }
}

fn expires(at: i64) -> String {
    if at >= i64::MAX / 2 {
        return tr("Never expires").into();
    }
    let h = (at - unix_now()) as f64 / 3600.0;
    match h.round() as i64 {
        ..=0 => tr("Expired").into(),
        h @ 1..48 => trf("Expires in {n} h", &[("n", &h)]),
        h => trf("Expires in {n} d", &[("n", &((h + 12) / 24))]),
    }
}

pub fn last_seen(at: Option<i64>) -> String {
    let Some(at) = at else {
        return tr("Never connected").into();
    };
    let m = (unix_now() - at).max(0) / 60;
    match m {
        0 => tr("Seen just now").into(),
        1..60 => trf("Seen {n} min ago", &[("n", &m)]),
        60..1440 => trf("Seen {n} h ago", &[("n", &(m / 60))]),
        _ => trf("Seen {n} d ago", &[("n", &(m / 1440))]),
    }
}

pub(crate) fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Saves the answer to a request in `dir` under the name it gives, streaming
/// (installers are tens of MiB)
pub(crate) fn save_answer(mut s: Box<dyn Stream>, dir: &Path) -> Result<PathBuf, String> {
    // The head, byte by byte up to the blank line
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if s.read(&mut byte).map_err(|e| e.to_string())? == 0 || head.len() > 16 * 1024 {
            return Err("malformed response".into());
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).to_string();
    let code: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or("malformed status line")?;
    if !(200..300).contains(&code) {
        let mut body = Vec::new();
        s.take(1 << 16).read_to_end(&mut body).ok();
        return Err(api_error(&body, code));
    }
    let name = head
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("content-disposition:"))
        .and_then(|l| l.split("filename=\"").nth(1))
        .and_then(|r| r.split('"').next())
        .filter(|n| retail_proto::package::safe_name(n))
        .unwrap_or("retail-installer")
        .to_string();
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let dest = free_name(dir, &name);
    let tmp = dest.with_extension("part");
    let mut out = std::fs::File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::io::copy(&mut s, &mut out).map_err(|e| e.to_string())?;
    drop(out);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
    }
    std::fs::rename(&tmp, &dest).map_err(|e| e.to_string())?;
    Ok(dest)
}

/// `name` in `dir`, or `name (2)` and so on if taken
fn free_name(dir: &Path, name: &str) -> PathBuf {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) => (s.to_string(), format!(".{e}")),
        None => (name.to_string(), String::new()),
    };
    (1..)
        .map(|i| {
            if i == 1 {
                dir.join(name)
            } else {
                dir.join(format!("{stem} ({i}){ext}"))
            }
        })
        .find(|p| !p.exists())
        .unwrap_or_else(|| dir.join(name))
}

/// The user's downloads folder, or the home folder
pub fn downloads_dir() -> PathBuf {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let d = home.join("Downloads");
    if d.is_dir() { d } else { home }
}

/// Shows `file` selected in the system's file manager
pub fn reveal(file: &Path) {
    let mut cmd = if cfg!(windows) {
        let mut c = std::process::Command::new("explorer");
        c.arg(format!("/select,{}", file.display()));
        c
    } else if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("open");
        c.arg("-R").arg(file);
        c
    } else {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(file.parent().unwrap_or(file));
        c
    };
    let _ = cmd
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Opens `url` in the default browser
pub(crate) fn open_browser(url: &str) {
    let mut cmd = if cfg!(windows) {
        let mut c = std::process::Command::new("rundll32");
        c.args(["url.dll,FileProtocolHandler", url]);
        c
    } else if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    } else {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };
    let _ = cmd
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invite(id: i64, name: Option<&str>, used: bool, expires_at: i64) -> ServerInvite {
        ServerInvite {
            id,
            reusable: name.is_some(),
            used,
            expires_at,
            created_at: 0,
            name: name.map(Into::into),
            uses: 0,
            groups: vec![retail_proto::group::GUESTS],
        }
    }

    #[test]
    fn invites_that_can_be_used_are_listed_named_ones_first() {
        let later = unix_now() + 3600;
        let s = ServerStatus {
            invites: vec![
                invite(1, Some("family"), true, i64::MAX),
                invite(2, None, false, later),
                invite(3, None, true, later),
                invite(4, None, false, 1),
                invite(5, None, false, later),
            ],
            ..Default::default()
        };
        let ids: Vec<i64> = invites(&s).iter().map(|i| i.id).collect();
        assert_eq!(ids, [1, 5, 2]);
    }

    #[test]
    fn days_are_right() {
        assert_eq!(date(0), (1970, 1, 1));
        assert_eq!(date(951_782_400), (2000, 2, 29));
        assert_eq!(date(1_798_761_599), (2026, 12, 31));
    }

    #[test]
    fn a_device_says_what_it_does() {
        let _language = crate::i18n::tests::LANGUAGE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::i18n::set(crate::i18n::LangPref::En);
        let n = serde_json::json!({"id": 3, "hostname": "nas", "os": "linux", "ip": "100.64.0.3",
            "online": true, "exit_node": false, "last_seen": null, "tags": ["home"],
            "advertised_routes": ["192.168.1.0/24", "10.0.0.0/8"],
            "approved_routes": ["192.168.1.0/24"], "expires_at": unix_now() + 72 * 3600});
        let s = ServerStatus {
            nodes: vec![serde_json::from_value(n).unwrap()],
            admins: vec![3],
            helper_device: Some(3),
            ..Default::default()
        };
        let n = &s.nodes[0];
        let list = |of: &[&str]| Value::List(of.iter().map(ToString::to_string).collect());
        let said: Vec<_> = (about(&s, n).into_iter())
            .map(|d| (d.label, d.value, d.warns))
            .collect();
        assert_eq!(
            said,
            [
                ("Groups", Value::Text("No group".into()), false),
                ("Role", list(&["Helper node", "Can manage"]), false),
                ("Tags", list(&["#home"]), false),
                ("Routes", list(&["192.168.1.0/24"]), false),
                ("Waiting for approval", list(&["10.0.0.0/8"]), true),
                ("Key", Value::Text("Key expires in 3 d".into()), false),
            ]
        );
        assert_eq!((system(n), key_soon(n)), ("Linux", true));
        assert_eq!(attention(&s, n), Some("Routes to approve"));
        assert_eq!(key_state(n).unwrap(), "Key expires in 3 d");
        assert_eq!(selectors(&s), ["*", "tag:home", "id:3"]);
        assert_eq!(
            ["*", "tag:home", "id:3", "id:9"].map(|x| selector(&s, x)),
            ["Everyone", "#home", "nas", "id:9"]
        );
    }

    #[test]
    fn a_saved_installer_never_replaces_a_file() {
        let dir = std::env::temp_dir().join(format!("retail-free-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(free_name(&dir, "a.exe"), dir.join("a.exe"));
        std::fs::write(dir.join("a.exe"), "").unwrap();
        assert_eq!(free_name(&dir, "a.exe"), dir.join("a (2).exe"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
