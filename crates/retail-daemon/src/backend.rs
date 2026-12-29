use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use boringtun::x25519::PublicKey;
use futures_util::FutureExt;
use retail_proto::api::{
    BackendState, InviteRequest, InviteResponse, Prefs, PrefsRequest, RegisterRequest, SelfStatus,
    ServerStartRequest, ServerStatus, SshAccess, SshAnswer, SshDeviceRequest, SshOpen, SshOpening,
    StatusResponse, TrustAction, UpRequest,
};
use retail_proto::route::Ipv4Net;
use retail_proto::{Key, MESH_PREFIX_LEN};
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinSet;

use crate::control;
use crate::engine::{Engine, EngineConfig, Stage};
use crate::exit::{ClientRoutes, Gateway, SubnetRoutes};
use crate::ssh::Caller;
use crate::state::{Persisted, Profile};

pub struct Options {
    pub state_dir: PathBuf,
    pub listen_port: u16,
    pub tun_name: Option<String>,
    /// Memory limit in MiB, used unless the user set one (`retail set --memory-limit`)
    pub memory_limit_mb: Option<u32>,
}

/// How long the session's cleanup (closing router ports) may take
const GRACEFUL_STOP: std::time::Duration = std::time::Duration::from_secs(5);

struct Session {
    engine: Arc<Engine>,
    started: Instant,
    tasks: JoinSet<()>,
    /// Tasks that watch `stop` and undo what they set up (router ports), so
    /// they are given a moment to finish before the rest is cut short
    graceful: JoinSet<()>,
    /// Wait for any in-flight OS route updates before a replacement session starts.
    route_task: tokio::task::JoinHandle<()>,
    threads: Vec<std::thread::JoinHandle<()>>,
    stop: watch::Sender<bool>,
    /// Exit-node routing (we use an exit), undone on drop
    exit_routes: Option<ClientRoutes>,
    /// Forwarding for the mesh (we are an exit node or route networks)
    gateway: Arc<std::sync::Mutex<GatewayState>>,
    /// The system sends MagicDNS names to us while this lives
    _dns: Option<crate::magicdns::SystemDns>,
}

/// A terminal on another device, to be joined to the `ssh` here
pub struct SshCarry {
    ssh: Arc<crate::ssh::Ssh>,
    conn: tokio::net::TcpStream,
    stop: watch::Receiver<bool>,
}

impl SshCarry {
    pub async fn run(self, local: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin) {
        self.ssh.carry(local, self.conn, self.stop).await;
    }
}

struct GatewayState {
    forwarding: Gateway,
    wanted_exit: bool,
}

impl GatewayState {
    fn reconcile(&mut self, engine: &Engine, routes: &[Ipv4Net]) -> Result<()> {
        let was_advertised = self.forwarding.exit();
        let result = self.forwarding.set(self.wanted_exit, routes);
        let active = self.forwarding.exit();
        if was_advertised != active {
            engine.set_advertise_exit(active);
        }
        result
    }
}

enum SessionEvent {
    Failed(&'static str, watch::Receiver<bool>),
    Readdress(control::Assignment, watch::Receiver<bool>),
}

pub struct Backend {
    opts: Options,
    state_path: PathBuf,
    persisted: Arc<Mutex<Persisted>>,
    session: Mutex<Option<Session>>,
    last_error: Arc<std::sync::Mutex<Option<String>>>,
    /// Another VPN has the mesh's addresses (`route_watch.rs`)
    conflict: Arc<std::sync::Mutex<Option<retail_proto::api::AddressConflict>>>,
    /// Session failures and address changes that require a new tunnel.
    events: mpsc::UnboundedSender<SessionEvent>,
    events_rx: Mutex<Option<mpsc::UnboundedReceiver<SessionEvent>>>,
    /// A network hosted on this device
    pub host: crate::host::Host,
    /// This device as a helper node for a server elsewhere
    pub helper: crate::helper_host::HelperHost,
    /// This device's own port on the router, when the user allows it
    device_port: crate::device_port::DevicePort,
    /// Set once the web admin page listens
    pub web: std::sync::OnceLock<retail_web::WebAdmin>,
    pub updater: Arc<crate::update::Updater>,
    usage: crate::usage::Usage,
    files: Arc<crate::files::Files>,
    ssh: Arc<crate::ssh::Ssh>,
    trust: Arc<crate::trust::Trust>,
    #[cfg(target_os = "macos")]
    steady_wifi: std::sync::Mutex<crate::awdl::Steady<crate::awdl::System>>,
    /// An administrator asked the daemon to exit (`POST /shutdown`)
    pub stop_requested: tokio::sync::Notify,
    /// Held while a stopped session winds down, so the next one waits for
    /// its TUN device but nothing else does
    teardown: Mutex<()>,
    last_status: std::sync::Mutex<Option<StatusResponse>>,
}

const RESTART_BACKOFF_MAX: Duration = Duration::from_secs(30);
/// How long `status` waits for a session being started or stopped
const STATUS_WAIT: Duration = Duration::from_secs(1);
/// Retry a failed exit offer even if the netmap stays the same.
const GATEWAY_RETRY: Duration = Duration::from_secs(10);
/// A session that ran this long before failing resets the restart backoff
const HEALTHY_RUN: Duration = Duration::from_secs(60);

fn default_hostname() -> String {
    gethostname::gethostname().to_string_lossy().into_owned()
}

impl Backend {
    pub fn new(opts: Options) -> Result<Self> {
        let state_path = opts.state_dir.join("state.json");
        let persisted = Persisted::load(&state_path)?;
        crate::proxy::set_preference(
            persisted.prefs.proxy.as_deref(),
            persisted.prefs.proxy_sign_in,
        );
        let host = crate::host::Host::new(&opts.state_dir, opts.listen_port);
        let helper = crate::helper_host::HelperHost::new(&opts.state_dir);
        let updater = Arc::new(crate::update::Updater::new(&opts.state_dir));
        let usage = crate::usage::Usage::load(&opts.state_dir);
        let device_port = crate::device_port::DevicePort::default();
        device_port.set_wanted(persisted.prefs.open_router_port);
        let ssh = Arc::new(crate::ssh::Ssh::new(&opts.state_dir));
        let trust = Arc::new(crate::trust::Trust::new(&opts.state_dir));
        let (events, events_rx) = mpsc::unbounded_channel();
        Ok(Backend {
            #[cfg(target_os = "macos")]
            steady_wifi: std::sync::Mutex::new(crate::awdl::Steady::new(
                crate::awdl::System,
                &opts.state_dir,
            )),
            opts,
            state_path,
            persisted: Arc::new(Mutex::new(persisted)),
            session: Mutex::new(None),
            last_error: Arc::default(),
            conflict: Arc::default(),
            events,
            events_rx: Mutex::new(Some(events_rx)),
            host,
            helper,
            device_port,
            web: std::sync::OnceLock::new(),
            updater,
            usage,
            files: Arc::default(),
            ssh,
            trust,
            stop_requested: tokio::sync::Notify::new(),
            teardown: Mutex::new(()),
            last_status: std::sync::Mutex::default(),
        })
    }

    /// Restarts the session, with exponential backoff, whenever one of its
    /// tasks dies (for example the TUN device disappeared).
    pub fn spawn_supervisor(self: &Arc<Self>) {
        let me = self.clone();
        tokio::spawn(async move {
            let Some(mut rx) = me.events_rx.lock().await.take() else {
                return;
            };
            let mut backoff = Duration::from_secs(1);
            let mut last_restart = Instant::now();
            while let Some(event) = rx.recv().await {
                let (stop, mut assignment, failed) = match event {
                    SessionEvent::Failed(task, stop) => (stop, None, Some(task)),
                    SessionEvent::Readdress(assignment, stop) => (stop, Some(assignment), None),
                };
                if *stop.borrow() {
                    continue;
                }
                if last_restart.elapsed() > HEALTHY_RUN {
                    backoff = Duration::from_secs(1);
                }
                if let Some(task) = failed {
                    tracing::warn!(
                        "session task '{task}' failed; restarting the session in {backoff:?}"
                    );
                }
                let mut restarting = false;
                let mut delay = failed.map_or(Duration::ZERO, |_| backoff);
                loop {
                    tokio::time::sleep(delay).await;
                    delay = backoff;
                    let mut p = me.persisted.lock().await;
                    if !(p.want_running && p.token.is_some())
                        || (!restarting && *stop.borrow())
                        || (restarting && me.session.lock().await.is_some())
                    {
                        break;
                    }
                    if let Some(next) = assignment {
                        if let Err(e) = me.save_assignment(&mut p, next) {
                            tracing::warn!("saving the new VPN address: {e:#}");
                            me.set_error(Some(format!("saving the new VPN address: {e:#}")));
                            backoff = (backoff * 2).min(RESTART_BACKOFF_MAX);
                            continue;
                        }
                        assignment = None;
                    }
                    me.stop_session().await;
                    restarting = true;
                    match me.start_locked(&p).await {
                        Ok(()) => {
                            tracing::info!("session restarted");
                            break;
                        }
                        Err(e) => tracing::warn!("session restart failed: {e:#}"),
                    }
                    backoff = (backoff * 2).min(RESTART_BACKOFF_MAX);
                }
                last_restart = Instant::now();
            }
        });
    }

    fn save_assignment(&self, p: &mut Persisted, next: control::Assignment) -> Result<()> {
        let mut updated = p.clone();
        updated.ip = Some(next.ip);
        updated.prefix_len = Some(next.cidr.prefix_len());
        updated.remember_current();
        updated.save(&self.state_path)?;
        *p = updated;
        tracing::info!(ip = %next.ip, cidr = %next.cidr, "received a new VPN address");
        Ok(())
    }

    fn set_error(&self, e: Option<String>) {
        *self.last_error.lock().unwrap() = e;
    }

    /// Call after taking the local API listener, before accepting requests.
    #[cfg(target_os = "linux")]
    pub async fn cleanup_stale_exit_routes(&self) {
        let p = self.persisted.lock().await;
        if !p.want_running || p.token.is_none() || p.prefs.exit_node.is_none() {
            crate::exit::cleanup_stale_client_routes();
        }
    }

    /// Brings the tunnel back up after a restart if the user left it up
    /// An exit node that could not be used when the session started (the
    /// computer had no network yet, say) is tried again. Until then the
    /// internet is reached directly, whatever the setting says.
    pub fn spawn_exit_retry(self: &Arc<Self>) {
        const DELAY: Duration = Duration::from_secs(5);
        let me = self.clone();
        tokio::spawn(async move {
            let mut delay = DELAY;
            loop {
                tokio::time::sleep(delay).await;
                delay = match me.retry_exit().await {
                    Some(Err(_)) => (delay * 2).min(Duration::from_secs(60)),
                    _ => DELAY,
                };
            }
        });
    }

    /// `None` if there is nothing to do
    async fn retry_exit(&self) -> Option<Result<()>> {
        let p = self.persisted.lock().await;
        let mut session = self.session.lock().await;
        let s = session.as_mut()?;
        if p.prefs.exit_node.is_none() || s.exit_routes.is_some() {
            return None;
        }
        let r = crate::waiting(|| {
            apply_exit_prefs(&s.engine, &mut s.exit_routes, &s.gateway, &p.prefs)
        });
        let mut last = self.last_error.lock().unwrap();
        match &r {
            Ok(()) => {
                tracing::info!("internet traffic goes through the exit node now");
                last.take_if(|e| e.starts_with(EXIT_FAILED));
            }
            Err(e) => {
                let e = format!("{e:#}");
                if last.as_ref() != Some(&e) {
                    tracing::warn!("{e}");
                    *last = Some(e);
                }
            }
        }
        Some(r)
    }

    pub async fn start_if_wanted(&self) -> Result<()> {
        let p = self.persisted.lock().await;
        if p.want_running && p.token.is_some() && self.session.lock().await.is_none() {
            self.start_locked(&p).await?;
        }
        Ok(())
    }

    pub async fn up(self: &Arc<Self>, req: UpRequest) -> Result<()> {
        let me = self.clone();
        to_the_end(async move { me.join(req, false).await }).await
    }

    /// `own`: the server runs on this device, which made the invite itself
    async fn join(&self, req: UpRequest, own: bool) -> Result<()> {
        let mut p = self.persisted.lock().await;
        let previous = p.clone();
        if let Err(e) = self.register(&mut p, req, own).await {
            // Registered, but it could not be saved: going back to the token
            // this device had there would be of no use
            let renewed = previous.token.is_some()
                && p.token.is_some()
                && p.token != previous.token
                && p.private_key == previous.private_key;
            if !renewed {
                *p = previous;
            }
            if p.want_running && p.token.is_some() && self.session.lock().await.is_none() {
                let _ = self.start_locked(&p).await;
            }
            return Err(e);
        }
        self.stop_session().await;
        let Err(e) = self.start_locked(&p).await else {
            return Ok(());
        };
        // Joined, but not connected: back to the network that was, unless it
        // is the same one or its server is no more. The new one stays saved.
        if previous.want_running
            && previous.server != p.server
            && previous.private_key != p.private_key
            && let Some(was) = previous.current()
        {
            p.load_profile(&was);
            p.prefs = previous.prefs;
            if let Err(e) = p.save(&self.state_path) {
                tracing::warn!("{e:#}");
            }
            let _ = self.start_locked(&p).await;
        }
        Err(e)
    }

    /// Makes this device a member of the server's network, and that the
    /// current one in `p`. On an error `p` may be anything, and the session
    /// may have ended: `join` sees to both.
    async fn register(&self, p: &mut Persisted, mut req: UpRequest, own: bool) -> Result<()> {
        let mut invite_reality = None;
        let mut target = match req
            .invite
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(code) => {
                let invite = retail_proto::invite::Invite::decode(code).map_err(|e| anyhow!(e))?;
                req.auth_key = Some(invite.key.clone());
                // The address ends up in terminals and status: host:port, nothing else
                if invite.addrs.iter().any(|a| {
                    a.chars()
                        .any(|c| c.is_control() || c.is_whitespace() || c == '/')
                }) {
                    anyhow::bail!("the invite code is damaged");
                }
                let pin = match &invite.pin {
                    Some(p) => Some(
                        retail_proto::invite::decode_pin(p)
                            .context("the invite code is damaged")?,
                    ),
                    None => None,
                };
                invite_reality = invite.reality.clone();
                crate::http::Target {
                    url: format!("https://{}", invite.addrs[0]),
                    pin,
                    alts: invite.addrs[1..].to_vec(),
                    reality: invite
                        .reality
                        .as_ref()
                        .and_then(crate::reality::Params::from_invite),
                    fronts: invite.fronts.clone(),
                }
            }
            None => crate::http::Target::url(control::normalize_server(&req.server)?),
        };
        let server = target.url.clone();
        // The same server at a new address (moved, or restored from a backup
        // on another device) has the same key: this device stays the same
        // member, with its address and name, rather than joining anew
        if let Some(pin) = target.pin.map(|k| retail_proto::invite::encode_pin(&k))
            && (p.server.as_deref() != Some(server.as_str())
                || own && p.server_pin.as_deref() != Some(pin.as_str()))
        {
            let current = p.token.is_some() && p.server_pin.as_deref() == Some(pin.as_str());
            let saved = p
                .saved
                .iter()
                .find(|s| s.server_pin.as_deref() == Some(pin.as_str()) && s.token.is_some())
                .cloned();
            if current || saved.is_some() {
                let old = if current {
                    p.server.clone().unwrap_or_default()
                } else {
                    saved.as_ref().map(|s| s.server.clone()).unwrap_or_default()
                };
                tracing::info!("{old} is now at {server}");
                if !current {
                    self.stop_session().await;
                    p.remember_current();
                    p.clear_current();
                    if let Some(s) = &saved {
                        p.load_profile(s);
                    }
                }
                p.saved.retain(|s| s.server != old);
                p.server = Some(server.clone());
            }
        }
        // This device's own server was replaced (restored from a backup) by
        // one with another key at the same address: what is registered with
        // the old one is void. Only for its own; an invite from elsewhere
        // that names another key is refused below.
        if own {
            let pin = target.pin.as_ref().map(retail_proto::invite::encode_pin);
            if p.server.as_deref() == Some(server.as_str()) && p.server_pin != pin {
                self.stop_session().await;
                p.clear_current();
            }
            p.saved
                .retain(|s| s.server != server || s.server_pin == pin);
        }
        // Joining another server keeps the current one in the saved list, to
        // switch back to, and goes back to it if joining fails
        if p.token.is_some() && p.server.as_deref() != Some(server.as_str()) {
            self.stop_session().await;
            p.remember_current();
            p.clear_current();
        }
        // A server joined before: same key, so it keeps this device's node and address
        if p.token.is_none()
            && let Some(saved) = p.saved.iter().find(|s| s.server == server).cloned()
        {
            p.load_profile(&saved);
        }
        let secret = p.ensure_private_key();

        let registered_here = p.token.is_some() && p.server.as_deref() == Some(server.as_str());
        if registered_here
            && req.invite.as_deref().is_none_or(|s| s.trim().is_empty())
            && let Some(t) = p.target()
        {
            // Keep the pin and addresses from the original invite, also with a new key
            target = t;
        }
        if !registered_here || req.auth_key.is_some() {
            let auth_key = req.auth_key.clone().ok_or_else(|| {
                anyhow!(
                    "this node is not registered with {server}; pass --auth-key or an invite code"
                )
            })?;
            let hostname = req
                .hostname
                .clone()
                .or_else(|| p.hostname.clone())
                .unwrap_or_else(default_hostname);
            // Proves this device is the one registered with the key
            let token = p
                .token
                .clone()
                .filter(|_| p.server.as_deref() == Some(server.as_str()));
            if token.is_some() {
                // A stored token goes only to the server it belongs to: one that
                // proves the stored pin, or holds the REALITY key saved with the
                // registration. An invite can name any pin and any REALITY key
                // next to this server's address, so neither may come from it.
                if target.pin.as_ref().map(retail_proto::invite::encode_pin) != p.server_pin {
                    anyhow::bail!(
                        "this invite names a different server key than the one {server} had when this device joined"
                    );
                }
                invite_reality = p.server_reality.clone();
                target.reality = invite_reality
                    .as_ref()
                    .and_then(crate::reality::Params::from_invite);
            }
            let resp = control::register_again(
                &target,
                &RegisterRequest {
                    auth_key,
                    node_key: Key(PublicKey::from(&secret).to_bytes()),
                    hostname: hostname.clone(),
                    os: std::env::consts::OS.to_string(),
                    token,
                    key_proof: None,
                    configurable_mesh: true,
                },
                secret.to_bytes(),
            )
            .await?;
            tracing::info!(ip = %resp.ip, node_id = resp.node_id, "registered with {server}");
            p.server = Some(server);
            p.server_pin = target.pin.as_ref().map(retail_proto::invite::encode_pin);
            p.server_alts = target.alts.clone();
            p.server_reality = invite_reality;
            p.server_fronts = target.fronts.clone();
            p.token = Some(resp.token);
            p.node_id = Some(resp.node_id);
            p.ip = Some(resp.ip);
            p.prefix_len = Some(resp.prefix_len);
            p.hostname = Some(hostname);
            if let Some(code) = req
                .invite
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                p.invite = Some(code.to_string());
            }
        }
        p.want_running = true;
        p.remember_current();
        p.save(&self.state_path)?;
        if own {
            self.ssh.keep(&p.public_keys());
            self.trust.keep(&p.public_keys());
        }
        Ok(())
    }

    pub async fn down(&self) -> Result<()> {
        let mut p = self.persisted.lock().await;
        p.want_running = false;
        p.save(&self.state_path)?;
        self.stop_session().await;
        Ok(())
    }

    /// Disconnects and forgets the current registration and its key (it
    /// leaves the saved servers too), so the next `up` creates a new node
    pub async fn logout(&self) -> Result<()> {
        let mut p = self.persisted.lock().await;
        self.stop_session().await;
        if let Some(server) = p.server.clone() {
            p.saved.retain(|s| s.server != server);
        }
        let _ = std::fs::remove_dir_all(helper_dir(&self.opts.state_dir, &p));
        p.clear_current();
        self.show(&p, None);
        p.save(&self.state_path)?;
        self.ssh.keep(&p.public_keys());
        self.trust.keep(&p.public_keys());
        self.set_error(None);
        Ok(())
    }

    /// Leaves the current server (kept in the saved list) and connects to a
    /// saved one with its own registration, no invite needed
    pub async fn switch_server(self: &Arc<Self>, server: &str) -> Result<()> {
        let (me, server) = (self.clone(), server.to_string());
        to_the_end(async move { me.switch_to(&server).await }).await
    }

    async fn switch_to(&self, server: &str) -> Result<()> {
        let mut p = self.persisted.lock().await;
        if p.token.is_some() && p.server.as_deref() == Some(server) {
            p.want_running = true;
            p.save(&self.state_path)?;
            if self.session.lock().await.is_none() {
                self.start_locked(&p).await?;
            }
            return Ok(());
        }
        let target = p
            .saved
            .iter()
            .find(|s| s.server == server)
            .cloned()
            .with_context(|| format!("{server} is not a saved server"))?;
        self.stop_session().await;
        p.remember_current();
        p.clear_current();
        p.load_profile(&target);
        p.want_running = true;
        p.save(&self.state_path)?;
        tracing::info!("switched to {server}");
        self.start_locked(&p).await
    }

    /// Removes a saved server; the current one is logged out of
    pub async fn forget_server(&self, server: &str) -> Result<()> {
        let current = self.persisted.lock().await.server.as_deref() == Some(server);
        if current {
            return self.logout().await;
        }
        let mut p = self.persisted.lock().await;
        let before = p.saved.len();
        p.saved.retain(|s| s.server != server);
        if p.saved.len() == before {
            anyhow::bail!("{server} is not a saved server");
        }
        p.save(&self.state_path)?;
        self.ssh.keep(&p.public_keys());
        self.trust.keep(&p.public_keys());
        Ok(())
    }

    /// This device's key in the current network, and its session if it is
    /// connected
    async fn ssh_session(&self) -> Result<(Key, Option<(Arc<Engine>, watch::Receiver<bool>)>)> {
        let p = self.persisted.lock().await;
        let me = p.token.as_ref().and_then(|_| p.public_key());
        let session = self.session.lock().await;
        let session = session.as_ref();
        Ok((
            me.context("not in a network")?,
            session.map(|s| (s.engine.clone(), s.stop.subscribe())),
        ))
    }

    /// The same for what the user decides here. That does not wait until
    /// joining or leaving a network is done, which can take a while with
    /// terminals still open.
    async fn ssh_deciding(&self) -> Result<(Key, Option<Arc<Engine>>)> {
        let wait = tokio::time::sleep(Duration::from_millis(200));
        let session = tokio::select! {
            s = self.ssh_session() => Some(s?),
            _ = wait => None,
        };
        let session = match (session, self.shown_as()) {
            // The network the user sees meanwhile, not the one being joined
            (None, Some(me)) => return Ok((me, None)),
            (None, None) => self.ssh_session().await?,
            (Some(s), _) => s,
        };
        Ok((session.0, session.1.map(|(engine, _)| engine)))
    }

    /// This device's key in the network that `status` tells of while the
    /// settings are locked
    fn shown_as(&self) -> Option<Key> {
        let last = self.last_status.lock().unwrap();
        last.as_ref()?.self_node.as_ref().map(|n| n.node_key)
    }

    pub async fn ssh_access(&self, caller: Caller, req: SshAccess) -> Result<()> {
        let (me, _) = self.ssh_deciding().await?;
        self.ssh.set_access(&me, caller, req).await
    }

    pub async fn ssh_device(&self, caller: Caller, req: SshDeviceRequest) -> Result<()> {
        let (me, engine) = self.ssh_deciding().await?;
        let engine = engine.as_deref();
        self.ssh
            .set_device(&me, caller, &req.device, engine, req.action)
    }

    pub async fn ssh_answer(&self, caller: Caller, id: u64, answer: SshAnswer) -> Result<()> {
        let (me, _) = self.ssh_deciding().await?;
        self.ssh.answer(&me, caller, id, answer)
    }

    /// What the user decides about changes by the server
    pub async fn trust(&self, action: TrustAction) -> Result<()> {
        let (me, engine) = self.ssh_deciding().await?;
        self.trust.act(&me, action)?;
        if let Some(engine) = engine {
            crate::waiting(|| engine.judge_again());
        }
        Ok(())
    }

    pub fn ssh_end(&self, id: u64) {
        self.ssh.end_session(id);
    }

    /// Asks a device for a terminal. The steps come out of the receiver, and
    /// dropping that gives up.
    pub async fn ssh_open(&self, req: SshOpen) -> Result<mpsc::Receiver<SshOpening>> {
        let (me, session) = self.ssh_session().await?;
        let (engine, mut stop) = session.context("not connected")?;
        let (tell, steps) = mpsc::channel(4);
        let ssh = self.ssh.clone();
        tokio::spawn(async move {
            let opened = tokio::select! {
                o = ssh.open(&engine, &me, req, &tell) => o,
                _ = stop.wait_for(|s| *s) => Err(anyhow::anyhow!("disconnected")),
            };
            drop(engine);
            let last = opened.map_or_else(crate::ssh::failed, SshOpening::Ready);
            let _ = tell.send(last).await;
        });
        Ok(steps)
    }

    /// The connection a ticket is for, and what ends it
    pub async fn ssh_take(&self, ticket: &str) -> Result<SshCarry> {
        let (_, session) = self.ssh_session().await?;
        let (_, stop) = session.context("not connected")?;
        let conn = self
            .ssh
            .take(ticket)
            .context("this has been used or is too late")?;
        Ok(SshCarry {
            ssh: self.ssh.clone(),
            conn,
            stop,
        })
    }

    /// Whether a terminal is open, from here or on this device
    pub fn ssh_in_use(&self) -> bool {
        self.ssh.in_use()
    }

    /// Whether something would break if the daemon ended now: a terminal, or
    /// a file on its way here
    pub fn in_use(&self) -> bool {
        self.ssh_in_use() || self.files.in_use()
    }

    /// Changes user settings, applied at once when the tunnel is up
    /// `admin`: the request came from an administrator/root
    pub async fn set_prefs(&self, req: PrefsRequest, admin: bool) -> Result<()> {
        let mut p = self.persisted.lock().await;
        let mut session = self.session.lock().await;
        let sets_exit = req.exit_node.is_some() || req.advertise_exit_node.is_some();
        let mut prefs = p.prefs.clone();
        if let Some(name) = req.exit_node.as_deref().map(str::trim) {
            prefs.exit_node = if name.is_empty() || name.eq_ignore_ascii_case("none") {
                None
            } else {
                let engine = &session
                    .as_ref()
                    .context("connect first: exit nodes are looked up in the network")?
                    .engine;
                let (key, hostname, offers) = engine.find_peer(name)?;
                if !offers {
                    anyhow::bail!(
                        "{hostname} does not offer itself as an exit node (on it: retail set --advertise-exit-node)"
                    );
                }
                Some(key)
            };
        }
        if let Some(on) = req.advertise_exit_node {
            prefs.advertise_exit_node = on;
        }
        if let Some(on) = req.open_router_port {
            prefs.open_router_port = on;
        }
        if let Some(routes) = &req.advertise_routes {
            prefs.advertise_routes =
                retail_proto::route::parse_routes(routes).map_err(anyhow::Error::msg)?;
        }
        if let Some(mb) = req.memory_limit_mb {
            prefs.memory_limit_mb = (mb > 0).then_some(mb);
        }
        if let Some(mbit) = req.upload_limit_mbit {
            prefs.upload_limit_mbit = (mbit > 0).then_some(mbit);
        }
        if let Some(on) = req.relay_for_others {
            prefs.relay_for_others = on;
        }
        if let Some(on) = req.steady_wifi {
            prefs.steady_wifi = on;
        }
        if let Some(proxy) = req.proxy.as_deref().map(str::trim) {
            prefs.proxy = match proxy {
                "" | "auto" => None,
                "off" | "none" | "direct" => Some("off".into()),
                url => {
                    crate::proxy::Proxy::parse(url)
                        .with_context(|| format!("not a proxy address: {url}"))?;
                    Some(url.to_string())
                }
            };
            // Any user who may control retail can set a proxy; only an
            // administrator's may receive a Windows sign-in, which would
            // otherwise be another user's or the computer's
            prefs.proxy_sign_in = admin && prefs.proxy.as_deref().is_some_and(|p| p != "off");
        }
        if let Some(on) = req.auto_update {
            prefs.auto_update = on;
        }
        if prefs.exit_node.is_some() && prefs.advertise_exit_node {
            anyhow::bail!("a device cannot use an exit node and be one at the same time");
        }
        let restart = prefs.memory_limit_mb != p.prefs.memory_limit_mb;
        let start_update = prefs.auto_update && !p.prefs.auto_update;
        let mut next = p.clone();
        next.prefs = prefs;

        if restart && p.want_running && p.token.is_some() {
            let was_running = session.is_some();
            drop(session);
            // Buffer sizes are fixed when the data plane starts
            self.stop_session().await;
            if req.proxy.is_some() {
                crate::proxy::set_preference(next.prefs.proxy.as_deref(), next.prefs.proxy_sign_in);
            }
            let result = self
                .start_locked_with_exit(&next, true)
                .await
                .and_then(|()| next.save(&self.state_path));
            if let Err(error) = result {
                self.stop_session().await;
                if req.proxy.is_some() {
                    crate::proxy::set_preference(p.prefs.proxy.as_deref(), p.prefs.proxy_sign_in);
                }
                if was_running && let Err(restore) = self.start_locked(&p).await {
                    return Err(
                        error.context(format!("restoring the previous session: {restore:#}"))
                    );
                }
                return Err(error);
            }
        } else if let Some(s) = session.as_mut() {
            let apply = |s: &mut Session, prefs: &Prefs| {
                apply_exit_prefs(&s.engine, &mut s.exit_routes, &s.gateway, prefs)
            };
            let result = if sets_exit {
                apply(s, &next.prefs).and_then(|()| next.save(&self.state_path))
            } else {
                next.save(&self.state_path)
            };
            if let Err(error) = result {
                if sets_exit && let Err(restore) = apply(s, &p.prefs) {
                    self.set_error(Some(format!(
                        "restoring previous exit-node settings: {restore:#}"
                    )));
                    return Err(error.context(format!(
                        "restoring previous exit-node settings: {restore:#}"
                    )));
                }
                return Err(error);
            }
            apply_session_prefs(&s.engine, &next.prefs);
        } else {
            next.save(&self.state_path)?;
        }
        *p = next;
        if req.proxy.is_some() {
            crate::proxy::set_preference(p.prefs.proxy.as_deref(), p.prefs.proxy_sign_in);
        }
        if start_update {
            self.updater.look.notify_one();
        }
        self.device_port.set_wanted(p.prefs.open_router_port);
        Ok(())
    }

    /// Until another device offers a file
    #[cfg(target_os = "android")]
    pub async fn file_offered(&self) {
        self.files.arrived.notified().await;
    }

    pub fn decline_file(&self, id: u64) -> bool {
        self.files.decline(id)
    }

    /// The offer, and the file's bytes as they come
    pub fn accept_file(&self, id: u64) -> Result<(retail_proto::api::FileOffer, axum::body::Body)> {
        let from = self.files.from(id);
        let accepted = self.files.accept(id);
        let accepted = accepted.context("that file is no longer offered")?;
        if let Some(from) = from {
            self.trust.took_file(from);
        }
        Ok(accepted)
    }

    /// The accepted file is where it belongs, whole
    pub fn file_saved(&self, id: u64) {
        self.files.saved(id);
    }

    pub async fn wake(&self, name: &str) -> Result<Vec<String>> {
        let session = self.session.lock().await;
        session
            .as_ref()
            .context("connect first: devices are woken through the network")?
            .engine
            .wake(name)
    }

    pub async fn auto_update(&self) -> bool {
        self.persisted.lock().await.prefs.auto_update
    }

    pub async fn server_status(&self) -> ServerStatus {
        let mut s = self.host.status().await;
        // The settings stay locked for a while when this device joins a network
        let own = tokio::time::timeout(STATUS_WAIT, self.own_node()).await;
        if let Ok(Some((id, _, in_use))) = own {
            (s.own, s.own_in_use) = (Some(id), in_use);
        } else if !s.running
            && let Some(pin) = self.host.saved_pin()
            && let Ok(p) = tokio::time::timeout(STATUS_WAIT, self.persisted.lock()).await
        {
            // Turned off: nobody is in it, but it is still the one joined
            s.own_in_use = p.server_pin == Some(pin);
        }
        s
    }

    /// This device in the network it hosts: its id and key there, and whether
    /// that is the network it uses now. Known while it is disconnected or in
    /// another network, too.
    async fn own_node(&self) -> Option<(i64, Key, bool)> {
        let hosted = self.host.hosted().await?;
        let (current, all) = {
            let p = self.persisted.lock().await;
            let node = |p: &Profile| {
                hosted
                    .is(Some(&p.server), p.server_pin.as_deref())
                    .then(|| p.node_id.zip(p.public_key()))
                    .flatten()
            };
            let current = p.current().as_ref().and_then(node);
            let all = current.into_iter().chain(p.saved.iter().filter_map(node));
            (current, all.collect())
        };
        let own = self.host.known(all).await?;
        Some((own.0, own.1, current == Some(own)))
    }

    pub async fn set_mesh_cidr(&self, cidr: &str) -> Result<()> {
        let cidr = cidr.parse().map_err(anyhow::Error::msg)?;
        retail_proto::mesh::validate(cidr).map_err(anyhow::Error::msg)?;
        self.host
            .set_mesh_cidr(cidr, self.own_mesh_cidr().await)
            .await
    }

    /// Starts the server on this device and, unless told otherwise, makes
    /// this device the network's first member.
    pub async fn server_start(self: &Arc<Self>, req: ServerStartRequest) -> Result<()> {
        let me = self.clone();
        to_the_end(async move { me.start_hosting(req).await }).await
    }

    async fn start_hosting(&self, req: ServerStartRequest) -> Result<()> {
        self.host.start(&req).await?;
        if !req.join {
            return Ok(());
        }
        let own = self.host.local_url().await;
        let pin = self.host.pin().await;
        // Its own server at the same address may hold other data now (a
        // restored backup): only the same certificate is the same network,
        // and it may not know this device, or only an older token of it
        let token = {
            let p = self.persisted.lock().await;
            let same = own.is_some() && p.server == own && p.server_pin == pin;
            p.token.clone().filter(|_| same)
        };
        let joined = match token {
            Some(t) => self.host.accepts(&t).await,
            None => false,
        };
        if joined {
            {
                let p = self.persisted.lock().await;
                if self.session.lock().await.is_none() && p.want_running {
                    self.start_locked(&p).await?;
                }
            }
            self.exempt_own_node().await;
            return Ok(());
        }
        let code = self.host.self_invite().await?;
        let req = UpRequest {
            invite: Some(code),
            ..Default::default()
        };
        self.join(req, true).await?;
        self.exempt_own_node().await;
        Ok(())
    }

    /// The device hosting the network never expires from it, even when it
    /// joined before hosting devices were exempt
    pub async fn exempt_own_node(&self) {
        if let Some((id, key, _)) = self.own_node().await
            && let Err(e) = self.host.keep_forever(id, &key).await
        {
            tracing::debug!("exempting this device from key expiry: {e:#}");
        }
    }

    /// This device's mesh address while it is a member of the network it hosts
    pub async fn own_mesh_ip(&self) -> Option<std::net::Ipv4Addr> {
        let hosted = self.host.hosted().await?;
        let p = self.persisted.lock().await;
        let running = self.session.lock().await.is_some();
        (running && hosted.is(p.server.as_deref(), p.server_pin.as_deref()))
            .then_some(p.ip)
            .flatten()
    }

    /// Removes a device, but not this one: else a device allowed to manage
    /// could cut the server's own off
    pub async fn server_delete_other(&self, id: i64, revoke_invite: bool) -> Result<bool> {
        if self.own_node().await.is_some_and(|(own, ..)| own == id) {
            anyhow::bail!("the server's own device stays");
        }
        self.host.delete_node(id, revoke_invite).await
    }

    /// Revokes an invite and removes the devices that joined with it, but for
    /// those in `keep` and this one, which hosts the network
    pub async fn server_remove_invited(&self, invite: i64, mut keep: Vec<i64>) -> Result<bool> {
        keep.extend(self.own_node().await.map(|(id, ..)| id));
        self.host.remove_invited(invite, &keep).await
    }

    pub async fn own_mesh_cidr(&self) -> Option<Ipv4Net> {
        let hosted = self.host.hosted().await?;
        let p = self.persisted.lock().await;
        if !hosted.is(p.server.as_deref(), p.server_pin.as_deref()) {
            return None;
        }
        self.session
            .lock()
            .await
            .as_ref()
            .map(|s| s.engine.mesh_cidr())
    }

    pub async fn server_stop(&self) -> Result<()> {
        self.host.stop().await
    }

    /// A phone's configuration for the WireGuard app. Its tunnel ends here,
    /// so this device must be in the network it hosts.
    pub async fn server_wireguard(
        &self,
        req: retail_proto::api::WireguardRequest,
    ) -> Result<retail_proto::api::WireguardResponse> {
        anyhow::ensure!(
            self.own_mesh_ip().await.is_some(),
            "connect this device to its own network first: phones connect through it"
        );
        let hub = self.persisted.lock().await.public_key();
        let hub = hub.context("this device has no key yet")?;
        self.host.wireguard(&req, hub).await
    }

    /// Tells the server hosted here which phones are connected
    pub async fn report_wireguard(&self) {
        let keys = match self.session.lock().await.as_ref() {
            Some(s) => s.engine.plain_online(),
            None => Vec::new(),
        };
        self.host.set_wireguard_online(&keys).await;
    }

    pub async fn server_invite(&self, req: InviteRequest) -> Result<InviteResponse> {
        self.host.invite(&req).await
    }

    /// Bytes sent and received so far, with all devices, and passed on
    /// between others
    pub async fn traffic(&self) -> u64 {
        if let Some(s) = self.session.lock().await.as_ref() {
            self.usage.record(&s.engine.peer_status());
        }
        let t = self.usage.total();
        t.tx_bytes + t.rx_bytes + retail_control::passed_on::total()
    }

    /// Samples traffic for the totals, and saves them now and then
    pub fn spawn_usage(self: &Arc<Self>) {
        let me = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(30));
            for n in 0u64.. {
                tick.tick().await;
                if let Some(s) = me.session.lock().await.as_ref() {
                    me.usage.record(&s.engine.peer_status());
                }
                if n % 10 == 9 {
                    me.usage.save();
                }
            }
        });
    }

    /// Keeps a Mac's Wi-Fi on its channel during streams (`awdl.rs`)
    #[cfg(target_os = "macos")]
    pub fn spawn_steady_wifi(self: &Arc<Self>) {
        let me = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let received = if me.persisted.lock().await.prefs.steady_wifi {
                    me.session
                        .lock()
                        .await
                        .as_ref()
                        .map(|s| s.engine.peer_status().iter().map(|p| p.rx_bytes).sum())
                } else {
                    None
                };
                let me = me.clone();
                // It may run a program and waits for the system
                let _ = tokio::task::spawn_blocking(move || {
                    me.steady_wifi.lock().unwrap().second(received);
                })
                .await;
            }
        });
    }

    /// The daemon is exiting: the session ends, and hosting and the helper
    /// node stop without being turned off, so their router ports and firewall
    /// rule go now and come back at the next start
    pub async fn shutdown(&self) {
        #[cfg(target_os = "macos")]
        self.steady_wifi.lock().unwrap().close();
        self.stop_session().await;
        self.usage.save();
        self.host.halt().await;
        self.helper.halt().await;
    }

    async fn stop_session(&self) {
        let _teardown = self.teardown.lock().await;
        // Out of its slot first, so status and settings do not wait for the teardown
        let Some(mut s) = self.session.lock().await.take() else {
            return;
        };
        #[cfg(target_os = "android")]
        crate::android::closing();
        // A session that broke must still end: nothing starts another one before
        let count = || self.usage.record(&s.engine.peer_status());
        if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(count)) {
            tracing::error!("the session's usage is not counted: {}", panicked(p));
        }
        self.usage.end_session();
        let _ = s.stop.send(true);
        let graceful = &mut s.graceful;
        let _ = tokio::time::timeout(GRACEFUL_STOP, async {
            while graceful.join_next().await.is_some() {}
        })
        .await;
        s.graceful.shutdown().await;
        // Wait for every task so the TUN device is released before a new session reuses its name
        s.tasks.shutdown().await;
        self.files.clear();
        let _ = s.route_task.await;
        for t in s.threads {
            let _ = tokio::task::spawn_blocking(move || t.join()).await;
        }
        drop(s.exit_routes);
        drop(s.gateway);
        drop(s.engine);
        tracing::info!("session stopped");
    }

    async fn start_locked(&self, p: &Persisted) -> Result<()> {
        self.start_locked_with_exit(p, false).await
    }

    async fn start_locked_with_exit(&self, p: &Persisted, require_exit: bool) -> Result<()> {
        self.set_error(None);
        let started = self.start_session(p, require_exit).await;
        let mut session = self.session.lock().await;
        let done = match started {
            Ok(s) => {
                *session = Some(s);
                Ok(())
            }
            Err(e) => {
                self.set_error(Some(format!("{e:#}")));
                Err(e)
            }
        };
        self.show(p, session.as_ref());
        done
    }

    /// What `status` tells from now on while the settings are locked
    fn show(&self, p: &Persisted, session: Option<&Session>) -> StatusResponse {
        let st = self.status_of(p, session);
        *self.last_status.lock().unwrap() = Some(st.clone());
        st
    }

    async fn start_session(&self, p: &Persisted, require_exit: bool) -> Result<Session> {
        drop(self.teardown.lock().await);
        let target = p.target().context("not registered")?;
        let server = target.url.clone();
        let token = p.token.clone().context("not registered")?;
        let secret = p.secret().context("missing private key")?;
        let key = Key(PublicKey::from(&secret).to_bytes());
        let engine = Arc::new(
            Engine::new(EngineConfig {
                private_key: secret,
                ip: p.ip.context("no IP assigned")?,
                prefix_len: p.prefix_len.unwrap_or(MESH_PREFIX_LEN),
                listen_port: self.opts.listen_port,
                tun_name: self.opts.tun_name.clone(),
                memory_limit_mb: p.prefs.memory_limit_mb.or(self.opts.memory_limit_mb),
            })
            .await?,
        );
        engine.set_trust(self.trust.clone());
        // A hosted network's router ports follow the port the engine really got
        let port = engine.listen_port();
        self.host
            .wg_port
            .send_if_modified(|p| std::mem::replace(p, port) != port);
        let (tun, tun_index) = engine.tun_device();
        let mesh = engine.mesh_cidr();
        // Weak: the session's end must free the engine and its TUN device
        let weak = Arc::downgrade(&engine);
        let userspace: crate::exit::Userspace = Box::new(move |on| match weak.upgrade() {
            Some(engine) => engine.set_userspace_forwarding(on),
            None => Ok(()),
        });
        let gateway = Arc::new(std::sync::Mutex::new(GatewayState {
            forwarding: Gateway::new(&tun, tun_index, mesh, userspace),
            wanted_exit: false,
        }));
        let mut exit_routes = None;
        let mut last_route_error = None;
        if let Err(e) = apply_exit_prefs(&engine, &mut exit_routes, &gateway, &p.prefs) {
            if require_exit {
                return Err(e);
            }
            // A daemon restart should still restore the mesh if exit setup fails.
            let message = format!("{e:#}");
            tracing::warn!("{message}");
            if gateway.lock().unwrap().wanted_exit {
                last_route_error = Some(message.clone());
            }
            self.set_error(Some(message));
        }
        apply_session_prefs(&engine, &p.prefs);

        let mut tasks = JoinSet::new();
        let stun = control::default_stun_server(&server);
        let (stop, _) = watch::channel(false);
        let mut threads = Vec::new();
        for stage in engine.data_plane_tasks() {
            threads.push(self.spawn_thread(stage, stop.subscribe())?);
        }
        self.spawn(
            &mut tasks,
            "timers",
            engine.clone().timer_loop(),
            stop.subscribe(),
        );
        self.spawn(
            &mut tasks,
            "streams",
            engine.clone().smooth_loop(),
            stop.subscribe(),
        );
        self.spawn(
            &mut tasks,
            "network",
            engine.clone().watch_network(),
            stop.subscribe(),
        );
        self.spawn(
            &mut tasks,
            "magicdns",
            engine.clone().dns_loop(),
            stop.subscribe(),
        );
        let mut graceful = JoinSet::new();
        self.spawn(
            &mut graceful,
            "helper-role",
            crate::helper_role::run(
                engine.clone(),
                helper_dir(&self.opts.state_dir, p),
                stop.subscribe(),
            ),
            stop.subscribe(),
        );
        self.spawn(
            &mut tasks,
            "discovery",
            engine.clone().discovery_loop(stun),
            stop.subscribe(),
        );
        let (control_engine, events, control_stop) =
            (engine.clone(), self.events.clone(), stop.subscribe());
        tasks.spawn(async move {
            let run = control::control_loop(control_engine, target, token, key);
            let event = match caught(run).await {
                Ok(next) => SessionEvent::Readdress(next, control_stop),
                Err(e) => {
                    tracing::error!("control stopped: {e:#}");
                    SessionEvent::Failed("control", control_stop)
                }
            };
            let _ = events.send(event);
        });
        self.spawn(
            &mut tasks,
            "files",
            crate::files::serve(engine.clone(), self.files.clone(), stop.subscribe()),
            stop.subscribe(),
        );
        if let Some(me) = p.public_key() {
            // Terminals are closed with the session
            let ssh = self.ssh.clone().serve(engine.clone(), me, stop.subscribe());
            self.spawn(&mut graceful, "ssh", ssh, stop.subscribe());
        }
        tasks.spawn(
            self.device_port
                .run(engine.listen_port(), self.host.hosting.subscribe()),
        );
        // The router's mapping (the hosted network's, or this device's own) is
        // this device's public endpoint
        let (mut public_wg, mut own) = (
            self.host.public_wg.subscribe(),
            self.device_port.public.subscribe(),
        );
        let e = engine.clone();
        tasks.spawn(async move {
            loop {
                let hosted = *public_wg.borrow_and_update();
                let eps: Vec<std::net::SocketAddr> =
                    hosted.or(*own.borrow_and_update()).into_iter().collect();
                e.set_extra_endpoints(eps);
                tokio::select! {
                    r = public_wg.changed() => if r.is_err() { break },
                    r = own.changed() => if r.is_err() { break },
                }
            }
        });
        // Registering the domain runs system tools, which can take a moment
        let dns_tun = tun.clone();
        let dns_ip = retail_proto::mesh::dns_ip(mesh);
        let dns = tokio::task::spawn_blocking(move || {
            crate::magicdns::SystemDns::configure(&dns_tun, dns_ip)
        })
        .await
        .ok()
        .flatten();
        *self.conflict.lock().unwrap() = None;
        let (conflict, peers) = (self.conflict.clone(), Arc::downgrade(&engine));
        tasks.spawn(crate::route_watch::watch(
            tun.clone(),
            mesh,
            engine.self_ip(),
            move || peers.upgrade().map_or_else(Vec::new, |e| e.peer_ips()),
            move |c| *conflict.lock().unwrap() = c,
        ));
        // Routes and forwarding follow the netmap: what peers route, and what
        // the server approved for this device
        let mut routes = engine.subscribe_routes();
        let engine_weak = Arc::downgrade(&engine);
        let (gw, last_error) = (gateway.clone(), self.last_error.clone());
        let mut routes_stop = stop.subscribe();
        let route_task = tokio::spawn(async move {
            let mut subnets = SubnetRoutes::new(&tun, tun_index);
            while !*routes_stop.borrow_and_update() {
                let state = routes.borrow_and_update().clone();
                let gw = gw.clone();
                let Some(engine) = engine_weak.upgrade() else {
                    break;
                };
                let result = tokio::task::spawn_blocking(move || {
                    let mut g = gw.lock().unwrap();
                    let forwarding = g
                        .reconcile(&engine, &state.own)
                        .context("routing networks for the mesh");
                    let retry = g.wanted_exit && !g.forwarding.exit();
                    drop(g);
                    drop(engine);
                    let routes = subnets.set(&state.accepted);
                    (forwarding.and(routes), subnets, retry)
                })
                .await;
                let Ok((result, back, retry)) = result else {
                    break;
                };
                subnets = back;
                if let Err(e) = result {
                    let message = format!("{e:#}");
                    if last_route_error.as_ref() != Some(&message) {
                        tracing::warn!("{message}");
                        *last_error.lock().unwrap() = Some(message.clone());
                    }
                    last_route_error = Some(message);
                } else if let Some(previous) = last_route_error.take() {
                    let mut error = last_error.lock().unwrap();
                    if error.as_ref() == Some(&previous) {
                        *error = None;
                    }
                }
                let changed = tokio::select! {
                    _ = routes_stop.changed() => break,
                    changed = routes.changed() => changed,
                    _ = tokio::time::sleep(GATEWAY_RETRY), if retry => Ok(()),
                };
                if changed.is_err() {
                    break;
                }
            }
        });
        // The server's addresses as it reports them, kept for the next start
        let mut addrs = engine.subscribe_server_addrs();
        let (persisted, state_path) = (self.persisted.clone(), self.state_path.clone());
        tasks.spawn(async move {
            while addrs.changed().await.is_ok() {
                let fresh = addrs.borrow_and_update().clone();
                let mut p = persisted.lock().await;
                if p.server.as_deref() != Some(server.as_str()) {
                    continue;
                }
                let merged = crate::control::merge_alts(&server, &fresh, &p.server_alts);
                if merged != p.server_alts {
                    p.server_alts = merged;
                    p.remember_current();
                    if let Err(e) = p.save(&state_path) {
                        tracing::warn!("saving the server's addresses: {e:#}");
                    }
                }
            }
        });
        // The same for the URLs that forward to it
        let mut fronts = engine.subscribe_server_fronts();
        let (persisted, state_path, server) = (
            self.persisted.clone(),
            self.state_path.clone(),
            p.server.clone(),
        );
        tasks.spawn(async move {
            while fronts.changed().await.is_ok() {
                let Some(fresh) = fronts.borrow_and_update().clone() else {
                    continue;
                };
                let mut p = persisted.lock().await;
                if p.server != server || p.server_fronts == fresh {
                    continue;
                }
                p.server_fronts = fresh;
                p.remember_current();
                if let Err(e) = p.save(&state_path) {
                    tracing::warn!("saving the server's addresses: {e:#}");
                }
            }
        });
        Ok(Session {
            engine,
            started: Instant::now(),
            tasks,
            graceful,
            route_task,
            threads,
            stop,
            exit_routes,
            gateway,
            _dns: dns,
        })
    }

    /// Runs a data-plane stage on its own OS thread with a single-threaded
    /// runtime, so the stage never migrates between cores and per-thread CPU
    /// in `top -H` maps directly to a stage.
    fn spawn_thread(
        &self,
        mut stage: Stage,
        mut stop: watch::Receiver<bool>,
    ) -> Result<std::thread::JoinHandle<()>> {
        let name = stage.name;
        let last_error = self.last_error.clone();
        let events = self.events.clone();
        let handle = std::thread::Builder::new()
            .name(format!("retail-{name}"))
            .stack_size(512 * 1024)
            .spawn(move || {
                let rt = match stage.prepare() {
                    Ok(rt) => rt,
                    Err(e) => {
                        *last_error.lock().unwrap() = Some(format!("{name}: {e}"));
                        let _ = events.send(SessionEvent::Failed(name, stop));
                        return;
                    }
                };
                let run = std::panic::AssertUnwindSafe(|| {
                    rt.block_on(async {
                        tokio::select! {
                            r = stage.task => r.and_then(|()| Err(anyhow::anyhow!("ended without an error"))),
                            r = stop.wait_for(|s| *s) => match r {
                                Ok(_) => Ok(()),
                                Err(_) => Err(anyhow::anyhow!("its session went away")),
                            },
                        }
                    })
                });
                // Stages have died with nothing in the log: say which and how
                let result = std::panic::catch_unwind(run).unwrap_or_else(|p| Err(panicked(p)));
                if let Err(e) = result {
                    // One stage stopping on purpose ends the others' channels
                    if *stop.borrow() {
                        tracing::debug!("{name} stopped with its session: {e:#}");
                        return;
                    }
                    tracing::error!("{name} stopped: {e:#}");
                    *last_error.lock().unwrap() = Some(format!("{name}: {e:#}"));
                    let _ = events.send(SessionEvent::Failed(name, stop));
                }
            })
            .with_context(|| format!("starting thread {name}"))?;
        Ok(handle)
    }

    /// Runs a session task, recording its error (if it ever returns one) for `status`
    fn spawn<F>(
        &self,
        tasks: &mut JoinSet<()>,
        name: &'static str,
        fut: F,
        stop: watch::Receiver<bool>,
    ) where
        F: Future<Output = Result<()>> + Send + 'static,
    {
        let last_error = self.last_error.clone();
        let events = self.events.clone();
        tasks.spawn(async move {
            if let Err(e) = caught(fut).await {
                if *stop.borrow() {
                    tracing::debug!("{name} stopped with its session: {e:#}");
                    return;
                }
                tracing::error!("{name} stopped: {e:#}");
                *last_error.lock().unwrap() = Some(format!("{name}: {e:#}"));
                let _ = events.send(SessionEvent::Failed(name, stop));
            }
        });
    }

    pub async fn status(&self) -> StatusResponse {
        let locks = || async { (self.persisted.lock().await, self.session.lock().await) };
        // While a session starts the settings stay locked for seconds; the
        // tray gives up after 3 s and would report retaild as not running
        let (p, session) = match tokio::time::timeout(STATUS_WAIT, locks()).await {
            Ok(l) => l,
            Err(_) => {
                let last = self.last_status.lock().unwrap().clone();
                match last {
                    // The last answer, as reconnecting
                    Some(last) => {
                        let me = last.self_node.as_ref().map(|n| n.node_key);
                        return StatusResponse {
                            control_connected: false,
                            ssh: me.map(|me| self.ssh.status(&me)),
                            trust: me.map(|me| self.trust.status(&me)),
                            ..last
                        };
                    }
                    None => locks().await,
                }
            }
        };
        self.show(&p, session.as_ref())
    }

    fn status_of(&self, p: &Persisted, session: Option<&Session>) -> StatusResponse {
        let engine = session.map(|s| &s.engine);
        let state = if p.token.is_none() {
            BackendState::NeedsLogin
        } else if engine.is_some() {
            BackendState::Running
        } else {
            BackendState::Stopped
        };
        let self_node = match (p.ip, p.public_key()) {
            (Some(ip), Some(node_key)) if p.token.is_some() => Some(SelfStatus {
                hostname: p.hostname.clone().unwrap_or_default(),
                ip,
                node_key,
                endpoints: engine.map(|e| e.current_endpoints()).unwrap_or_default(),
                dns_name: engine.map(|e| e.self_dns_name()).unwrap_or_default(),
                own: engine.and_then(|e| e.self_own()),
            }),
            _ => None,
        };
        let peers = engine.map_or_else(Vec::new, |e| {
            let mut peers = e.peer_status();
            self.usage.record(&peers);
            self.usage.fill(&mut peers);
            peers
        });
        let mut ssh =
            (p.token.as_ref().and_then(|_| p.public_key())).map(|me| self.ssh.status(&me));
        for r in ssh.iter_mut().flat_map(|s| &mut s.requests) {
            let peer = peers.iter().find(|p| p.node_key == r.node_key);
            r.path = peer.and_then(|p| p.path_reason);
        }
        let trust =
            (p.token.as_ref().and_then(|_| p.public_key())).map(|me| self.trust.status(&me));
        StatusResponse {
            state,
            server: p.server.clone(),
            control_connected: engine.is_some_and(|e| e.control_connected.load(Ordering::Relaxed)),
            self_node,
            peers,
            last_error: self.last_error.lock().unwrap().clone(),
            conflict: engine.and_then(|_| self.conflict.lock().unwrap().clone()),
            exit_routes_active: Some(session.is_some_and(|s| s.exit_routes.is_some())),
            prefs: Prefs {
                // Without the password: status needs no token
                proxy: p.prefs.proxy.as_deref().map(|u| {
                    crate::proxy::Proxy::parse(u).map_or_else(|| u.to_string(), |x| x.label())
                }),
                ..p.prefs.clone()
            },
            memory_peak: crate::memory::peak(),
            control_via: engine.and_then(|e| e.control_via()),
            servers: saved_servers(p),
            update: self.updater.status(),
            key_expires_at: engine.and_then(|e| e.key_state().0),
            key_expired: engine.is_some_and(|e| e.key_state().1),
            problem: engine
                .filter(|e| !e.control_connected.load(Ordering::Relaxed))
                .and_then(|e| e.control_problem()),
            router_port: self
                .device_port
                .state()
                .filter(|_| engine.is_some() && p.prefs.open_router_port),
            usage_total: Some(self.usage.total()),
            connected_secs: session.map(|s| s.started.elapsed().as_secs()),
            file_offers: engine.map_or_else(Vec::new, |e| {
                let we_own = e.self_own() == Some(true);
                let known = |ip| self.trust.takes_files(ip);
                self.files.offers(we_own, |ip| e.is_own(ip), known)
            }),
            ssh,
            trust,
            manage: engine.and_then(|e| e.manage()),
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
impl Backend {
    /// As while it joins a network, until what this returns is dropped
    pub async fn joining(&self) -> impl Sized + use<> {
        self.persisted.clone().lock_owned().await
    }

    /// In a network over `engine`, with nothing of the system changed
    pub async fn over(
        dir: PathBuf,
        engine: Arc<Engine>,
        key: [u8; 32],
        ssh: Arc<crate::ssh::Ssh>,
    ) -> Self {
        use base64::Engine as _;
        let mut b = Backend::new(Options {
            state_dir: dir,
            listen_port: 0,
            tun_name: None,
            memory_limit_mb: None,
        })
        .unwrap();
        b.ssh = ssh;
        {
            let mut p = b.persisted.lock().await;
            p.private_key = Some(base64::engine::general_purpose::STANDARD.encode(key));
            p.token = Some("token".into());
            p.ip = Some(engine.self_ip());
        }
        let mesh = Ipv4Net::new(engine.self_ip(), 24).unwrap();
        *b.session.lock().await = Some(Session {
            engine,
            started: Instant::now(),
            tasks: JoinSet::new(),
            graceful: JoinSet::new(),
            route_task: tokio::spawn(async {}),
            threads: Vec::new(),
            stop: watch::Sender::new(false),
            exit_routes: None,
            gateway: Arc::new(std::sync::Mutex::new(GatewayState {
                forwarding: Gateway::new("none", 0, mesh, Box::new(|_| Ok(()))),
                wanted_exit: false,
            })),
            _dns: None,
        });
        b
    }
}

/// The saved servers for `status`, with the current one marked (and listed
/// even when it was joined before servers were saved)
fn saved_servers(p: &Persisted) -> Vec<retail_proto::api::SavedServer> {
    let current = p.token.as_ref().and(p.server.as_deref());
    let mut out: Vec<_> = p
        .saved
        .iter()
        .map(|s| retail_proto::api::SavedServer {
            server: s.server.clone(),
            ip: if Some(s.server.as_str()) == current {
                p.ip
            } else {
                s.ip
            },
            current: Some(s.server.as_str()) == current,
        })
        .collect();
    if let Some(cur) = current
        && !out.iter().any(|s| s.current)
    {
        out.insert(
            0,
            retail_proto::api::SavedServer {
                server: cur.to_string(),
                ip: p.ip,
                current: true,
            },
        );
    }
    out
}

/// Select the exit peer only after the OS routes for it are installed.
const EXIT_FAILED: &str = "routing traffic through the exit node";

fn apply_exit_prefs(
    engine: &Engine,
    exit_routes: &mut Option<ClientRoutes>,
    gateway: &std::sync::Mutex<GatewayState>,
    prefs: &Prefs,
) -> Result<()> {
    let new_routes = if prefs.exit_node.is_some() && exit_routes.is_none() {
        let (tun, tun_index) = engine.tun_device();
        Some(ClientRoutes::activate(&tun, tun_index).context(EXIT_FAILED)?)
    } else {
        None
    };
    {
        let mut gateway = gateway.lock().unwrap();
        if gateway.wanted_exit != prefs.advertise_exit_node
            || gateway.forwarding.exit() != prefs.advertise_exit_node
        {
            gateway.wanted_exit = prefs.advertise_exit_node;
            let own = engine.subscribe_routes().borrow().own.clone();
            gateway
                .reconcile(engine, &own)
                .context("configuring exit-node forwarding")?;
        }
    }
    engine.set_exit_node(prefs.exit_node);
    let changed = if let Some(routes) = new_routes {
        *exit_routes = Some(routes);
        true
    } else {
        prefs.exit_node.is_none() && exit_routes.take().is_some()
    };
    if changed {
        // Re-pin sockets to the physical interface (Windows/macOS).
        engine.refresh_bypass();
        engine.control_reset.notify_one();
    }
    Ok(())
}

fn apply_session_prefs(engine: &Engine, prefs: &Prefs) {
    engine.upload.set_mbit(prefs.upload_limit_mbit);
    engine.set_smooth(prefs.steady_wifi);
    engine.set_relay_others(prefs.relay_for_others);
    engine.set_advertise_routes(prefs.advertise_routes.clone());
}

/// The helper role's key and link secret, one set per registration: a network
/// this device helped before must not be able to link to it for the next one
fn helper_dir(state_dir: &std::path::Path, p: &Persisted) -> PathBuf {
    let base = state_dir.join("helper-device");
    // Shared by every network before 1.0.4
    let _ = std::fs::remove_dir_all(base.join("tls"));
    let _ = std::fs::remove_file(base.join("helper-secret"));
    let id: String = p
        .public_key()
        .map(|k| k.0[..8].iter().map(|b| format!("{b:02x}")).collect())
        .unwrap_or_default();
    base.join(id)
}

fn panicked(p: Box<dyn std::any::Any + Send>) -> anyhow::Error {
    let what = (p.downcast_ref::<&str>().map(|s| s.to_string()))
        .or_else(|| p.downcast_ref::<String>().cloned());
    anyhow!("panicked: {}", what.unwrap_or_default())
}

/// A task that panics fails like any other, or nobody would start it again
async fn caught<T>(fut: impl Future<Output = Result<T>>) -> Result<T> {
    let run = std::panic::AssertUnwindSafe(fut).catch_unwind();
    run.await.unwrap_or_else(|p| Err(panicked(p)))
}

/// Changing networks leaves one before it joins the other, so it is not cut
/// short when the program that asked for it ends or closes its connection
async fn to_the_end(work: impl Future<Output = Result<()>> + Send + 'static) -> Result<()> {
    tokio::spawn(caught(work)).await?
}

#[cfg(test)]
mod rejoin_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panic_is_a_failure() {
        let broken = async {
            if std::hint::black_box(true) {
                panic!("no session");
            }
            Ok(())
        };
        let e = caught(broken).await.unwrap_err();
        assert_eq!(e.to_string(), "panicked: no session");
        assert!(caught(async { Ok(()) }).await.is_ok());
    }

    #[tokio::test]
    async fn failed_prefs_save_keeps_the_previous_exit_node() {
        let dir = std::env::temp_dir().join(format!("retail-exit-save-{}", std::process::id()));
        let path = dir.join("state.json");
        let mut state = Persisted::default();
        let key = Key([7; 32]);
        state.prefs.exit_node = Some(key);
        state.save(&path).unwrap();
        std::fs::create_dir(path.with_extension("json.tmp")).unwrap();

        let backend = Backend::new(Options {
            state_dir: dir.clone(),
            listen_port: 0,
            tun_name: None,
            memory_limit_mb: None,
        })
        .unwrap();
        let result = backend
            .set_prefs(
                PrefsRequest {
                    exit_node: Some(String::new()),
                    ..Default::default()
                },
                false,
            )
            .await;
        let live = backend.status().await.prefs.exit_node;
        let saved = Persisted::load(&path).unwrap().prefs.exit_node;
        std::fs::remove_dir_all(&dir).unwrap();

        assert!(result.is_err());
        assert_eq!(live, Some(key));
        assert_eq!(saved, Some(key));
    }

    #[tokio::test]
    async fn failed_memory_restart_keeps_the_previous_exit_node_on_disk() {
        let dir = std::env::temp_dir().join(format!("retail-exit-restart-{}", std::process::id()));
        let path = dir.join("state.json");
        // A missing private key makes session startup fail before opening a TUN device.
        let mut state = Persisted {
            server: Some("https://example.com".into()),
            token: Some("test-token".into()),
            want_running: true,
            ..Default::default()
        };
        let key = Key([7; 32]);
        state.prefs.exit_node = Some(key);
        state.save(&path).unwrap();

        let backend = Backend::new(Options {
            state_dir: dir.clone(),
            listen_port: 0,
            tun_name: None,
            memory_limit_mb: None,
        })
        .unwrap();
        let result = backend
            .set_prefs(
                PrefsRequest {
                    exit_node: Some(String::new()),
                    memory_limit_mb: Some(8),
                    ..Default::default()
                },
                false,
            )
            .await;
        let live = backend.status().await.prefs;
        let saved = Persisted::load(&path).unwrap().prefs;
        std::fs::remove_dir_all(&dir).unwrap();

        assert!(result.is_err());
        assert_eq!(live.exit_node, Some(key));
        assert_eq!(saved.exit_node, Some(key));
        assert_eq!(saved.memory_limit_mb, None);
    }

    /// It may be in the middle of a stream
    #[tokio::test]
    async fn turning_automatic_updates_on_installs_nothing_at_once() {
        let dir = std::env::temp_dir().join(format!("retail-auto-update-{}", std::process::id()));
        let backend = Backend::new(Options {
            state_dir: dir.clone(),
            listen_port: 0,
            tun_name: None,
            memory_limit_mb: None,
        })
        .unwrap();
        let on = PrefsRequest {
            auto_update: Some(true),
            ..Default::default()
        };
        let look = Duration::from_millis(200);
        backend.set_prefs(on.clone(), false).await.unwrap();
        assert!(!backend.updater.status().installing);
        let u = &backend.updater;
        (tokio::time::timeout(look, u.look.notified()).await).expect("looks for one now");
        // On already
        backend.set_prefs(on, false).await.unwrap();
        assert!(tokio::time::timeout(look, u.look.notified()).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn each_registration_has_its_own_helper_identity() {
        let dir = std::path::Path::new("state");
        let (mut a, mut b) = (Persisted::default(), Persisted::default());
        a.ensure_private_key();
        b.ensure_private_key();
        assert_ne!(helper_dir(dir, &a), helper_dir(dir, &b));
        assert_eq!(helper_dir(dir, &a), helper_dir(dir, &a.clone()));
    }

    /// An invite naming this server's address with another pin must not get the stored token
    #[tokio::test]
    async fn stored_token_needs_the_stored_pin() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dir = std::env::temp_dir().join(format!("retail-pin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = serde_json::json!({
            "server": format!("https://{addr}"),
            "token": "stored-token",
            "node_id": 5,
            "server_pin": retail_proto::invite::encode_pin(&[7u8; 32]),
        });
        std::fs::write(dir.join("state.json"), serde_json::to_vec(&state).unwrap()).unwrap();
        let b = Arc::new(
            Backend::new(Options {
                state_dir: dir.clone(),
                listen_port: 0,
                tun_name: None,
                memory_limit_mb: None,
            })
            .unwrap(),
        );
        let invite = retail_proto::invite::Invite {
            addrs: vec![addr.to_string()],
            pin: Some(retail_proto::invite::encode_pin(&[8u8; 32])),
            key: "other".into(),
            reality: None,
            fronts: vec![],
        }
        .encode();
        let err = b
            .up(UpRequest {
                invite: Some(invite),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("different server key"),
            "{err:#}"
        );
        let accepted = tokio::time::timeout(Duration::from_millis(200), listener.accept()).await;
        assert!(
            accepted.is_err(),
            "nothing may be sent to a server proving another pin"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
