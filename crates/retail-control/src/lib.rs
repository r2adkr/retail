//! Coordination server embedded in `retaild`, which runs it when the user
//! hosts a network. There is no web console, the host administers it through
//! the daemon's local API. Devices trust its certificate through the key hash
//! in invite codes, so no domain or certificate authority is involved.

pub mod acl;
pub mod audit;
mod db;
pub mod helper;
mod net;
pub mod passed_on;
pub mod proof;
pub mod reality;
mod server;
mod slots;
mod stun;
mod tls;
mod tunnel;

pub use server::Managers;
pub use slots::open_files;
pub use tls::{BoxIo, Injector, Prefixed};

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Serialize;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

pub use db::now_unix;

/// Checks the database file of a backup before it replaces the current one
pub fn check_data(bytes: &[u8]) -> Result<()> {
    db::check(bytes)
}

/// The database file in a server's data directory
pub const DATA_FILE: &str = "retail.json";

/// What clients pin (`Server::pin`), also while the server is stopped
pub fn saved_pin(data_dir: &std::path::Path) -> Option<[u8; 32]> {
    tls::pin(&data_dir.join("tls")).ok()
}

/// Read or change the saved address range while the server is stopped.
pub async fn saved_mesh_cidr(
    data_dir: &std::path::Path,
    update: Option<retail_proto::route::Ipv4Net>,
) -> Result<retail_proto::route::Ipv4Net> {
    let db = db::Db::open(&data_dir.join(DATA_FILE)).await?;
    if let Some(cidr) = update {
        db.set_mesh_cidr(cidr)?;
    }
    Ok(db.mesh_cidr())
}

pub enum Tls {
    /// Plain HTTP, for tests only
    Off,
    /// Generated once and kept in the data directory. Clients pin its key
    /// through invite codes.
    SelfSigned,
}

pub struct Config {
    pub data_dir: PathBuf,
    pub listen: SocketAddr,
    /// More TCP ports served like `listen`, bound if free (port 80 for
    /// networks that let only web ports out)
    pub extra_listen: Vec<SocketAddr>,
    pub stun_listen: SocketAddr,
    /// `host:port` entries advertised to nodes. Empty means this server's host
    /// name on port 3478.
    pub stun_advertise: Vec<String>,
    pub tls: Tls,
    /// Accepted on the HTTPS port
    pub reality: Option<reality::ServerConfig>,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct NodeInfo {
    pub id: i64,
    pub hostname: String,
    pub os: String,
    pub ip: std::net::Ipv4Addr,
    pub online: bool,
    pub exit_node: bool,
    pub last_seen: Option<i64>,
    pub dns_name: String,
    pub tags: Vec<String>,
    pub expires_at: Option<i64>,
    pub expired: bool,
    pub invite_id: Option<i64>,
    pub advertised_routes: Vec<retail_proto::route::Ipv4Net>,
    pub approved_routes: Vec<retail_proto::route::Ipv4Net>,
    /// A plain WireGuard app
    pub wireguard: bool,
    /// Has not confirmed hearing of the last removal of a device
    pub removal_pending: bool,
    pub groups: Vec<i64>,
}

pub use db::PreauthRow as KeyInfo;

#[derive(Clone)]
pub struct StunAdvertiser(server::AppState);

impl StunAdvertiser {
    pub fn set(&self, servers: Vec<String>) {
        self.0.set_stun_servers(servers);
    }
}

/// Sets the HTTPS URLs devices are told forward to the server
#[derive(Clone)]
pub struct FrontSetter(server::AppState);

impl FrontSetter {
    pub fn set(&self, fronts: Vec<String>) {
        self.0.set_server_fronts(fronts);
    }
}

/// Dropping it without [`Server::stop`] aborts the tasks without saving
/// last-seen times.
pub struct Server {
    state: server::AppState,
    pin: Option<[u8; 32]>,
    port: u16,
    stun_port: u16,
    extra_ports: Vec<u16>,
    injector: Option<Injector>,
    shutdown: Option<oneshot::Sender<()>>,
    tasks: Vec<JoinHandle<()>>,
}

pub use net::keepalive;

/// Whether the server could listen on this UDP port on every address
pub fn udp_port_free(port: u16) -> bool {
    net::bind_udp(SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, port))).is_ok()
}

impl Server {
    pub async fn start(cfg: Config) -> Result<Server> {
        std::fs::create_dir_all(&cfg.data_dir)
            .with_context(|| format!("creating {}", cfg.data_dir.display()))?;
        let db = db::Db::open(&cfg.data_dir.join(DATA_FILE)).await?;
        db.record(audit::entry("server_started"));
        let (tls_config, pin) = match cfg.tls {
            Tls::Off => (None, None),
            Tls::SelfSigned => {
                let (config, pin) = tls::self_signed(&cfg.data_dir.join("tls"))?;
                (Some(config), Some(pin))
            }
        };

        let state = server::AppState::new(db, cfg.stun_advertise);
        let app =
            server::router(state.clone()).into_make_service_with_connect_info::<tls::PeerAddr>();
        let tcp = tokio::net::TcpListener::from_std(
            net::bind_tcp(cfg.listen).with_context(|| format!("binding tcp/{}", cfg.listen))?,
        )?;
        let port = tcp.local_addr()?.port();
        let mut extra = Vec::new();
        for addr in &cfg.extra_listen {
            match net::bind_tcp(*addr).and_then(tokio::net::TcpListener::from_std) {
                Ok(l) => extra.push(l),
                Err(e) => tracing::info!("server: not listening on tcp/{addr}: {e}"),
            }
        }
        let extra_ports = extra
            .iter()
            .filter_map(|l| l.local_addr().ok())
            .map(|a| a.port())
            .collect();
        let stun_sock = net::bind_udp(cfg.stun_listen)
            .with_context(|| format!("binding udp/{}", cfg.stun_listen))?;
        let stun_port = stun_sock.local_addr()?.port();

        let (shutdown, stopped) = oneshot::channel::<()>();
        let mut tasks = Vec::new();
        let mut injector = None;
        let graceful = async move {
            let _ = stopped.await;
        };
        tasks.push(match tls_config {
            Some(config) => {
                tracing::info!("server: HTTPS on tcp/{}", cfg.listen);
                let listeners = std::iter::once(tcp).chain(extra).collect();
                let listener =
                    tls::TlsListener::new(listeners, config, cfg.reality.map(std::sync::Arc::new))?;
                let _ = state.inject.set(listener.injector());
                injector = Some(listener.injector());
                tokio::spawn(async move {
                    if let Err(e) = axum::serve(listener, app)
                        .with_graceful_shutdown(graceful)
                        .await
                    {
                        tracing::error!("server stopped: {e}");
                    }
                })
            }
            None => {
                tracing::warn!("server: plain HTTP on tcp/{} (testing only)", cfg.listen);
                tokio::spawn(async move {
                    if let Err(e) = axum::serve(tcp, app).with_graceful_shutdown(graceful).await {
                        tracing::error!("server stopped: {e}");
                    }
                })
            }
        });
        tasks.push(tokio::spawn(state.clone().maintain()));
        tasks.push(tokio::spawn(async move {
            if let Err(e) = stun::run(stun_sock).await {
                tracing::error!("STUN stopped: {e:#}");
            }
        }));
        Ok(Server {
            state,
            pin,
            port,
            stun_port,
            extra_ports,
            injector,
            shutdown: Some(shutdown),
            tasks,
        })
    }

    /// Ports from [`Config::extra_listen`] that could be bound
    pub fn extra_ports(&self) -> &[u16] {
        &self.extra_ports
    }

    /// Feeds connections from elsewhere (a helper node) to the listener.
    /// `None` without TLS.
    pub fn injector(&self) -> Option<Injector> {
        self.injector.clone()
    }

    /// SHA-256 of the certificate's SPKI, which clients pin. `None` without TLS.
    pub fn pin(&self) -> Option<[u8; 32]> {
        self.pin
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn stun_port(&self) -> u16 {
        self.stun_port
    }

    /// Changes the advertised STUN servers, for example once the router has
    /// reported the public address.
    pub fn stun_advertiser(&self) -> StunAdvertiser {
        StunAdvertiser(self.state.clone())
    }

    /// The key is returned once and stored only as a hash
    pub async fn create_key(
        &self,
        reusable: bool,
        ttl: Duration,
        groups: &[i64],
    ) -> Result<String> {
        self.state.db.create_preauth(reusable, ttl, groups).await
    }

    /// Creates the named invite or gives it a new code, voiding the old one
    /// (it keeps its groups when none are given)
    pub async fn set_named_key(
        &self,
        name: &str,
        ttl: Option<Duration>,
        groups: &[i64],
    ) -> Result<(i64, String)> {
        self.state.db.set_named(name, ttl, groups).await
    }

    /// The live code of a named invite
    pub async fn named_key(&self, id: i64) -> Result<Option<String>> {
        self.state.db.named_secret(id).await
    }

    /// For the hosting device's own membership, which never expires
    pub async fn create_host_key(&self, ttl: Duration) -> Result<String> {
        self.state.db.create_host_key(ttl).await
    }

    pub async fn keys(&self) -> Result<Vec<KeyInfo>> {
        self.state.db.list_preauth().await
    }

    pub async fn revoke_key(&self, id: i64) -> Result<bool> {
        self.state.db.delete_preauth(id).await
    }

    pub async fn nodes(&self) -> Result<Vec<NodeInfo>> {
        let rows = self.state.db.all_nodes().await?;
        let now = now_unix();
        Ok(rows
            .into_iter()
            .map(|n| NodeInfo {
                online: self.state.is_online(n.id),
                exit_node: self.state.is_exit_node(n.id),
                expired: n.expired(now),
                expires_at: n.expires_at,
                invite_id: n.invite_id,
                advertised_routes: self.state.offered_routes(n.id),
                approved_routes: n.approved_routes,
                dns_name: n.dns_name,
                id: n.id,
                hostname: n.hostname,
                os: n.os,
                ip: n.ip,
                last_seen: n.last_seen,
                tags: n.tags,
                wireguard: n.via.is_some(),
                removal_pending: n.untold,
                groups: n.groups,
            })
            .collect())
    }

    /// Adds a device running a plain WireGuard app, or with `id` gives that
    /// one a new key. `via` is the hosting device's key, `groups` what a new
    /// one goes in. Returns its id, name and address.
    pub fn set_wireguard(
        &self,
        id: Option<i64>,
        name: &str,
        key: retail_proto::Key,
        via: retail_proto::Key,
        groups: &[i64],
    ) -> Result<(i64, String, std::net::Ipv4Addr)> {
        let n = self.state.db.set_wireguard(id, name, key, via, groups)?;
        self.state.notify();
        Ok((n.id, n.hostname, n.ip))
    }

    /// The plain WireGuard devices the hosting device hears now, by key
    pub async fn set_wireguard_online(&self, keys: &[retail_proto::Key]) {
        self.state.set_wireguard_online(keys).await;
    }

    pub fn acl(&self) -> Option<retail_proto::acl::AclPolicy> {
        self.state.db.acl()
    }

    pub fn groups(&self) -> Vec<retail_proto::group::Group> {
        self.state.db.access().0
    }

    /// Changes a group, or makes one when its id is 0. Returns its id.
    pub fn set_group(&self, group: retail_proto::group::Group) -> Result<i64> {
        let id = self.state.db.set_group(group)?;
        self.state.notify();
        Ok(id)
    }

    /// `false` if there is no such group
    pub fn delete_group(&self, id: i64) -> Result<bool> {
        let found = self.state.db.delete_group(id)?;
        self.state.notify();
        Ok(found)
    }

    /// The groups a device is in; `false` if there is no such device
    pub fn set_node_groups(&self, id: i64, groups: &[i64]) -> Result<bool> {
        let found = self.state.db.set_node_groups(id, groups)?;
        self.state.notify();
        Ok(found)
    }

    /// The groups an invite adds devices to; `false` if there is no such invite
    pub fn set_invite_groups(&self, id: i64, groups: &[i64]) -> Result<bool> {
        self.state.db.set_invite_groups(id, groups)
    }

    /// `None`: groups alone decide
    pub fn set_acl(&self, acl: Option<retail_proto::acl::AclPolicy>) -> Result<()> {
        self.state.db.set_acl(acl)?;
        self.state.notify();
        Ok(())
    }

    pub fn set_tags(&self, id: i64, tags: &[String]) -> Result<bool> {
        let found = self.state.db.set_tags(id, tags)?;
        self.state.notify();
        Ok(found)
    }

    /// `(key expiry days, remove-inactive days)`
    pub fn expiry_settings(&self) -> (Option<u32>, Option<u32>) {
        self.state.db.expiry_settings()
    }

    pub fn set_expiry_settings(
        &self,
        key_days: Option<u32>,
        inactive_days: Option<u32>,
    ) -> Result<()> {
        self.state.db.set_expiry_settings(key_days, inactive_days)?;
        self.state.notify();
        Ok(())
    }

    /// `false` if there is no such device
    pub fn renew(&self, id: i64, never: bool) -> Result<bool> {
        let found = self.state.db.renew(id, never)?;
        self.state.notify();
        Ok(found)
    }

    /// Whether a device here has this token
    pub fn accepts(&self, token: &str) -> bool {
        self.state.db.node_of(token).is_some()
    }

    /// The hosting device's own membership never expires
    pub fn keep_forever(&self, id: i64, key: &retail_proto::Key) -> Result<()> {
        self.state.db.keep_forever(id, key)?;
        self.state.notify();
        Ok(())
    }

    /// Whether the device `id` is the one with this key
    pub fn is_node(&self, id: i64, key: &retail_proto::Key) -> bool {
        self.state.db.is_node(id, key)
    }

    /// The networks a device may route. `false` if there is no such device.
    pub fn set_routes(&self, id: i64, routes: &[retail_proto::route::Ipv4Net]) -> Result<bool> {
        let found = self.state.db.set_routes(id, routes)?;
        self.state.notify();
        Ok(found)
    }

    pub fn mesh_cidr(&self) -> retail_proto::route::Ipv4Net {
        self.state.db.mesh_cidr()
    }

    /// The network's range, and each device's number and address
    pub fn addresses(&self) -> (retail_proto::route::Ipv4Net, Vec<(i64, Ipv4Addr)>) {
        self.state.db.addresses()
    }

    pub fn set_mesh_cidr(&self, cidr: retail_proto::route::Ipv4Net) -> Result<()> {
        if self.state.db.set_mesh_cidr(cidr)? {
            self.state.notify();
        }
        Ok(())
    }

    /// The addresses invites carry now, sent to every device so they keep
    /// finding the server when its public address changes
    pub fn set_addrs(&self, addrs: Vec<String>) {
        self.state.set_server_addrs(addrs);
    }

    /// The HTTPS URLs forwarding to the server (a CDN, the internet tunnel),
    /// sent to every device: the tunnel's address changes when it restarts
    pub fn set_fronts(&self, fronts: Vec<String>) {
        self.state.set_server_fronts(fronts);
    }

    /// Tells the nodes that may manage the network where they can
    pub fn set_managers(&self, managers: Option<server::Managers>) {
        self.state.set_managers(managers);
    }

    pub fn front_setter(&self) -> FrontSetter {
        FrontSetter(self.state.clone())
    }

    /// The database as saved, for backups
    pub fn snapshot(&self) -> Result<Vec<u8>> {
        self.state.db.snapshot()
    }

    pub fn helper_device(&self) -> Option<i64> {
        self.state.db.helper_device()
    }

    /// Asks a member device to be this server's helper node (`None` stops it)
    pub fn set_helper_device(&self, id: Option<i64>) -> Result<()> {
        self.state.db.set_helper_device(id)?;
        self.state.refresh_helper_code();
        self.state.notify();
        Ok(())
    }

    /// The chosen helper device's code, once it listens
    pub fn helper_device_code(&self) -> tokio::sync::watch::Receiver<Option<String>> {
        self.state.helper_code.subscribe()
    }

    /// Closes the device's connection. It needs a new invite to return;
    /// with `revoke_invite` the one it joined with stops working too.
    pub async fn delete_node(&self, id: i64, revoke_invite: bool) -> Result<bool> {
        let deleted = self.state.db.delete_node(id, revoke_invite).await?;
        if deleted {
            self.state.notify();
            self.removal_heard().await;
        }
        Ok(deleted)
    }

    /// Revokes an invite and removes the devices that joined with it, but for
    /// those in `keep`. Returns the ids removed, `None` if there is no such
    /// invite.
    pub async fn remove_invited(&self, invite: i64, keep: &[i64]) -> Result<Option<Vec<i64>>> {
        let gone = self.state.db.remove_invited(invite, keep)?;
        if gone.as_ref().is_some_and(|g| !g.is_empty()) {
            self.state.refresh_helper_code();
            self.state.notify();
            self.removal_heard().await;
        }
        Ok(gone)
    }

    /// Gives connected devices a moment to confirm a removal, so that the
    /// state shown next names only those that really have not heard
    async fn removal_heard(&self) {
        let waiting = || async {
            let nodes = self.state.db.all_nodes().await.unwrap_or_default();
            nodes.iter().any(|n| n.untold && self.state.is_online(n.id))
        };
        for _ in 0..40 {
            if !waiting().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub async fn stop(mut self) {
        self.state.shut_down();
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        // Long-lived poll connections would hold a graceful shutdown open
        tokio::time::sleep(Duration::from_millis(200)).await;
        for t in &self.tasks {
            t.abort();
        }
        for t in self.tasks.drain(..) {
            let _ = t.await;
        }
        self.state.db.close().await;
        self.state.db.record(audit::entry("server_stopped"));
        tracing::info!("server stopped");
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}
