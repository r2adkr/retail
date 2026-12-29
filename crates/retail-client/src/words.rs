//! What a status says, in words and in the user's language.

use retail_proto::api::{
    BackendState, FailReason, PathReason, PeerStatus, SshRequest, SshStatus, SshUnavailable,
    StatusResponse, UpdateStage, UpdateStatus,
};

use crate::i18n::{tr, trf};

/// How good what a line says is, for its colour
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Good,
    /// Works, but not at its best, or not yet
    Fair,
    Off,
    Bad,
}

/// This device's connection
pub fn status_line(s: &StatusResponse) -> (&'static str, Tone) {
    match (s.state, s.control_connected) {
        (BackendState::NeedsLogin, _) => (tr("Login needed"), Tone::Fair),
        (BackendState::Stopped, _) => (tr("Disconnected"), Tone::Off),
        (BackendState::Running, _)
            if s.prefs.exit_node.is_some() && s.exit_routes_active == Some(false) =>
        {
            (tr("Exit Node routing failed"), Tone::Bad)
        }
        (BackendState::Running, true) => match exit_in_use(s) {
            Some((_, false)) => (tr("Connected · internet via exit node"), Tone::Good),
            Some((_, true)) => (tr("Exit node offline · internet blocked"), Tone::Bad),
            None => (tr("Connected"), Tone::Good),
        },
        (BackendState::Running, false) => (tr("Connected · can't reach the server"), Tone::Fair),
    }
}

/// How another device is reached
pub fn path_line(s: &StatusResponse, p: &PeerStatus) -> (String, Tone) {
    if p.held {
        return match crate::trust::blocked(s, &p.node_key) {
            true => (tr("Blocked").to_string(), Tone::Off),
            false if p.online => (tr("Not allowed yet").to_string(), Tone::Fair),
            false => (tr("Not allowed yet").to_string(), Tone::Off),
        };
    }
    let relayed = p.path.as_deref() == Some("relay");
    match (p.online, p.endpoint) {
        (_, Some(_)) => (tr("Direct").to_string(), Tone::Good),
        (_, None) if relayed && p.relay_via.is_some() => {
            let via = p.relay_via.as_deref().unwrap_or_default();
            (trf("Via {name}", &[("name", &via)]), Tone::Fair)
        }
        // The relay is the server: down with it
        (_, None) if relayed && !s.control_connected => {
            (tr("Relay unavailable").to_string(), Tone::Fair)
        }
        (_, None) if relayed => (tr("Relay").to_string(), Tone::Fair),
        (true, None) => (tr("Connecting…").to_string(), Tone::Fair),
        (false, None) => (tr("Offline").to_string(), Tone::Off),
    }
}

/// What goes in the red box under the devices: a line, and maybe a hint
pub fn error_text(s: &StatusResponse) -> Option<(String, Option<String>)> {
    if s.key_expired {
        return Some((
            tr("Key expired · ask the admin to renew it").to_string(),
            None,
        ));
    }
    if let Some(p) = s
        .problem
        .as_ref()
        .filter(|_| s.state == BackendState::Running && !s.control_connected)
    {
        return Some(match fail_reason(p.reason) {
            Some((what, hint)) => (what.to_string(), Some(hint.to_string())),
            None => (
                tr("Can't reach the server").to_string(),
                Some(p.detail.clone()),
            ),
        });
    }
    s.last_error.clone().map(|e| (e, None))
}

/// In the same place, as advice rather than an error: another VPN uses the
/// same addresses
pub fn conflict_text(s: &StatusResponse) -> Option<(String, Option<String>)> {
    let c = s.conflict.as_ref()?;
    let program = c.program().unwrap_or_else(|| tr("another VPN").into());
    Some((
        tr("Some devices may be unreachable").to_string(),
        Some(trf("Try pausing {program}.", &[("program", &program)])),
    ))
}

/// Why the server cannot be reached, and what to do: a line each
pub fn fail_reason(r: FailReason) -> Option<(&'static str, &'static str)> {
    let (what, hint) = match r {
        FailReason::Timeout => (
            "No answer from the server",
            "The network may block it, or the server is off",
        ),
        FailReason::Refused => (
            "The server refused the connection",
            "Is retail running on the server's computer?",
        ),
        FailReason::Reset => (
            "The connection was cut on the way",
            "A firewall may have cut it, or the server's address changed",
        ),
        FailReason::Dns => (
            "Could not look up the server's name",
            "Check this device's internet connection",
        ),
        FailReason::Unreachable => ("No route to the server", "Check that this device is online"),
        FailReason::Intercepted => (
            "Something answered in the server's place",
            "A filtering proxy or a Wi-Fi sign-in page",
        ),
        FailReason::Rejected => (
            "The server turned this device away",
            "Ask the administrator for a new invite",
        ),
        FailReason::ProxyAuth => (
            "The network's proxy wants a sign-in",
            "Set one with retail set --proxy",
        ),
        FailReason::ServerError => (
            "The server answered with an error",
            "It may be starting up; retail keeps trying",
        ),
        FailReason::Other => return None,
    };
    Some((tr(what), tr(hint)))
}

/// Under the switch that saves their files without asking: the devices it is
/// about, so that one in the wrong group is noticed
pub fn own_devices(s: &StatusResponse) -> String {
    let own = s.peers.iter().filter(|p| p.own && !p.wireguard);
    let names: Vec<&str> = own.map(|p| p.hostname.as_str()).collect();
    if names.is_empty() {
        return tr("Saved in Downloads without asking.").into();
    }
    few(&names, 2)
}

/// The first `n` of `names`, and how many more there are
pub fn few<T: AsRef<str>>(names: &[T], n: usize) -> String {
    // "+1" is hardly shorter than the last one
    let n = if names.len() == n + 1 { n + 1 } else { n };
    let shown: Vec<&str> = names.iter().take(n).map(AsRef::as_ref).collect();
    match names.len().saturating_sub(n) {
        0 => shown.join(", "),
        more => and_more(&shown.join(", "), more),
    }
}

/// `names` and `n` that are not named; only the latter if `names` is empty
pub fn and_more(names: &str, n: usize) -> String {
    let n = n.to_string();
    trf("{names} and {n} more", &[("names", &names), ("n", &n)])
}

/// At most `n` characters of `text`
pub fn cut(text: &str, n: usize) -> String {
    if text.chars().count() <= n {
        return text.into();
    }
    let start: String = text.chars().take(n - 1).collect();
    format!("{}…", start.trim_end())
}

/// Under the switch for terminals on this device
pub fn ssh(s: &SshStatus) -> String {
    match (s.unavailable, s.on, &s.account) {
        (Some(SshUnavailable::NoSshd), ..) => {
            tr("Install the package openssh-server first.").into()
        }
        (Some(_), ..) => tr("This needs systemd.").into(),
        (None, true, Some(account)) => trf(
            "They open as {account}. New devices are asked about.",
            &[("account", account)],
        ),
        _ => tr("Other devices can then ask for one here.").into(),
    }
}

/// Where a device is, as far as this one can tell by itself: to be
/// translated. Through a relay it could be anywhere.
pub fn place(path: Option<PathReason>) -> Option<&'static str> {
    Some(match path? {
        PathReason::Lan => "same network",
        PathReason::Internet => "another network",
        PathReason::PeerOffline | PathReason::Connecting => return None,
        PathReason::DirectLost
        | PathReason::OneWay
        | PathReason::UdpBlockedHere
        | PathReason::PeerNoAddress
        | PathReason::PunchFailed => "through a relay",
    })
}

/// A device's name, with where it is if that is known
pub fn located(name: &str, path: Option<PathReason>) -> String {
    match place(path) {
        Some(p) => trf(
            "{device} ({place})",
            &[("device", &name), ("place", &tr(p))],
        ),
        None => name.into(),
    }
}

/// What a device that wants a terminal here is told of with. The code, if
/// there is one, is to be shown right after it. `always_own`: the user's own
/// devices are asked about only once.
pub fn terminal_request(r: &SshRequest, always_own: bool) -> String {
    let device = located(&r.name, r.path);
    let text = if r.outdated {
        "{device} wants to open a terminal here, but shows no code to compare, so it cannot be allowed. Update retail on that device first."
    } else if r.renamed {
        "{device} wants to open a terminal here. It has the name of a device you allowed or blocked before, but is a different one. Allow it only if you set it up anew."
    } else {
        "{device} wants to open a terminal on this computer."
    };
    let mut text = trf(text, &[("device", &device)]);
    if always_own && !r.guest && !r.outdated {
        text += " ";
        text += tr("Once allowed, it is not asked about again, as one of your devices.");
    }
    if r.guest {
        text += " ";
        text += tr("It is not one of your own devices.");
    }
    if r.code.is_some() {
        text += "\n";
        let same = "Allow it only if the code on {device} is the same:";
        text += &trf(same, &[("device", &r.name)]);
    }
    text
}

/// The exit node in use (hostname) and whether it is unreachable
pub fn exit_in_use(s: &StatusResponse) -> Option<(String, bool)> {
    let key = s.active_exit_node()?;
    Some(match s.peers.iter().find(|p| p.node_key == key) {
        Some(p) => (p.hostname.clone(), !(p.online && p.exit_node)),
        None => (String::new(), true),
    })
}

/// A length of time in its two largest units
pub fn duration(secs: u64) -> String {
    match secs {
        0..=59 => trf("{n} s", &[("n", &secs)]),
        60..=3599 => trf("{n} min", &[("n", &(secs / 60))]),
        3600..=86_399 => trf(
            "{h} h {m} min",
            &[("h", &(secs / 3600)), ("m", &(secs % 3600 / 60))],
        ),
        _ => trf(
            "{d} d {h} h",
            &[("d", &(secs / 86_400)), ("h", &(secs % 86_400 / 3600))],
        ),
    }
}

pub fn ago(secs: u64) -> String {
    match secs {
        0..=59 => trf("{n} s ago", &[("n", &secs)]),
        60..=3599 => trf("{n} min ago", &[("n", &(secs / 60))]),
        3600..=86_399 => trf("{n} h ago", &[("n", &(secs / 3600))]),
        _ => trf("{n} d ago", &[("n", &(secs / 86_400))]),
    }
}

/// Why this device is reached the way it is
pub fn path_reason(p: &PeerStatus) -> &'static str {
    match p.path_reason {
        Some(PathReason::Lan) => tr("Same local network"),
        Some(PathReason::Internet) => tr("Directly across the internet"),
        Some(PathReason::PeerOffline) => tr("That device is offline"),
        Some(PathReason::Connecting) => tr("Looking for a path…"),
        Some(PathReason::DirectLost) => tr("Direct path went quiet, retrying"),
        Some(PathReason::OneWay) => tr("Its replies don't arrive over UDP"),
        Some(PathReason::UdpBlockedHere) => tr("UDP is blocked on this network"),
        Some(PathReason::PeerNoAddress) => tr("That device has no public address"),
        Some(PathReason::PunchFailed) => tr("A router or firewall blocked direct UDP"),
        // An older retaild gives no reason
        None => "",
    }
}

pub fn bytes(n: u64) -> String {
    // Counted in 1024s, named as people know them (as Windows and Finder's
    // older versions did)
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// A server as people know it: its address without what every one has
pub fn server_label(url: &str) -> String {
    let s = url
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/');
    s.strip_suffix(":443").unwrap_or(s).to_string()
}

/// `YYYY-MM-DD` of a Unix time, in UTC
pub fn date(unix: i64) -> String {
    // Howard Hinnant's civil_from_days
    let z = unix.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Where updates stand: a line, and one more about it
pub fn update(u: &UpdateStatus) -> (String, String, Tone) {
    let latest = u.latest.clone().unwrap_or_default();
    let staged = u.installing.then_some(u.stage).flatten();
    if !u.supported {
        (
            tr("Updates are not available here").to_string(),
            tr("There are no official builds for this system.").to_string(),
            Tone::Off,
        )
    } else if let Some(stage) = staged {
        (
            trf("Installing retail {version}…", &[("version", &latest)]),
            stage_text(stage, u.done_bytes, u.total_bytes),
            Tone::Good,
        )
    } else if u.installing {
        (
            trf("Installing retail {version}…", &[("version", &latest)]),
            tr("retail restarts when it is done.").to_string(),
            Tone::Good,
        )
    } else if u.available {
        (
            trf("retail {version} is available", &[("version", &latest)]),
            trf("You have {version}.", &[("version", &u.current)]),
            Tone::Good,
        )
    } else if let Some(e) = &u.error {
        (
            tr("Could not check for updates").to_string(),
            e.clone(),
            Tone::Bad,
        )
    } else if u.latest.is_some() {
        (
            tr("Up to date").to_string(),
            trf(
                "You have the newest version, {version}.",
                &[("version", &u.current)],
            ),
            Tone::Good,
        )
    } else {
        (
            tr("Updates").to_string(),
            tr("Not checked yet.").to_string(),
            Tone::Good,
        )
    }
}

/// What an installation is doing, in words
pub fn stage_text(stage: UpdateStage, done: u64, total: Option<u64>) -> String {
    let mb = |b: u64| format!("{:.1}", b as f64 / 1_048_576.0);
    match (stage, total) {
        (UpdateStage::Downloading, Some(t)) => trf(
            "Downloading {done} / {total} MB",
            &[("done", &mb(done)), ("total", &mb(t))],
        ),
        (UpdateStage::Downloading, None) => trf("Downloading {done} MB", &[("done", &mb(done))]),
        (UpdateStage::Checking, _) => tr("Checking the download…").into(),
        (UpdateStage::Replacing, _) => tr("Putting the new programs in place…").into(),
        (UpdateStage::Restarting, _) => tr("Restarting…").into(),
    }
}

/// How far along the whole installation is: the download is most of it
pub fn stage_fraction(stage: UpdateStage, done: u64, total: Option<u64>) -> f32 {
    match stage {
        UpdateStage::Downloading => {
            0.05 + 0.75
                * total
                    .filter(|t| *t > 0)
                    .map_or(0.0, |t| done as f32 / t as f32)
        }
        UpdateStage::Checking => 0.85,
        UpdateStage::Replacing => 0.9,
        UpdateStage::Restarting => 0.95,
    }
}

/// A file's name to show: the middle of a long one is left out, so what kind
/// of file it is can be seen in any case
pub fn file_name(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= 64 {
        return name.to_string();
    }
    let (start, end) = (&chars[..40], &chars[chars.len() - 20..]);
    start.iter().chain(&['…']).chain(end).collect()
}

/// What "Smoother streaming" does on this system
pub fn smoother_streaming() -> &'static str {
    if cfg!(target_os = "macos") {
        tr("AirDrop and AirPlay pause during streams, and file transfers make way.")
    } else {
        tr("File transfers make way for streams.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_file_name_keeps_its_ending() {
        assert_eq!(file_name("사진 1.jpg"), "사진 1.jpg");
        let long = format!("photo.jpg{}.exe", " ".repeat(180));
        let shown = file_name(&long);
        assert!(shown.starts_with("photo.jpg ") && shown.ends_with(" .exe"));
        assert_eq!(shown.chars().count(), 61);
        let wide = format!("{}.app", "가".repeat(190));
        assert!(file_name(&wide).ends_with("가.app"));
    }

    #[test]
    fn a_request_says_where_the_device_is() {
        let mut r = SshRequest {
            id: 1,
            node_key: retail_proto::Key([1; 32]),
            name: "laptop".into(),
            renamed: false,
            guest: false,
            path: Some(PathReason::Lan),
            code: Some("7K3 M9P".into()),
            outdated: false,
        };
        assert_eq!(
            terminal_request(&r, false),
            "laptop (same network) wants to open a terminal on this computer.\n\
             Allow it only if the code on laptop is the same:"
        );
        r.path = Some(PathReason::PunchFailed);
        assert!(terminal_request(&r, false).starts_with("laptop (through a relay) wants"));
        // Not known, or let in before: nothing is made up
        (r.path, r.code) = (Some(PathReason::Connecting), None);
        assert_eq!(
            terminal_request(&r, false),
            "laptop wants to open a terminal on this computer."
        );
    }
}
