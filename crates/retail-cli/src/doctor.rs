//! `retail doctor`: what works, what does not and what to do about it, from
//! the daemon's status (and the server's, on a hosting device). It only
//! reads; nothing is changed.

use std::net::IpAddr;

use retail_proto::api::{
    BackendState, FailReason, PathReason, PeerStatus, PortState, RouterState, ServerNotice,
    ServerStatus, StatusResponse,
};
use retail_proto::quality::{self, Grade};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Ok,
    /// Worth knowing, nothing wrong
    Info,
    /// Works, but slower or at risk
    Warn,
    /// Does not work
    Fail,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Check {
    pub level: Level,
    pub what: String,
    pub advice: Option<String>,
}

fn check(level: Level, what: impl Into<String>, advice: Option<&str>) -> Check {
    Check {
        level,
        what: what.into(),
        advice: advice.map(str::to_string),
    }
}

pub fn diagnose(st: &StatusResponse, server: Option<&ServerStatus>, now: i64) -> Vec<Check> {
    let mut out = Vec::new();
    match st.state {
        BackendState::NeedsLogin => {
            // A server that does not join itself (retaild install --server,
            // a VPS) is set up that way on purpose
            out.push(if server.is_some_and(|s| s.running) {
                check(
                    Level::Info,
                    "this device hosts the server without being a member",
                    None,
                )
            } else {
                check(
                    Level::Fail,
                    "this device has not joined a network",
                    Some("join with: retail up --invite <code>"),
                )
            });
            server_checks(&mut out, server);
            return out;
        }
        BackendState::Stopped => {
            out.push(check(
                Level::Fail,
                "disconnected",
                Some("connect with: retail up"),
            ));
            server_checks(&mut out, server);
            return out;
        }
        BackendState::Running => {}
    }

    // The way to the server
    if st.control_connected {
        let via = st.control_via.clone().unwrap_or_else(|| "HTTPS".into());
        let slow = ["tunnel", "poll", "proxy", "CDN", "REALITY"]
            .iter()
            .any(|w| via.contains(w));
        out.push(if slow {
            check(
                Level::Warn,
                format!("connected to the server through {via}"),
                Some("this network blocks the plain way in; devices that need the relay will be slow"),
            )
        } else {
            check(Level::Ok, format!("connected to the server ({via})"), None)
        });
    } else {
        let (what, advice) = match &st.problem {
            Some(p) => (
                format!("cannot reach the server: {}", fail_text(p.reason)),
                Some(fail_advice(p.reason)),
            ),
            None => ("cannot reach the server".to_string(), None),
        };
        out.push(Check {
            level: Level::Fail,
            what,
            advice: advice.map(str::to_string),
        });
    }

    if let Some(c) = &st.conflict {
        out.push(check(
            Level::Fail,
            c.to_string(),
            Some("try pausing that VPN while you use retail, or choose another VPN address range in the server's web settings"),
        ));
    }
    if let Some(e) = &st.last_error {
        out.push(check(Level::Warn, e.clone(), None));
    }

    // This device's key
    if st.key_expired {
        out.push(check(
            Level::Fail,
            "this device's key has expired",
            Some("the server's administrator renews it: retail server renew <device>"),
        ));
    } else if let Some(at) = st.key_expires_at {
        let days = (at - now) / 86_400;
        if days < 7 {
            out.push(check(
                Level::Warn,
                format!("this device's key expires in {} days", days.max(0)),
                Some("ask the server's administrator to renew it before it does"),
            ));
        }
    }

    // Direct connections need a public address
    if let Some(me) = &st.self_node {
        let public: Vec<_> = me.endpoints.iter().filter(|e| is_public(e.ip())).collect();
        if public.is_empty() {
            out.push(check(
                Level::Warn,
                "this device learned no public address",
                Some("UDP to the internet seems blocked here: devices elsewhere reach this one only through the relay"),
            ));
        } else {
            let list: Vec<String> = public.iter().map(|e| e.to_string()).collect();
            out.push(check(
                Level::Ok,
                format!("public address {}", list.join(", ")),
                None,
            ));
        }
    }
    match &st.router_port {
        Some(PortState::Opened { method, port }) => out.push(check(
            Level::Ok,
            format!("router opened UDP {port} for direct connections ({method})"),
            None,
        )),
        Some(PortState::Unavailable { port }) => out.push(check(
            Level::Warn,
            format!("the router did not open UDP {port}"),
            Some("turn on UPnP or NAT-PMP on the router, or forward that port by hand"),
        )),
        None => {}
    }
    if st.prefs.exit_node.is_some() && st.exit_routes_active == Some(false) {
        out.push(check(
            Level::Fail,
            "the chosen exit node is offline: internet traffic is blocked",
            Some("choose another exit node, or stop using one: retail set --exit-node ''"),
        ));
    }

    for p in &st.peers {
        out.push(peer_check(p));
    }
    server_checks(&mut out, server);

    if st.update.available
        && let Some(latest) = &st.update.latest
    {
        out.push(check(
            Level::Info,
            format!("retail {latest} is out (this is {})", st.update.current),
            Some("install it with: retail update"),
        ));
    }
    out
}

fn peer_check(p: &PeerStatus) -> Check {
    let name = if p.dns_name.is_empty() {
        p.hostname.clone()
    } else {
        p.dns_name
            .trim_end_matches(&format!(".{}", retail_proto::MAGIC_DNS_DOMAIN))
            .to_string()
    };
    if !p.online {
        return check(Level::Info, format!("{name}: offline"), None);
    }
    let q = quality::of(&p.rtt_history, quality::RECENT);
    let quality = q
        .map(|q| format!(", {} ({})", q.grade.word(), q.summary()))
        .unwrap_or_default();
    let relayed = p.path.as_deref().is_some_and(|s| s.starts_with("relay"));
    let direct = p.path.as_deref().is_some_and(|s| s.starts_with("direct"));
    let (mut level, what, advice) = if direct {
        let how = match p.path_reason {
            Some(PathReason::Lan) => "direct on the local network",
            _ => "direct",
        };
        (Level::Ok, format!("{name}: {how}{quality}"), None)
    } else if relayed {
        let via = p
            .relay_via
            .as_ref()
            .map_or("the server".to_string(), |v| v.clone());
        let why = p
            .path_reason
            .map(reason_text)
            .unwrap_or("no direct path yet");
        (
            Level::Warn,
            format!("{name}: through the relay ({via}): {why}{quality}"),
            p.path_reason.and_then(reason_advice),
        )
    } else {
        (
            Level::Warn,
            format!("{name}: no path yet"),
            Some("still trying; if it stays this way, check both devices with retail doctor"),
        )
    };
    if let Some(q) = q
        && direct
    {
        level = match q.grade {
            Grade::Good => Level::Ok,
            Grade::Fair => Level::Info,
            Grade::Poor => Level::Warn,
        };
    }
    let advice = advice.or_else(|| {
        q.filter(|q| q.grade == Grade::Poor)
            .map(|_| "the line itself is the problem (Wi-Fi, a busy upload): try a cable, or lower the stream's bitrate")
    });
    Check {
        level,
        what,
        advice: advice.map(str::to_string),
    }
}

fn server_checks(out: &mut Vec<Check>, server: Option<&ServerStatus>) {
    let Some(s) = server.filter(|s| s.running) else {
        return;
    };
    match &s.public {
        // Whether it answers can only be tried from another network
        Some(p) => out.push(check(
            Level::Ok,
            format!("server: public address {p}"),
            None,
        )),
        None => out.push(check(
            Level::Warn,
            "server: no public address known",
            Some("devices on other networks may not reach it"),
        )),
    }
    match &s.router {
        Some(RouterState::Opened {
            method, tcp, udp, ..
        }) => out.push(check(
            Level::Ok,
            format!("server: router opened TCP {tcp} and UDP {udp} ({method})"),
            None,
        )),
        Some(RouterState::Unavailable) | None => {}
    }
    match &s.notice {
        Some(ServerNotice::Cgnat { router_ip }) => out.push(check(
            Level::Fail,
            format!("server: the router's own address {router_ip} is private (CGNAT)"),
            Some("nothing outside reaches this server: use a helper (retail server helper-device) or the tunnel (retail server tunnel on)"),
        )),
        Some(ServerNotice::ForwardPorts { tcp, udp, .. }) => out.push(check(
            Level::Warn,
            format!("server: the router opened nothing; forward TCP {tcp} and UDP {udp} to this device"),
            Some("or turn on UPnP / NAT-PMP on the router"),
        )),
        None => {}
    }
    if let Some(t) = &s.tunnel
        && let Some(e) = &t.error
    {
        out.push(check(
            Level::Warn,
            format!("server: tunnel not up: {e}"),
            None,
        ));
    }
    if let Some(e) = &s.last_error {
        out.push(check(Level::Fail, format!("server: {e}"), None));
    }
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || (o[0] == 100 && (o[1] & 0xc0) == 64))
        }
        IpAddr::V6(v6) => {
            let s = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || (s & 0xfe00) == 0xfc00
                || (s & 0xffc0) == 0xfe80)
        }
    }
}

pub fn reason_text(r: PathReason) -> &'static str {
    match r {
        PathReason::Lan => "same local network",
        PathReason::Internet => "across the internet",
        PathReason::PeerOffline => "peer offline",
        PathReason::Connecting => "trying paths",
        PathReason::DirectLost => "direct went quiet",
        PathReason::OneWay => "replies do not come back over UDP",
        PathReason::UdpBlockedHere => "UDP blocked on this network",
        PathReason::PeerNoAddress => "peer has no public address",
        PathReason::PunchFailed => "hole punching got no answer",
    }
}

fn reason_advice(r: PathReason) -> Option<&'static str> {
    Some(match r {
        PathReason::UdpBlockedHere => {
            "this network blocks UDP; another network (or a phone's hotspot) usually allows it"
        }
        PathReason::PeerNoAddress => {
            "the other device's network blocks UDP; run retail doctor there"
        }
        PathReason::PunchFailed => {
            "both NATs refuse hole punching: open a router port on either side (retail set --open-router-port true), or turn on relaying on a device both reach directly (retail set --relay-for-others true)"
        }
        PathReason::OneWay => {
            "a firewall lets UDP out but not back in on one side: allow retaild in the firewall"
        }
        PathReason::DirectLost => "it goes back to direct by itself once UDP answers again",
        PathReason::Connecting => "still trying; give it a few seconds",
        PathReason::Lan | PathReason::Internet | PathReason::PeerOffline => return None,
    })
}

fn fail_text(r: FailReason) -> &'static str {
    match r {
        FailReason::Timeout => "no answer",
        FailReason::Refused => "connection refused",
        FailReason::Reset => "connection cut",
        FailReason::Dns => "its name could not be looked up",
        FailReason::Unreachable => "no route there",
        FailReason::Intercepted => "something else answered in its place",
        FailReason::Rejected => "it turned this device away",
        FailReason::ProxyAuth => "the proxy wants a sign-in",
        FailReason::ServerError => "it answered with an error",
        FailReason::Other => "an error",
    }
}

fn fail_advice(r: FailReason) -> &'static str {
    match r {
        FailReason::Timeout => {
            "the server's computer may be off or asleep, or its router no longer forwards the port"
        }
        FailReason::Refused => {
            "retaild on the server is not running, or the server was stopped (retail server start)"
        }
        FailReason::Reset => "this network cuts VPN connections; retail keeps trying other ways in",
        FailReason::Dns => "check this device's internet connection and DNS",
        FailReason::Unreachable => "this device has no internet connection",
        FailReason::Intercepted => {
            "a firewall or proxy inspects TLS here; retail keeps trying tunnels"
        }
        FailReason::Rejected => "this device was removed or its key expired: ask for a new invite",
        FailReason::ProxyAuth => {
            "set a proxy with a password: retail set --proxy http://user:pass@host:port"
        }
        FailReason::ServerError => "see the server's log (retaild.log on its device)",
        FailReason::Other => "see retail status for the error",
    }
}

/// `✓ connected …` with the advice indented below
pub fn render(checks: &[Check]) -> String {
    let mut s = String::new();
    for c in checks {
        let mark = match c.level {
            Level::Ok => "✓",
            Level::Info => "·",
            Level::Warn => "!",
            Level::Fail => "✗",
        };
        s.push_str(&format!("{mark} {}\n", c.what));
        if let Some(a) = &c.advice {
            s.push_str(&format!("    → {a}\n"));
        }
    }
    let fails = checks.iter().filter(|c| c.level == Level::Fail).count();
    let warns = checks.iter().filter(|c| c.level == Level::Warn).count();
    s.push_str(&match (fails, warns) {
        (0, 0) => "\neverything looks fine\n".to_string(),
        (0, w) => format!("\n{w} warning(s)\n"),
        (f, w) => format!("\n{f} problem(s), {w} warning(s)\n"),
    });
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use retail_proto::api::ConnectionProblem;

    /// What a daemon sends, as JSON (the API types have no `Default`)
    fn status(state: &str) -> StatusResponse {
        serde_json::from_value(serde_json::json!({
            "state": state, "server": null, "control_connected": false,
            "self_node": null, "peers": [], "last_error": null,
            "prefs": {"exit_node": null, "advertise_exit_node": false,
                      "memory_limit_mb": null, "proxy": null, "auto_update": false},
            "exit_routes_active": false, "memory_peak": null, "control_via": null,
            "servers": [],
            "update": {"current": "1.1.6", "latest": "1.1.6", "available": false,
                       "installing": false, "error": null, "supported": true, "done_bytes": 0},
            "key_expires_at": null, "key_expired": false, "problem": null,
            "router_port": null, "connected_secs": null
        }))
        .unwrap()
    }

    fn running() -> StatusResponse {
        let mut st = status("running");
        st.control_connected = true;
        st.control_via = Some("HTTPS".into());
        st.self_node = Some(
            serde_json::from_value(serde_json::json!({
                "hostname": "mac", "ip": "100.64.0.1", "node_key": KEY,
                "endpoints": ["192.168.0.59:41641", "220.92.138.154:41641"],
                "dns_name": "mac.retail.internal"
            }))
            .unwrap(),
        );
        st
    }

    const KEY: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    fn peer(path: Option<&str>, reason: Option<PathReason>, history: Vec<u16>) -> PeerStatus {
        let mut p: PeerStatus = serde_json::from_value(serde_json::json!({
            "hostname": "gaming-pc", "ip": "100.64.0.2", "node_key": KEY,
            "online": true, "endpoint": null, "path": null, "candidates": [],
            "last_handshake_secs": null, "exit_node": false, "tx_bytes": 0, "rx_bytes": 0,
            "dns_name": "gaming-pc.retail.internal"
        }))
        .unwrap();
        p.path = path.map(str::to_string);
        p.path_reason = reason;
        p.rtt_history = history;
        p
    }

    fn levels(c: &[Check]) -> Vec<Level> {
        c.iter().map(|c| c.level).collect()
    }

    #[test]
    fn another_vpn_on_the_same_addresses_is_a_problem() {
        let mut st = running();
        st.conflict = Some(retail_proto::api::AddressConflict {
            programs: vec!["Tailscale".into()],
            range: "100.64.0.0/10".into(),
        });
        let c = diagnose(&st, None, 0);
        let c = c.iter().find(|c| c.level == Level::Fail).unwrap();
        assert!(
            c.what
                .starts_with("Tailscale uses the same addresses (100.64.0.0/10)")
        );
        assert!(c.advice.is_some());
        // Whatever else went wrong is not hidden either
        let mut st = running();
        st.last_error = Some("adding the route failed".into());
        assert!(levels(&diagnose(&st, None, 0)).contains(&Level::Warn));
    }

    #[test]
    fn a_healthy_device_has_no_problems() {
        let mut st = running();
        st.peers = vec![peer(
            Some("direct 1.2.3.4:41641"),
            Some(PathReason::Internet),
            vec![12; 10],
        )];
        let c = diagnose(&st, None, 0);
        assert_eq!(levels(&c), [Level::Ok, Level::Ok, Level::Ok]);
        assert_eq!(c[1].what, "public address 220.92.138.154:41641");
        assert_eq!(
            c[2].what,
            "gaming-pc: direct, good (12 ms, jitter 0 ms, loss 0%)"
        );
        assert!(render(&c).ends_with("everything looks fine\n"));
    }

    #[test]
    fn not_joined_or_stopped_fail_with_what_to_run() {
        let st = status("needs_login");
        let c = diagnose(&st, None, 0);
        assert_eq!(c[0].level, Level::Fail);
        assert!(
            c[0].advice
                .as_deref()
                .unwrap()
                .contains("retail up --invite")
        );
        let st = status("stopped");
        assert_eq!(diagnose(&st, None, 0)[0].what, "disconnected");
    }

    #[test]
    fn an_unreachable_server_says_why() {
        let mut st = running();
        st.control_connected = false;
        st.problem = Some(ConnectionProblem {
            full: None,
            reason: FailReason::Timeout,
            detail: "timed out".into(),
        });
        let c = diagnose(&st, None, 0);
        assert_eq!(c[0].level, Level::Fail);
        assert_eq!(c[0].what, "cannot reach the server: no answer");
        assert!(c[0].advice.as_deref().unwrap().contains("asleep"));
    }

    #[test]
    fn relayed_peers_get_the_reason_and_a_fix() {
        let mut st = running();
        st.peers = vec![peer(Some("relay"), Some(PathReason::PunchFailed), vec![])];
        let c = diagnose(&st, None, 0);
        let p = c.last().unwrap();
        assert_eq!(p.level, Level::Warn);
        assert_eq!(
            p.what,
            "gaming-pc: through the relay (the server): hole punching got no answer"
        );
        assert!(p.advice.as_deref().unwrap().contains("--open-router-port"));
    }

    #[test]
    fn a_poor_direct_line_is_a_warning() {
        let mut st = running();
        let mut h = vec![15u16; 20];
        h.extend([u16::MAX; 3]);
        st.peers = vec![peer(
            Some("direct 1.2.3.4:41641"),
            Some(PathReason::Internet),
            h,
        )];
        let p = diagnose(&st, None, 0).pop().unwrap();
        assert_eq!(p.level, Level::Warn);
        assert!(
            p.what.contains("poor") && p.what.contains("loss 13%"),
            "{}",
            p.what
        );
        assert!(p.advice.is_some());
    }

    #[test]
    fn no_public_address_and_expiring_keys_warn() {
        let mut st = running();
        st.self_node.as_mut().unwrap().endpoints = vec![
            "192.168.0.59:41641".parse().unwrap(),
            "100.70.1.2:41641".parse().unwrap(),
        ];
        st.key_expires_at = Some(3 * 86_400 + 100);
        let c = diagnose(&st, None, 0);
        assert!(
            c.iter()
                .any(|c| c.level == Level::Warn && c.what.contains("expires in 3 days"))
        );
        assert!(
            c.iter()
                .any(|c| c.level == Level::Warn && c.what.contains("no public address"))
        );
    }

    #[test]
    fn a_server_behind_cgnat_fails() {
        let st = running();
        let server = ServerStatus {
            running: true,
            public: Some("220.92.138.154:443".into()),
            notice: Some(ServerNotice::Cgnat {
                router_ip: "100.70.0.1".parse().unwrap(),
            }),
            ..Default::default()
        };
        let c = diagnose(&st, Some(&server), 0);
        assert!(
            c.iter()
                .any(|c| c.level == Level::Fail && c.what.contains("CGNAT"))
        );
        // a stopped server is not checked
        let stopped = ServerStatus::default();
        assert_eq!(diagnose(&st, Some(&stopped), 0).len(), 2);
    }

    #[test]
    fn a_server_only_device_is_not_a_problem() {
        let st = status("needs_login");
        let server = ServerStatus {
            running: true,
            public: Some("220.92.138.154:443".into()),
            ..Default::default()
        };
        let c = diagnose(&st, Some(&server), 0);
        assert_eq!(levels(&c), [Level::Info, Level::Ok]);
        assert!(render(&c).ends_with("everything looks fine\n"));
    }

    #[test]
    fn public_addresses() {
        for (ip, public) in [
            ("220.92.138.154", true),
            ("192.168.0.1", false),
            ("10.1.2.3", false),
            ("100.64.0.1", false),
            ("100.127.255.255", false),
            ("100.128.0.1", true),
            ("169.254.1.1", false),
            ("2001:db8::1", true),
            ("fd00::1", false),
            ("fe80::1", false),
        ] {
            assert_eq!(is_public(ip.parse().unwrap()), public, "{ip}");
        }
    }
}
