//! What a status says, in words and in the user's language.

use retail_proto::api::{BackendState, FailReason, PathReason, PeerStatus, StatusResponse};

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
            "This network may be blocking VPN connections",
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
        _ => trf("{n} h ago", &[("n", &(secs / 3600))]),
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
