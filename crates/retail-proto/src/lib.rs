//! Wire types shared by the control server, the daemon and the CLI.
//!
//! Everything on the wire is JSON. Keys are standard base64, as in WireGuard tools.

pub mod acl;
pub mod api;
pub mod group;
pub mod invite;
pub mod key;
pub mod listener;
pub mod local;
pub mod mesh;
pub mod package;
pub mod programs;
pub mod quality;
pub mod relay;
pub mod route;
pub mod stun;

pub use key::Key;

/// RFC 6598 shared address space, the block node IPs are allocated from
pub const MESH_NETWORK: std::net::Ipv4Addr = std::net::Ipv4Addr::new(100, 64, 0, 0);
pub const MESH_PREFIX_LEN: u8 = 10;

pub const DEFAULT_STUN_PORT: u16 = 3478;
/// Shared by WireGuard and STUN traffic
pub const DEFAULT_WG_PORT: u16 = 41641;
/// Web admin page of a hosting device
pub const WEB_ADMIN_PORT: u16 = 41180;
/// Official client builds, under `v<version>/`
pub const RELEASES: &str = "https://github.com/r2adkr/retail/releases/download";
/// Ed25519 public keys (base64 of the 32 raw bytes) that sign official
/// releases: each release's `SHA256SUMS` comes with `SHA256SUMS.sig`, and
/// daemons install nothing from [`RELEASES`] whose checksums no key here
/// signed. `scripts/release-key.sh` makes a key pair; the release workflow
/// refuses to publish when its signing key is not listed here. Keep the old
/// key next to a new one for a release or two when changing keys.
pub const RELEASE_KEYS: &[&str] = &["skTd4diBvkrK7kcYfU+W2XVkgOCovJRkZVY7qcjtzuE="];
pub const LOCAL_API_ADDR: &str = "127.0.0.1:41112";
/// TCP port on a device's mesh address that takes files from other devices
pub const FILE_PORT: u16 = 41618;
/// How long both ends of a file on its way wait for a broken connection to
/// come back
pub const FILE_PATIENCE: std::time::Duration = std::time::Duration::from_secs(300);
/// Mesh TCP port where a device takes requests for a terminal (SSH), while
/// its user has that on
pub const SSH_PORT: u16 = 41619;
pub const TUN_MTU: u16 = 1280;

/// Names of devices are `<hostname>.MAGIC_DNS_DOMAIN` (`.internal` is
/// reserved for private use)
pub const MAGIC_DNS_DOMAIN: &str = "retail.internal";
/// Where each device answers those names, inside the mesh range and never
/// given to a device
pub const MAGIC_DNS_IP: std::net::Ipv4Addr = std::net::Ipv4Addr::new(100, 100, 100, 100);

pub fn in_mesh(ip: std::net::Ipv4Addr) -> bool {
    let mask = u32::MAX << (32 - MESH_PREFIX_LEN);
    (u32::from(ip) & mask) == u32::from(MESH_NETWORK)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn mesh_membership() {
        assert!(in_mesh(Ipv4Addr::new(100, 64, 0, 1)));
        assert!(in_mesh(Ipv4Addr::new(100, 127, 255, 254)));
        assert!(!in_mesh(Ipv4Addr::new(100, 128, 0, 1)));
        assert!(!in_mesh(Ipv4Addr::new(192, 168, 0, 1)));
    }
}
