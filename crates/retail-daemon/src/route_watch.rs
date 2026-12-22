//! Notices another VPN taking the mesh's addresses. Tailscale, for one, uses
//! the same default range: with both on, the tunnel and the server look fine
//! while everything sent to another device goes into the other VPN.
//!
//! macOS also loses the route for good when such a program is turned off (it
//! removes the route, ours or not), so there it is put back.

use std::net::Ipv4Addr;
use std::time::Duration;

use retail_proto::api::AddressConflict;
use retail_proto::route::Ipv4Net;

const LOOK: Duration = Duration::from_secs(10);
/// Until it is clear whether a route that moved stays there
const LOOK_AGAIN: Duration = Duration::from_secs(3);
/// Looks in a row before it is reported: a VPN starting or stopping moves
/// routes about for a moment
const CONFIRM: u32 = 2;
/// Devices whose routes are checked one by one. Another VPN may have routes
/// for single addresses only.
const MAX_PEERS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Routes {
    Ours,
    /// To nowhere
    Gone,
    Taken,
}

/// Where the system would send packets for `targets`. `source` gives the
/// address it would send from.
fn look(
    targets: &[Ipv4Addr],
    self_ip: Ipv4Addr,
    source: impl Fn(Ipv4Addr) -> Option<Ipv4Addr>,
) -> Routes {
    let mut out = Routes::Ours;
    for ip in targets {
        match source(*ip) {
            Some(s) if s == self_ip => {}
            Some(_) => return Routes::Taken,
            None => out = Routes::Gone,
        }
    }
    out
}

#[derive(Default)]
struct Verdict {
    taken: u32,
    reported: bool,
}

impl Verdict {
    /// Whether the conflict began (`Some(true)`) or ended with this look
    fn add(&mut self, routes: Routes) -> Option<bool> {
        if routes == Routes::Taken {
            self.taken += 1;
            (self.taken >= CONFIRM && !std::mem::replace(&mut self.reported, true)).then_some(true)
        } else {
            self.taken = 0;
            std::mem::take(&mut self.reported).then_some(false)
        }
    }
}

/// Runs for as long as the tunnel is up. `report` gets the conflict when one
/// begins and `None` when it is over.
pub async fn watch(
    tun: String,
    mesh: Ipv4Net,
    self_ip: Ipv4Addr,
    peers: impl Fn() -> Vec<Ipv4Addr>,
    report: impl Fn(Option<AddressConflict>),
) {
    let first = u32::from(mesh.addr()) + 1;
    // Some address in the range, also while there are no other devices
    let any = Ipv4Addr::from(if Ipv4Addr::from(first) == self_ip {
        first + 1
    } else {
        first
    });
    // Only looks routes up; nothing is sent and no program is run
    let source = |ip: Ipv4Addr| crate::portmap::local_ipv4_towards(ip.into());
    let mut verdict = Verdict::default();
    let mut wait = LOOK;
    loop {
        tokio::time::sleep(wait).await;
        let mut targets = vec![any];
        targets.extend(peers().into_iter().take(MAX_PEERS));
        #[allow(unused_mut)]
        let mut routes = look(&targets, self_ip, source);
        #[cfg(target_os = "macos")]
        if routes != Routes::Ours {
            let tun = tun.clone();
            let _ =
                tokio::task::spawn_blocking(move || crate::exit::restore_mesh_route(&tun, mesh))
                    .await;
            routes = look(&targets, self_ip, source);
            if routes == Routes::Ours {
                tracing::info!(route = %mesh, "the route into the mesh was gone; put back");
            }
        }
        match verdict.add(routes) {
            Some(true) => {
                let programs = tokio::task::spawn_blocking(|| known_vpns(&running_programs()))
                    .await
                    .unwrap_or_default();
                let conflict = AddressConflict {
                    programs,
                    range: mesh.to_string(),
                };
                tracing::warn!(%tun, "{conflict}");
                report(Some(conflict));
            }
            Some(false) => {
                tracing::info!(route = %mesh, "the mesh's addresses are retail's again");
                report(None);
            }
            None => {}
        }
        wait = if routes == Routes::Ours || verdict.reported {
            LOOK
        } else {
            LOOK_AGAIN
        };
    }
}

/// The VPNs among running programs that may use the mesh's addresses
fn known_vpns(programs: &[String]) -> Vec<String> {
    const KNOWN: [(&str, &str); 6] = [
        ("tailscale", "Tailscale"),
        ("netbird", "NetBird"),
        ("zerotier", "ZeroTier"),
        ("cloudflare warp", "Cloudflare WARP"),
        ("warp-svc", "Cloudflare WARP"),
        ("nordvpn", "NordVPN"),
    ];
    let mut out: Vec<String> = Vec::new();
    for (part, name) in KNOWN {
        let runs = programs.iter().any(|p| {
            // The file only: a folder may be called anything
            let file = p.rsplit(['/', '\\']).next().unwrap_or(p);
            file.to_ascii_lowercase().contains(part)
        });
        if runs && !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn running_programs() -> Vec<String> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| std::fs::read_to_string(e.path().join("comm")).ok())
        .map(|s| s.trim().to_string())
        .collect()
}

#[cfg(target_os = "macos")]
fn running_programs() -> Vec<String> {
    std::process::Command::new("/bin/ps")
        .args(["-axo", "comm="])
        .output()
        .map(|o| lines(&o.stdout))
        .unwrap_or_default()
}

#[cfg(windows)]
fn running_programs() -> Vec<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("tasklist")
        .args(["/FO", "CSV", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| {
            lines(&o.stdout)
                .iter()
                .filter_map(|l| l.split('"').nth(1))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn running_programs() -> Vec<String> {
    Vec::new()
}

#[cfg(any(target_os = "macos", windows))]
fn lines(out: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(out)
        .lines()
        .map(|l| l.trim().to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 3);
    const OTHER: Ipv4Addr = Ipv4Addr::new(100, 101, 7, 9);

    #[test]
    fn a_route_into_another_vpn_is_seen() {
        let peers = [Ipv4Addr::new(100, 64, 0, 1), Ipv4Addr::new(100, 64, 0, 2)];
        assert_eq!(look(&peers, ME, |_| Some(ME)), Routes::Ours);
        assert_eq!(look(&peers, ME, |_| Some(OTHER)), Routes::Taken);
        assert_eq!(look(&peers, ME, |_| None), Routes::Gone);
        // Only one device's address is taken
        let one = |ip| Some(if ip == peers[1] { OTHER } else { ME });
        assert_eq!(look(&peers, ME, one), Routes::Taken);
    }

    #[test]
    fn a_conflict_is_reported_once_it_lasts_and_once_it_ends() {
        let mut v = Verdict::default();
        // Routes moving about for a moment
        assert_eq!(v.add(Routes::Taken), None);
        assert_eq!(v.add(Routes::Ours), None);
        assert_eq!(v.add(Routes::Taken), None);
        assert_eq!(v.add(Routes::Taken), Some(true));
        assert_eq!(v.add(Routes::Taken), None);
        assert_eq!(v.add(Routes::Ours), Some(false));
        assert_eq!(v.add(Routes::Ours), None);
        // The tunnel itself going down is no conflict
        assert_eq!(v.add(Routes::Gone), None);
        assert_eq!(v.add(Routes::Gone), None);
    }

    #[test]
    fn vpns_are_known_by_their_programs() {
        let run = |p: &[&str]| known_vpns(&p.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(
            run(&[
                "/sbin/launchd",
                "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
                "io.tailscale.ipn.macsys.network-extension",
            ]),
            ["Tailscale"]
        );
        assert_eq!(
            run(&["tailscaled", "warp-svc.exe"]),
            ["Tailscale", "Cloudflare WARP"]
        );
        assert!(run(&["/home/tailscale/bin/sh", "retaild"]).is_empty());
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(!running_programs().is_empty());
    }
}
