//! Exit nodes: sending all internet traffic through a peer (client side) and
//! forwarding other nodes' traffic to the internet (exit side). Subnet
//! routes, the same on a smaller scale: routes for the networks peers route
//! (client side) and forwarding to the networks this device routes.
//!
//! Client side, the default route moves into the tunnel, so the daemon's own
//! outside sockets (WireGuard/STUN, control) must bypass it or the tunnel would
//! be carried over itself:
//! - Linux: sockets carry the fwmark [`BYPASS_MARK`] and policy rules send
//!   everything else to a table whose default route is the TUN device (the
//!   wg-quick scheme). Specific main-table routes (LAN) still win.
//! - Windows: two /1 routes cover the default route, and our sockets use
//!   `IP_UNICAST_IF` to stay on the physical interface.
//! - macOS: nonzero network prefixes cover public destinations while leaving
//!   the physical default route available to sockets using `IP_BOUND_IF`.
//!
//! - Android: the system is asked for a tunnel with those routes
//!   (`android`), and our sockets are kept out of it with `protect`.
//!
//! The tunnel carries IPv4 only, so IPv6 to the internet is blocked while an
//! exit node is in use instead of leaking around it.
//!
//! The Windows paths and the macOS client side have not been exercised on real
//! machines.

use std::io;
use std::process::Command;
#[cfg(any(target_os = "windows", target_os = "macos"))]
use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::{Context, Result, bail};
use retail_proto::route::Ipv4Net;

#[cfg(target_os = "linux")]
mod linux_client;

#[cfg(target_os = "linux")]
pub fn cleanup_stale_client_routes() {
    linux_client::cleanup_stale();
}

/// "RTL" in ASCII
#[cfg(target_os = "linux")]
pub const BYPASS_MARK: u32 = 0x0052_544c;

/// 0 when not pinned
#[cfg(target_os = "windows")]
static BYPASS_IFINDEX: AtomicU32 = AtomicU32::new(0);
#[cfg(target_os = "macos")]
static BYPASS_V4: AtomicU32 = AtomicU32::new(0);
#[cfg(target_os = "macos")]
static BYPASS_V6: AtomicU32 = AtomicU32::new(0);
#[cfg(target_os = "macos")]
pub const MACOS_EXIT_IPV6_ADDR: std::net::Ipv6Addr =
    std::net::Ipv6Addr::new(0xfd72, 0x6574, 0x6169, 0x6c00, 0, 0, 0, 1);

/// Call before `connect`/`bind`. On Windows and macOS it also works on a live
/// socket.
pub fn bypass(sock: socket2::SockRef<'_>, prefer_ipv6: bool) -> io::Result<()> {
    #[cfg(not(target_os = "macos"))]
    let _ = prefer_ipv6;
    #[cfg(target_os = "linux")]
    {
        sock.set_mark(BYPASS_MARK)
    }
    #[cfg(target_os = "windows")]
    {
        windows::unicast_if(&sock, BYPASS_IFINDEX.load(Ordering::Relaxed))
    }
    #[cfg(target_os = "macos")]
    {
        use std::num::NonZeroU32;
        let v4 = NonZeroU32::new(BYPASS_V4.load(Ordering::Relaxed));
        let v6 = NonZeroU32::new(BYPASS_V6.load(Ordering::Relaxed));
        if sock.local_addr()?.as_socket_ipv4().is_some() {
            sock.bind_device_by_index_v4(v4)
        } else {
            // macOS uses one scope for both families on a dual-stack socket.
            let interface = if prefer_ipv6 { v6.or(v4) } else { v4.or(v6) };
            sock.bind_device_by_index_v6(interface)
        }
    }
    #[cfg(target_os = "android")]
    {
        crate::android::protect(std::os::fd::AsRawFd::as_raw_fd(&*sock))
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "windows",
        target_os = "macos",
        target_os = "android"
    )))]
    {
        let _ = sock;
        Ok(())
    }
}

/// The network card this device reaches the internet with
#[cfg(target_os = "macos")]
pub fn uplink_name() -> Option<String> {
    ["-inet", "-inet6"]
        .into_iter()
        .find_map(|family| macos::default_interface_name(family).ok().flatten())
}

/// While an exit node is in use: pins the bypass to the interface the default
/// route uses now (Wi-Fi instead of the cable, say). Returns whether it moved.
#[cfg(target_os = "macos")]
pub fn follow_uplink() -> bool {
    let now = (
        BYPASS_V4.load(Ordering::Relaxed),
        BYPASS_V6.load(Ordering::Relaxed),
    );
    if now == (0, 0) {
        return false;
    }
    let uplink = |family| macos::default_interface(family).ok().flatten();
    let next = (
        uplink("-inet").unwrap_or_default(),
        uplink("-inet6").unwrap_or_default(),
    );
    // No network yet: the next change brings another look
    if next == (0, 0) || next == now {
        return false;
    }
    BYPASS_V4.store(next.0, Ordering::Relaxed);
    BYPASS_V6.store(next.1, Ordering::Relaxed);
    true
}

fn run(program: &str, args: &[&str]) -> Result<()> {
    let out = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("running {program} (is it installed?)"))?;
    if !out.status.success() {
        // netsh says why on stdout
        let said = if out.stderr.iter().all(u8::is_ascii_whitespace) {
            &out.stdout
        } else {
            &out.stderr
        };
        // The first line says what failed; PowerShell adds where in the script
        let text = decode(said);
        let why = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("");
        // Not a script's text
        let what = if program == "powershell" {
            program.to_string()
        } else {
            format!("{program} {}", args.join(" "))
        };
        bail!("{what}: {why}");
    }
    Ok(())
}

/// Windows tools write in the console's code page (CP949 on Korean Windows)
fn decode(bytes: &[u8]) -> String {
    #[cfg(target_os = "windows")]
    if std::str::from_utf8(bytes).is_err() {
        return windows::from_oem(bytes);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// Forwarding through our own network stack (`forward`) instead of the
/// system's NAT: where there is none (Windows Home has no WinNAT), for an
/// exit node on macOS (a pf rule names one interface, and the way out changes
/// with the network), or when `RETAIL_USERSPACE_NAT=1` asks for it (tests)
fn userspace(exit: bool) -> bool {
    if cfg!(target_os = "macos") && exit {
        return true;
    }
    if std::env::var("RETAIL_USERSPACE_NAT").is_ok_and(|v| v == "1") {
        return true;
    }
    #[cfg(target_os = "windows")]
    if !windows::has_nat() {
        return true;
    }
    false
}

/// Turns forwarding through our own network stack on or off
pub type Userspace = Box<dyn Fn(bool) -> Result<()> + Send>;

fn run_quiet(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Routes all internet traffic into the TUN device until dropped
pub struct ClientRoutes {
    #[cfg(target_os = "linux")]
    _linux: linux_client::Routes,
    #[allow(dead_code)]
    tun: String,
    #[allow(dead_code)]
    tun_index: u32,
    #[cfg(target_os = "macos")]
    installed: Vec<(&'static str, &'static str)>,
    #[cfg(target_os = "macos")]
    ipv6_alias: bool,
}

impl ClientRoutes {
    pub fn activate(tun: &str, tun_index: u32) -> Result<Self> {
        #[allow(unused_mut)]
        let mut routes = ClientRoutes {
            tun: tun.to_string(),
            tun_index,
            #[cfg(target_os = "linux")]
            _linux: linux_client::Routes::activate(tun)?,
            #[cfg(target_os = "macos")]
            installed: Vec::new(),
            #[cfg(target_os = "macos")]
            ipv6_alias: false,
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        routes.cleanup();
        #[cfg(not(target_os = "linux"))]
        routes.install()?;
        tracing::info!(tun, "exit node routes installed");
        Ok(routes)
    }

    #[cfg(target_os = "windows")]
    fn install(&self) -> Result<()> {
        let physical =
            windows::default_interface().context("finding the default network interface")?;
        BYPASS_IFINDEX.store(physical, Ordering::Relaxed);
        for (addr, len) in windows::HALVES_V4 {
            windows::route(true, addr, len, self.tun_index)
                .with_context(|| format!("adding the route to {addr}/{len}"))?;
        }
        // The TUN device drops IPv6, so routing it there blocks it
        for (addr, len) in windows::HALVES_V6 {
            let _ = windows::route(true, addr, len, self.tun_index);
        }
        Ok(())
    }

    #[cfg(target_os = "windows")]
    fn cleanup(&self) {
        for (addr, len) in windows::HALVES_V4.into_iter().chain(windows::HALVES_V6) {
            let _ = windows::route(false, addr, len, self.tun_index);
        }
        BYPASS_IFINDEX.store(0, Ordering::Relaxed);
    }

    #[cfg(target_os = "macos")]
    fn install(&mut self) -> Result<()> {
        let ipv4 = macos::default_interface("-inet").context("finding the IPv4 uplink")?;
        let ipv6 = macos::default_interface("-inet6").context("finding the IPv6 uplink")?;
        anyhow::ensure!(ipv4.is_some() || ipv6.is_some(), "no default network route");
        BYPASS_V4.store(ipv4.unwrap_or_default(), Ordering::Relaxed);
        BYPASS_V6.store(ipv6.unwrap_or_default(), Ordering::Relaxed);

        // Darwin needs an IPv6 address on the tunnel before it accepts IPv6
        // interface routes. The data plane discards the IPv6 packets.
        run(
            "/sbin/ifconfig",
            &[
                &self.tun,
                "inet6",
                &MACOS_EXIT_IPV6_ADDR.to_string(),
                "prefixlen",
                "128",
                "alias",
            ],
        )?;
        self.ipv6_alias = true;
        for (family, prefixes) in [
            ("-inet", &macos::EXIT_V4[..]),
            ("-inet6", &macos::EXIT_V6[..]),
        ] {
            for &prefix in prefixes {
                macos::add_route(family, prefix, &self.tun)?;
                self.installed.push((family, prefix));
            }
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn cleanup(&self) {
        for &(family, prefix) in self.installed.iter().rev() {
            run_quiet(
                "/sbin/route",
                &[
                    "-q",
                    "-n",
                    "delete",
                    family,
                    prefix,
                    "-interface",
                    &self.tun,
                ],
            );
        }
        if self.ipv6_alias {
            run_quiet(
                "/sbin/ifconfig",
                &[
                    &self.tun,
                    "inet6",
                    &MACOS_EXIT_IPV6_ADDR.to_string(),
                    "-alias",
                ],
            );
        }
        BYPASS_V4.store(0, Ordering::Relaxed);
        BYPASS_V6.store(0, Ordering::Relaxed);
    }

    #[cfg(target_os = "android")]
    fn install(&self) -> Result<()> {
        crate::android::set_exit(true).context("sending internet traffic through the tunnel")
    }

    #[cfg(target_os = "android")]
    fn cleanup(&self) {
        if let Err(e) = crate::android::set_exit(false) {
            tracing::warn!("going back to direct internet: {e}");
        }
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "windows",
        target_os = "macos",
        target_os = "android"
    )))]
    fn install(&self) -> Result<()> {
        bail!("using an exit node is not supported on this system")
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "windows",
        target_os = "macos",
        target_os = "android"
    )))]
    fn cleanup(&self) {}
}

#[cfg(not(target_os = "linux"))]
impl Drop for ClientRoutes {
    fn drop(&mut self) {
        self.cleanup();
        tracing::info!("exit node routes removed");
    }
}

/// Forwards and NATs traffic from the mesh until dropped: to the internet
/// (an exit node), and to the networks this device routes. One set of rules
/// for both, so neither undoes the other.
/// NAT towards each routed network, and the same one-way policy as Linux:
/// forwarding is host-wide, so only flows the mesh started may go out into
/// the tunnel, and nobody off the tunnel may claim a mesh address
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn macos_pf_rules(tun: &str, mesh: Ipv4Net, routes: &[(Ipv4Net, String)]) -> String {
    let mut rules = String::new();
    for (r, iface) in routes {
        rules.push_str(&format!(
            "nat on {iface} inet from {mesh} to {r} -> ({iface})\n"
        ));
    }
    rules.push_str(&format!(
        "block drop in quick on ! {tun} inet from {mesh} to any\n"
    ));
    rules.push_str(&format!(
        "pass in quick on {tun} inet from {mesh} to any keep state\n"
    ));
    // Replies to the flows above match their state and never reach this
    rules.push_str(&format!(
        "block drop out quick on {tun} inet from ! {mesh} to any\n"
    ));
    rules
}

pub struct Gateway {
    #[allow(dead_code)]
    tun: String,
    #[allow(dead_code)]
    tun_index: u32,
    mesh: Ipv4Net,
    #[allow(dead_code)]
    restore_forwarding: bool,
    exit: bool,
    routes: Vec<Ipv4Net>,
    /// macOS: the reference that keeps pf enabled for us
    #[allow(dead_code)]
    pf_token: Option<String>,
    userspace: Userspace,
}

/// The exit's own private networks stay unreachable unless it routes them
#[cfg(target_os = "linux")]
const PRIVATE: [&str; 6] = [
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "169.254.0.0/16",
    "100.64.0.0/10",
    "127.0.0.0/8",
];

impl Gateway {
    pub fn new(tun: &str, tun_index: u32, mesh: Ipv4Net, userspace: Userspace) -> Self {
        Gateway {
            tun: tun.to_string(),
            tun_index,
            mesh,
            restore_forwarding: false,
            exit: false,
            routes: Vec::new(),
            pf_token: None,
            userspace,
        }
    }

    pub fn exit(&self) -> bool {
        self.exit
    }

    /// Forwards for what is asked, or nothing on an error
    pub fn set(&mut self, exit: bool, routes: &[Ipv4Net]) -> Result<()> {
        if self.exit == exit && self.routes == routes {
            return Ok(());
        }
        self.cleanup();
        self.exit = exit;
        self.routes = routes.to_vec();
        let wanted = exit || !routes.is_empty();
        let userspace = wanted && userspace(exit);
        if let Err(e) = (self.userspace)(userspace) {
            self.exit = false;
            self.routes.clear();
            return Err(e);
        }
        if !wanted || userspace {
            return Ok(());
        }
        if let Err(e) = self.install() {
            self.cleanup();
            self.exit = false;
            self.routes.clear();
            return Err(e);
        }
        if exit {
            tracing::info!(tun = %self.tun, "offering this node as an exit node");
        }
        if !routes.is_empty() {
            tracing::info!(?routes, "routing networks for the mesh");
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn install(&mut self) -> Result<()> {
        let forwarding =
            std::fs::read_to_string("/proc/sys/net/ipv4/ip_forward").unwrap_or_default();
        if forwarding.trim() != "1" {
            run("sysctl", &["-qw", "net.ipv4.ip_forward=1"])?;
            self.restore_forwarding = true;
        }
        let tun = self.tun.clone();
        let tun = tun.as_str();
        let mesh = self.mesh.to_string();
        let routes: Vec<String> = self.routes.iter().map(|r| r.to_string()).collect();
        let ipt = |args: &[&str]| run("iptables", args);
        // First in FORWARD because Docker and firewalls often set DROP
        ipt(&["-N", "RETAIL-FWD"])?;
        // Never from one peer to another: a peer's routes are its own to grant
        ipt(&["-A", "RETAIL-FWD", "-i", tun, "-o", tun, "-j", "DROP"])?;
        for net in &routes {
            ipt(&["-A", "RETAIL-FWD", "-i", tun, "-d", net, "-j", "ACCEPT"])?;
        }
        if self.exit {
            for net in PRIVATE {
                ipt(&["-A", "RETAIL-FWD", "-i", tun, "-d", net, "-j", "DROP"])?;
            }
            ipt(&["-A", "RETAIL-FWD", "-i", tun, "-j", "ACCEPT"])?;
        } else {
            ipt(&["-A", "RETAIL-FWD", "-i", tun, "-j", "DROP"])?;
        }
        ipt(&[
            "-A",
            "RETAIL-FWD",
            "-o",
            tun,
            "-m",
            "conntrack",
            "--ctstate",
            "RELATED,ESTABLISHED",
            "-j",
            "ACCEPT",
        ])?;
        // Into the mesh only replies: hosts on this device's networks start nothing there
        ipt(&["-A", "RETAIL-FWD", "-o", tun, "-j", "DROP"])?;
        ipt(&["-I", "FORWARD", "1", "-j", "RETAIL-FWD"])?;
        // Hosts on routed networks need no route back to the mesh
        ipt(&["-t", "nat", "-N", "RETAIL-NAT"])?;
        if self.exit {
            ipt(&[
                "-t",
                "nat",
                "-A",
                "RETAIL-NAT",
                "-s",
                &mesh,
                "!",
                "-o",
                tun,
                "-j",
                "MASQUERADE",
            ])?;
        } else {
            for net in &routes {
                ipt(&[
                    "-t",
                    "nat",
                    "-A",
                    "RETAIL-NAT",
                    "-s",
                    &mesh,
                    "-d",
                    net,
                    "!",
                    "-o",
                    tun,
                    "-j",
                    "MASQUERADE",
                ])?;
            }
        }
        ipt(&["-t", "nat", "-I", "POSTROUTING", "1", "-j", "RETAIL-NAT"])?;
        ipt(&["-t", "mangle", "-N", "RETAIL-MSS"])?;
        for dir in ["-i", "-o"] {
            ipt(&[
                "-t",
                "mangle",
                "-A",
                "RETAIL-MSS",
                dir,
                tun,
                "-p",
                "tcp",
                "--tcp-flags",
                "SYN,RST",
                "SYN",
                "-j",
                "TCPMSS",
                "--clamp-mss-to-pmtu",
            ])?;
        }
        ipt(&["-t", "mangle", "-I", "FORWARD", "1", "-j", "RETAIL-MSS"])?;
        Ok(())
    }

    /// Also removes chains left behind by a crash
    #[cfg(target_os = "linux")]
    fn cleanup(&mut self) {
        for (table, parent, chain) in [
            ("filter", "FORWARD", "RETAIL-FWD"),
            ("nat", "POSTROUTING", "RETAIL-NAT"),
            ("mangle", "FORWARD", "RETAIL-MSS"),
        ] {
            while run_quiet("iptables", &["-t", table, "-D", parent, "-j", chain]) {}
            run_quiet("iptables", &["-t", table, "-F", chain]);
            run_quiet("iptables", &["-t", table, "-X", chain]);
        }
        if self.restore_forwarding {
            run_quiet("sysctl", &["-qw", "net.ipv4.ip_forward=0"]);
            self.restore_forwarding = false;
        }
    }

    /// One NAT for the mesh's addresses covers the internet and routed
    /// networks alike. Which destinations reach the system at all is the
    /// engine's choice (`filter.rs`): only approved networks, and the internet
    /// while this is an exit node.
    #[cfg(target_os = "windows")]
    fn install(&mut self) -> Result<()> {
        let script = format!(
            "$ErrorActionPreference='Stop'; \
             Set-NetIPInterface -InterfaceIndex {idx} -Forwarding Enabled; \
             New-NetNat -Name retail-exit -InternalIPInterfaceAddressPrefix {mesh} | Out-Null",
            idx = self.tun_index,
            mesh = self.mesh,
        );
        run(
            "powershell",
            &["-NoProfile", "-NonInteractive", "-Command", &script],
        )
    }

    #[cfg(target_os = "windows")]
    fn cleanup(&mut self) {
        let script = format!(
            "Remove-NetNat -Name retail-exit -Confirm:$false -ErrorAction SilentlyContinue; \
             Set-NetIPInterface -InterfaceIndex {idx} -Forwarding Disabled -ErrorAction SilentlyContinue",
            idx = self.tun_index
        );
        run_quiet(
            "powershell",
            &["-NoProfile", "-NonInteractive", "-Command", &script],
        );
    }

    /// IP forwarding, and pf NAT in an anchor the system's pf.conf already
    /// loads (`com.apple/*`) for each routed network, out of the interface
    /// that reaches it
    #[cfg(target_os = "macos")]
    fn install(&mut self) -> Result<()> {
        let forwarding = Command::new("sysctl")
            .args(["-n", "net.inet.ip.forwarding"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        if forwarding != "1" {
            run("sysctl", &["-w", "net.inet.ip.forwarding=1"])?;
            self.restore_forwarding = true;
        }
        let mut out = Vec::new();
        for r in &self.routes {
            let iface = macos_route_interface(r.addr())
                .with_context(|| format!("finding the interface that reaches {r}"))?;
            out.push((*r, iface));
        }
        run_with_input(
            "pfctl",
            &["-a", PF_ANCHOR, "-f", "-"],
            &macos_pf_rules(&self.tun, self.mesh, &out),
        )?;
        // Enabling pf takes a reference, released at cleanup, so pf stays as
        // it was for everything else
        let out = Command::new("pfctl")
            .arg("-E")
            .output()
            .context("running pfctl")?;
        let text = String::from_utf8_lossy(&out.stderr).to_string()
            + &String::from_utf8_lossy(&out.stdout);
        self.pf_token = text
            .lines()
            .find_map(|l| l.trim().strip_prefix("Token : "))
            .map(|t| t.trim().to_string());
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn cleanup(&mut self) {
        run_quiet("pfctl", &["-a", PF_ANCHOR, "-F", "all"]);
        if let Some(token) = self.pf_token.take() {
            run_quiet("pfctl", &["-X", &token]);
        }
        if self.restore_forwarding {
            run_quiet("sysctl", &["-w", "net.inet.ip.forwarding=0"]);
            self.restore_forwarding = false;
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    fn install(&mut self) -> Result<()> {
        bail!("forwarding for the mesh is not supported on this system")
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    fn cleanup(&mut self) {}
}

#[cfg(target_os = "macos")]
const PF_ANCHOR: &str = "com.apple/retail";

/// The interface macOS sends `ip` out of
#[cfg(target_os = "macos")]
fn macos_route_interface(ip: std::net::Ipv4Addr) -> Option<String> {
    let out = Command::new("route")
        .args(["-n", "get", &ip.to_string()])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let name = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("interface:"))?
        .trim()
        .to_string();
    (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric())).then_some(name)
}

/// Puts the mesh's own route back. Fails quietly when there is one, ours or
/// another program's, which is left alone.
#[cfg(target_os = "macos")]
pub fn restore_mesh_route(tun: &str, mesh: Ipv4Net) {
    run_quiet(
        "route",
        &[
            "-q",
            "-n",
            "add",
            "-inet",
            &mesh.to_string(),
            "-interface",
            tun,
        ],
    );
}

#[cfg(target_os = "macos")]
fn run_with_input(program: &str, args: &[&str], input: &str) -> Result<()> {
    use std::io::Write;
    let mut child = Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .with_context(|| format!("running {program}"))?;
    child
        .stdin
        .take()
        .context("no stdin")?
        .write_all(input.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!(
            "{program} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

impl Drop for Gateway {
    fn drop(&mut self) {
        if self.exit || !self.routes.is_empty() {
            self.cleanup();
            tracing::info!("no longer forwarding for the mesh");
        }
    }
}

/// Routes the networks peers route into the TUN device, until dropped
pub struct SubnetRoutes {
    #[allow(dead_code)]
    tun: String,
    #[allow(dead_code)]
    tun_index: u32,
    installed: Vec<Ipv4Net>,
}

impl SubnetRoutes {
    pub fn new(tun: &str, tun_index: u32) -> Self {
        SubnetRoutes {
            tun: tun.to_string(),
            tun_index,
            installed: Vec::new(),
        }
    }

    /// All at once, since the system gives a new tunnel for them
    #[cfg(target_os = "android")]
    pub fn set(&mut self, wanted: &[Ipv4Net]) -> Result<()> {
        if self.installed != wanted {
            crate::android::set_routes(wanted).context("adding the networks devices route")?;
            self.installed = wanted.to_vec();
        }
        Ok(())
    }

    /// Adds and removes routes to match `wanted`. A route that fails is
    /// reported and left out.
    #[cfg(not(target_os = "android"))]
    pub fn set(&mut self, wanted: &[Ipv4Net]) -> Result<()> {
        let gone: Vec<Ipv4Net> = self
            .installed
            .iter()
            .filter(|r| !wanted.contains(r))
            .copied()
            .collect();
        for r in gone {
            self.remove(r);
            self.installed.retain(|x| *x != r);
        }
        let mut result = Ok(());
        for r in wanted
            .iter()
            .filter(|r| !self.installed.contains(r))
            .copied()
            .collect::<Vec<_>>()
        {
            match self.add(r) {
                Ok(()) => {
                    tracing::info!(route = %r, "routing into the mesh");
                    self.installed.push(r);
                }
                Err(e) => {
                    tracing::warn!("adding the route to {r}: {e:#}");
                    result = Err(e.context(format!("adding the route to {r}")));
                }
            }
        }
        result
    }

    #[cfg(target_os = "linux")]
    fn add(&self, r: Ipv4Net) -> Result<()> {
        run(
            "ip",
            &["-4", "route", "replace", &r.to_string(), "dev", &self.tun],
        )
    }

    #[cfg(target_os = "linux")]
    fn remove(&self, r: Ipv4Net) {
        run_quiet(
            "ip",
            &["-4", "route", "del", &r.to_string(), "dev", &self.tun],
        );
    }

    #[cfg(target_os = "windows")]
    fn add(&self, r: Ipv4Net) -> Result<()> {
        Ok(windows::route(
            true,
            r.addr().into(),
            r.prefix_len(),
            self.tun_index,
        )?)
    }

    #[cfg(target_os = "windows")]
    fn remove(&self, r: Ipv4Net) {
        let _ = windows::route(false, r.addr().into(), r.prefix_len(), self.tun_index);
    }

    #[cfg(target_os = "macos")]
    fn add(&self, r: Ipv4Net) -> Result<()> {
        run(
            "route",
            &[
                "-q",
                "-n",
                "add",
                "-inet",
                &r.to_string(),
                "-interface",
                &self.tun,
            ],
        )
    }

    #[cfg(target_os = "macos")]
    fn remove(&self, r: Ipv4Net) {
        run_quiet(
            "route",
            &[
                "-q",
                "-n",
                "delete",
                "-inet",
                &r.to_string(),
                "-interface",
                &self.tun,
            ],
        );
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "windows",
        target_os = "macos",
        target_os = "android"
    )))]
    fn add(&self, _r: Ipv4Net) -> Result<()> {
        bail!("subnet routes are not supported on this system")
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "windows",
        target_os = "macos",
        target_os = "android"
    )))]
    fn remove(&self, _r: Ipv4Net) {}
}

/// On Android they end with the tunnel
#[cfg(not(target_os = "android"))]
impl Drop for SubnetRoutes {
    fn drop(&mut self) {
        for r in std::mem::take(&mut self.installed) {
            self.remove(r);
        }
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use std::io;
    use std::os::windows::io::AsRawSocket;

    use windows_sys::Win32::NetworkManagement::IpHelper::GetBestInterfaceEx;
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, IN_ADDR, IN_ADDR_0, IP_UNICAST_IF, IPPROTO_IP, IPPROTO_IPV6, IPV6_UNICAST_IF,
        SOCKADDR, SOCKADDR_IN, SOCKET, setsockopt,
    };

    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    /// The internet in two halves, more specific than any default route
    pub const HALVES_V4: [(IpAddr, u8); 2] = [
        (IpAddr::V4(Ipv4Addr::UNSPECIFIED), 1),
        (IpAddr::V4(Ipv4Addr::new(128, 0, 0, 0)), 1),
    ];
    pub const HALVES_V6: [(IpAddr, u8); 2] = [
        (IpAddr::V6(Ipv6Addr::UNSPECIFIED), 1),
        (IpAddr::V6(Ipv6Addr::new(0x8000, 0, 0, 0, 0, 0, 0, 0)), 1),
    ];

    /// An on-link route into the interface, in the active store only. Through
    /// IP Helper, not netsh: a process each costs about 0.2 s.
    pub fn route(add: bool, addr: IpAddr, len: u8, index: u32) -> io::Result<()> {
        use windows_sys::Win32::NetworkManagement::IpHelper::{
            CreateIpForwardEntry2, DeleteIpForwardEntry2, InitializeIpForwardEntry,
            MIB_IPFORWARD_ROW2,
        };
        use windows_sys::Win32::Networking::WinSock::{
            AF_INET6, IN6_ADDR, IN6_ADDR_0, SOCKADDR_IN6,
        };
        const ERROR_NOT_FOUND: u32 = 1168;
        const ERROR_OBJECT_ALREADY_EXISTS: u32 = 5010;
        let mut row = MIB_IPFORWARD_ROW2::default();
        // SAFETY: a valid row to fill with defaults
        unsafe { InitializeIpForwardEntry(&mut row) };
        row.InterfaceIndex = index;
        row.Metric = 0;
        row.DestinationPrefix.PrefixLength = len;
        match addr {
            IpAddr::V4(a) => {
                row.DestinationPrefix.Prefix.Ipv4 = SOCKADDR_IN {
                    sin_family: AF_INET,
                    sin_port: 0,
                    sin_addr: IN_ADDR {
                        S_un: IN_ADDR_0 {
                            S_addr: u32::from_ne_bytes(a.octets()),
                        },
                    },
                    sin_zero: [0; 8],
                };
                row.NextHop.si_family = AF_INET;
            }
            IpAddr::V6(a) => {
                row.DestinationPrefix.Prefix.Ipv6 = SOCKADDR_IN6 {
                    sin6_family: AF_INET6,
                    sin6_addr: IN6_ADDR {
                        u: IN6_ADDR_0 { Byte: a.octets() },
                    },
                    ..Default::default()
                };
                row.NextHop.si_family = AF_INET6;
            }
        }
        // SAFETY: a fully initialised row, read for the call's duration
        let r = unsafe {
            if add {
                CreateIpForwardEntry2(&row)
            } else {
                DeleteIpForwardEntry2(&row)
            }
        };
        match r {
            0 => Ok(()),
            ERROR_OBJECT_ALREADY_EXISTS if add => Ok(()),
            ERROR_NOT_FOUND if !add => Ok(()),
            e => Err(io::Error::from_raw_os_error(e as i32)),
        }
    }

    /// Run by CI as an administrator: the route lands where netsh put it
    #[test]
    #[ignore]
    fn system_routes_add_and_remove() {
        let shown = || {
            let script = "@(Get-NetRoute -DestinationPrefix 192.0.2.128/25 -ErrorAction SilentlyContinue).Count";
            let out = std::process::Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", script])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let index = default_interface().unwrap();
        let addr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 128));
        route(true, addr, 25, index).unwrap();
        route(true, addr, 25, index).unwrap();
        assert_eq!(shown(), "1");
        route(false, addr, 25, index).unwrap();
        route(false, addr, 25, index).unwrap();
        assert_eq!(shown(), "0");
    }

    pub fn default_interface() -> io::Result<u32> {
        let dst = SOCKADDR_IN {
            sin_family: AF_INET,
            sin_port: 0,
            sin_addr: IN_ADDR {
                S_un: IN_ADDR_0 {
                    S_addr: u32::from_ne_bytes([1, 1, 1, 1]),
                },
            },
            sin_zero: [0; 8],
        };
        let mut index = 0u32;
        // SAFETY: valid pointers to a SOCKADDR_IN and a u32 for the call's duration
        let r = unsafe {
            GetBestInterfaceEx((&dst as *const SOCKADDR_IN).cast::<SOCKADDR>(), &mut index)
        };
        if r != 0 {
            return Err(io::Error::from_raw_os_error(r as i32));
        }
        Ok(index)
    }

    /// WinNAT, which comes with Hyper-V: Home editions have none. Asked once;
    /// only a clear "no" counts.
    pub fn has_nat() -> bool {
        static HAS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *HAS.get_or_init(|| {
            let script = "if (-not (Get-CimClass -Namespace root/StandardCimv2 -ClassName MSFT_NetNat -ErrorAction SilentlyContinue)) { exit 3 }";
            let out = std::process::Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", script]).output();
            !out.is_ok_and(|o| o.status.code() == Some(3))
        })
    }

    pub fn from_oem(bytes: &[u8]) -> String {
        use windows_sys::Win32::Globalization::{CP_OEMCP, MultiByteToWideChar};
        let Ok(len) = i32::try_from(bytes.len()) else {
            return String::from_utf8_lossy(bytes).into_owned();
        };
        // SAFETY: the input slice and output buffer are valid for the lengths given
        unsafe {
            let n = MultiByteToWideChar(CP_OEMCP, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0);
            if n <= 0 {
                return String::from_utf8_lossy(bytes).into_owned();
            }
            let mut wide = vec![0u16; n as usize];
            let n = MultiByteToWideChar(CP_OEMCP, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), n);
            String::from_utf16_lossy(&wide[..n.max(0) as usize])
        }
    }

    /// Index 0 unpins
    pub fn unicast_if(sock: &socket2::SockRef<'_>, index: u32) -> io::Result<()> {
        let raw = sock.as_raw_socket() as SOCKET;
        // IPv4 takes the index in network byte order, IPv6 in host order
        let v4 = index.to_be();
        // SAFETY: valid socket handle and option buffers of the stated size
        let (ok4, ok6) = unsafe {
            (
                setsockopt(
                    raw,
                    IPPROTO_IP,
                    IP_UNICAST_IF,
                    (&v4 as *const u32).cast(),
                    4,
                ) == 0,
                setsockopt(
                    raw,
                    IPPROTO_IPV6,
                    IPV6_UNICAST_IF,
                    (&index as *const u32).cast(),
                    4,
                ) == 0,
            )
        };
        // Only the option matching the socket's family applies (both on a
        // dual-stack socket), so one refusal is expected. Both refused means
        // the socket follows the routing table, into the tunnel
        if !ok4 && !ok6 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    #[test]
    fn tool_errors_are_one_readable_line() {
        let script = "$ErrorActionPreference='Stop'; Get-Item C:\\retail-no-such-file";
        let e = super::run(
            "powershell",
            &["-NoProfile", "-NonInteractive", "-Command", script],
        )
        .unwrap_err();
        let msg = format!("{e:#}");
        // Neither the script, PowerShell's trace, nor a misread code page
        assert!(
            !msg.contains('\n')
                && !msg.contains("$ErrorActionPreference")
                && !msg.contains('\u{FFFD}'),
            "{msg}"
        );
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::io;

    // XNU can look up an interface-bound socket's fallback route by the zero
    // destination key. A tunnel route starting at zero can hide that default.
    pub(super) const EXIT_V4: [&str; 8] = [
        "1.0.0.0/8",
        "2.0.0.0/7",
        "4.0.0.0/6",
        "8.0.0.0/5",
        "16.0.0.0/4",
        "32.0.0.0/3",
        "64.0.0.0/2",
        "128.0.0.0/1",
    ];
    pub(super) const EXIT_V6: [&str; 10] = [
        "100::/8",
        "200::/7",
        "400::/6",
        "800::/5",
        "1000::/4",
        "2000::/3",
        "4000::/2",
        "8000::/1",
        // NAT64 prefixes inside ::/8 must also go to the IPv4-only tunnel.
        "64:ff9b::/96",
        "64:ff9b:1::/48",
    ];

    pub(super) fn add_route(family: &str, prefix: &str, tun: &str) -> anyhow::Result<()> {
        let out = std::process::Command::new("/sbin/route")
            .args(["-n", "add", family, prefix, "-interface", tun])
            .output()?;
        let message = String::from_utf8_lossy(&out.stdout);
        let errors = String::from_utf8_lossy(&out.stderr);
        let network = prefix
            .split_once('/')
            .map_or(prefix, |(network, _)| network);
        // route can exit successfully after a rejected routing socket request.
        anyhow::ensure!(
            out.status.success()
                && errors.is_empty()
                && (message.trim() == format!("add net {network}: gateway {tun}")
                    || message.trim() == format!("add net {prefix}: gateway {tun}")),
            "adding macOS exit route {prefix} on {tun}: {}{}",
            message.trim(),
            errors.trim()
        );
        Ok(())
    }

    /// The name of the network card the default route uses
    pub(super) fn default_interface_name(family: &str) -> io::Result<Option<String>> {
        let out = std::process::Command::new("/sbin/route")
            .args(["-n", "get", family, "default"])
            .output()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let Some(name) = text
            .lines()
            .find_map(|l| l.trim().strip_prefix("interface:"))
            .map(str::trim)
        else {
            let errors = String::from_utf8_lossy(&out.stderr);
            if errors.contains("not in table") {
                return Ok(None);
            }
            return Err(io::Error::other(format!(
                "reading macOS default route: {}",
                errors.trim()
            )));
        };
        Ok(Some(name.to_string()))
    }

    pub(super) fn default_interface(family: &str) -> io::Result<Option<u32>> {
        let Some(name) = default_interface_name(family)? else {
            return Ok(None);
        };
        let c = std::ffi::CString::new(name).map_err(io::Error::other)?;
        // SAFETY: valid NUL-terminated string
        let index = unsafe { libc::if_nametoindex(c.as_ptr()) };
        if index == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(Some(index))
        }
    }

    #[test]
    #[ignore = "changes system routing on a disposable macOS machine"]
    fn system_exit_keeps_the_physical_default_route() {
        use socket2::{Domain, Protocol, SockRef, Socket, Type};
        use std::net::{Ipv4Addr, SocketAddr};

        let physical = default_interface("-inet").unwrap().unwrap();
        let server: SocketAddr = "198.51.100.23:443".parse().unwrap();
        let device = tun_rs::DeviceBuilder::new()
            .ipv4(Ipv4Addr::new(100, 64, 0, 1), 10, None)
            .build_sync()
            .unwrap();
        let tun = device.name().unwrap();
        let exit = super::ClientRoutes::activate(&tun, 0).unwrap();

        assert_eq!(
            default_interface("-inet").unwrap(),
            Some(physical),
            "the tunnel route hid the physical default route"
        );
        for addr in [Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(198, 51, 100, 23)] {
            assert_eq!(
                super::macos_route_interface(addr).as_deref(),
                Some(tun.as_str())
            );
        }
        let control = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
        super::bypass(SockRef::from(&control), false).unwrap();
        // Connecting UDP selects a route without sending a packet.
        control
            .connect(&server.into())
            .expect("the bound socket lost the physical route");

        for addr in ["2001:db8::1", "64:ff9b::c633:6417", "64:ff9b:1::1"] {
            let route = std::process::Command::new("route")
                .args(["-n", "get", "-inet6", addr])
                .output()
                .unwrap();
            let output = String::from_utf8_lossy(&route.stdout);
            let interface = output
                .lines()
                .find_map(|line| line.trim().strip_prefix("interface:"))
                .map(str::trim);
            let no_route = interface.is_none()
                && String::from_utf8_lossy(&route.stderr).contains("not in table");
            assert!(
                no_route || interface == Some(tun.as_str()),
                "IPv6 destination {addr} had an outside route: {route:?}"
            );
        }

        drop(exit);
        assert_ne!(
            super::macos_route_interface(Ipv4Addr::new(198, 51, 100, 23)).as_deref(),
            Some(tun.as_str()),
            "the tunnel route remained after disabling the exit node"
        );
    }

    #[test]
    #[ignore = "changes system routing on a disposable macOS machine without an IPv6 default"]
    fn system_exit_blocks_ipv6_with_an_uplink() {
        use socket2::{Domain, Protocol, SockRef, Socket, Type};
        use std::net::{Ipv4Addr, SocketAddr};

        let lookup = |dest: &str| {
            let out = std::process::Command::new("route")
                .args(["-n", "get", "-inet6", dest])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .find_map(|line| line.trim().strip_prefix("interface:").map(str::trim))
                .map(str::to_owned)
        };
        assert!(
            lookup("default").is_none(),
            "the test needs its own IPv6 default"
        );
        let uplink = tun_rs::DeviceBuilder::new()
            .ipv6("fd72:6574:6169:6c01::1", 128)
            .build_sync()
            .unwrap();
        let uplink_name = uplink.name().unwrap();
        super::run(
            "route",
            &["-n", "add", "-inet6", "default", "-interface", &uplink_name],
        )
        .unwrap();
        assert_eq!(lookup("default").as_deref(), Some(uplink_name.as_str()));

        let device = tun_rs::DeviceBuilder::new()
            .ipv4(Ipv4Addr::new(10, 23, 42, 1), 24, None)
            .build_sync()
            .unwrap();
        let tun = device.name().unwrap();
        let exit = super::ClientRoutes::activate(&tun, 0).unwrap();
        assert_eq!(
            super::macos_route_interface(Ipv4Addr::new(10, 23, 42, 2)).as_deref(),
            Some(tun.as_str())
        );
        for addr in ["2001:db8::1", "64:ff9b::c633:6417", "64:ff9b:1::1"] {
            assert_eq!(
                lookup(addr).as_deref(),
                Some(tun.as_str()),
                "IPv6 escaped the exit via {addr}"
            );
        }
        let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP)).unwrap();
        super::bypass(SockRef::from(&socket), true).unwrap();
        let server: SocketAddr = "[2001:db8::1]:443".parse().unwrap();
        socket
            .connect(&server.into())
            .expect("IPv6 control traffic lost the uplink");
        assert_eq!(
            socket
                .local_addr()
                .unwrap()
                .as_socket_ipv6()
                .unwrap()
                .ip()
                .to_string(),
            "fd72:6574:6169:6c01::1"
        );
        drop(exit);
        assert_eq!(lookup("2001:db8::1").as_deref(), Some(uplink_name.as_str()));
    }
}

#[cfg(test)]
mod pf_tests {
    use super::*;

    #[test]
    fn macos_router_lets_only_mesh_flows_into_the_tunnel() {
        let rules = macos_pf_rules(
            "utun5",
            "10.23.42.0/24".parse().unwrap(),
            &[("192.168.1.0/24".parse().unwrap(), "en0".to_string())],
        );
        let lines: Vec<&str> = rules.lines().collect();
        assert_eq!(
            lines[0], "nat on en0 inet from 10.23.42.0/24 to 192.168.1.0/24 -> (en0)",
            "translation comes first, as pf requires"
        );
        assert!(lines.contains(&"block drop in quick on ! utun5 inet from 10.23.42.0/24 to any"));
        assert!(lines.contains(&"block drop out quick on utun5 inet from ! 10.23.42.0/24 to any"));
        let pass = lines
            .iter()
            .position(|l| l.starts_with("pass in quick on utun5"))
            .unwrap();
        assert!(
            pass < lines.len() - 1,
            "mesh flows keep state before the block that their replies skip"
        );
    }
}
