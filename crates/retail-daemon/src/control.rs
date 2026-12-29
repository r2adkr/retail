use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures_util::{Sink, SinkExt, StreamExt};
use retail_proto::DEFAULT_STUN_PORT;
use retail_proto::Key;
use retail_proto::api::{
    ApiError, ClientMessage, KeyInUse, NetMap, RegisterRequest, RegisterResponse, ServerMessage,
};
use retail_proto::mesh::{self, CAPABILITY_HEADER};
use retail_proto::route::Ipv4Net;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use crate::engine::Engine;
use crate::http::Target;

/// Returns the URL trimmed and without a trailing slash
pub fn normalize_server(url: &str) -> Result<String> {
    let url = url.trim().trim_end_matches('/');
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        bail!("server URL must start with http:// or https://");
    }
    if host_of(url).is_empty() {
        bail!("server URL has no host");
    }
    Ok(url.to_string())
}

fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split('/').next().unwrap_or("");
    if let Some(v6) = authority.strip_prefix('[') {
        return v6.split(']').next().unwrap_or("");
    }
    authority.rsplit_once(':').map_or(authority, |(h, _)| h)
}

/// Fallback for when the control server advertises no STUN server
pub fn default_stun_server(server: &str) -> String {
    let host = host_of(server);
    if host.contains(':') {
        format!("[{host}]:{DEFAULT_STUN_PORT}")
    } else {
        format!("{host}:{DEFAULT_STUN_PORT}")
    }
}

/// The server's other addresses: the ones it reports now first, then those
/// known before, without its main address and at most 16
pub fn merge_alts(server: &str, fresh: &[String], known: &[String]) -> Vec<String> {
    let main = server.split_once("://").map_or(server, |(_, r)| r);
    let mut out: Vec<String> = Vec::new();
    for a in fresh.iter().chain(known) {
        let a = a.trim();
        if !a.is_empty() && a != main && !a.contains(['/', ' ']) && !out.iter().any(|x| x == a) {
            out.push(a.to_string());
        }
    }
    out.truncate(16);
    out
}

fn poll_url(server: &str) -> Result<String> {
    let ws = if let Some(r) = server.strip_prefix("https://") {
        format!("wss://{r}")
    } else if let Some(r) = server.strip_prefix("http://") {
        format!("ws://{r}")
    } else {
        bail!("server URL must start with http:// or https://");
    };
    Ok(format!("{ws}/api/v1/poll"))
}

/// The server's words, as shown in a terminal or the tray: no control
/// characters (escape sequences) and not too long
fn printable(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(300).collect()
}

/// Without a private key to prove, as devices before 1.5 do
#[cfg(test)]
pub async fn register(target: &Target, req: &RegisterRequest) -> Result<RegisterResponse> {
    registered(post_register(target, req).await?)
}

/// Joins, or joins again. A server restored from a backup may know this device
/// by an older token than it has; then its private key says who it is.
pub async fn register_again(
    target: &Target,
    req: &RegisterRequest,
    private_key: [u8; 32],
) -> Result<RegisterResponse> {
    let mut resp = post_register(target, req).await?;
    if resp.status == 409
        && let Ok(refused) = serde_json::from_slice::<KeyInUse>(&resp.body)
        && let Some(proof) =
            retail_control::proof::prove(private_key, &refused.challenge, &req.auth_key)
    {
        tracing::info!("the server does not know this device's token; proving its key");
        let mut req = req.clone();
        req.key_proof = Some(proof);
        resp = post_register(target, &req).await?;
    }
    registered(resp)
}

async fn post_register(target: &Target, req: &RegisterRequest) -> Result<crate::http::Response> {
    let body = serde_json::to_vec(req)?;
    crate::http::post_json(target, "/api/v1/register", &body)
        .await
        .with_context(|| format!("contacting {}", target.url))
}

fn registered(resp: crate::http::Response) -> Result<RegisterResponse> {
    if !(200..300).contains(&resp.status) {
        let msg = serde_json::from_slice::<ApiError>(&resp.body)
            .map(|e| printable(&e.error))
            .unwrap_or_default();
        bail!("registration rejected (HTTP {}): {msg}", resp.status);
    }
    let resp: RegisterResponse =
        serde_json::from_slice(&resp.body).context("parsing registration response")?;
    let cidr = Ipv4Net::new(resp.ip, resp.prefix_len).context("invalid VPN address range")?;
    validate_assignment(cidr, resp.ip)?;
    Ok(resp)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Assignment {
    pub ip: Ipv4Addr,
    pub cidr: Ipv4Net,
}

fn validate_assignment(cidr: Ipv4Net, ip: Ipv4Addr) -> Result<()> {
    mesh::validate(cidr).map_err(anyhow::Error::msg)?;
    if !mesh::is_device_ip(cidr, ip) {
        bail!("{ip} is not a usable device address in {cidr}");
    }
    Ok(())
}

fn assignment_change(nm: &NetMap, key: Key, current: Assignment) -> Result<Option<Assignment>> {
    if nm.self_node.node_key != key {
        bail!("the server returned another device's network map");
    }
    let next = Assignment {
        ip: nm.self_node.ip,
        cidr: nm.mesh_cidr,
    };
    validate_assignment(next.cidr, next.ip)?;
    Ok((next != current).then_some(next))
}

pub async fn control_loop(
    engine: Arc<Engine>,
    target: Target,
    token: String,
    key: Key,
) -> Result<Assignment> {
    let mut backoff = Duration::from_secs(1);
    let mut relay_out = engine
        .take_relay_out()
        .context("control loop already running")?;
    loop {
        let started = Instant::now();
        // Where the server said it is now, except inside networks routed
        // through the mesh, which need this connection to work first
        let mut target = target.clone();
        let fresh = engine.subscribe_server_addrs().borrow().clone();
        let routed = engine.subscribe_routes().borrow().accepted.clone();
        // The server's own list replaces the invite's: its internet tunnel
        // gets a new address when it restarts
        if let Some(fronts) = engine.subscribe_server_fronts().borrow().clone() {
            target.fronts = fronts;
        }
        target.alts = merge_alts(&target.url, &fresh, &target.alts)
            .into_iter()
            .filter(|a| match a.parse::<std::net::SocketAddr>() {
                Ok(std::net::SocketAddr::V4(v4)) => !routed.iter().any(|r| r.contains(*v4.ip())),
                _ => true,
            })
            .collect();
        let result = run_once(&engine, &target, &token, key, &mut relay_out).await;
        engine.control_connected.store(false, Ordering::Relaxed);
        match result {
            Ok(Some(assignment)) => return Ok(assignment),
            Ok(None) => tracing::info!("control connection closed by server"),
            Err(e) => {
                tracing::warn!("control connection: {e:#}");
                problem(&engine, &e);
            }
        }
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(1);
        }
        tokio::select! {
            () = tokio::time::sleep(backoff) => {
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
            // Another network now, or awake again: worth a try at once
            () = engine.control_check.notified() => backoff = Duration::from_secs(1),
        }
    }
}
/// Why the server cannot be reached, for the tray app
fn problem(engine: &Engine, e: &anyhow::Error) {
    let reason = crate::failure::classify(e);
    engine.set_control_problem(Some(retail_proto::api::ConnectionProblem {
        reason,
        detail: format!("{e:#}"),
        full: Some(crate::failure::detail(e)),
    }));
}

const PING_INTERVAL: Duration = Duration::from_secs(10);
/// Both sides ping, so silence this long means a NAT or middlebox dropped the
/// connection. Reconnecting beats waiting for TCP to give up.
const DEAD_AFTER: Duration = Duration::from_secs(30);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the server gets to answer when the connection is in doubt (after
/// sleep, or on another network)
const CHECK_TIMEOUT: Duration = Duration::from_secs(4);
/// Tells the answer to such a check from the regular pings' answers
const CHECK: &[u8] = b"check";
/// Relay frames written before one flush
const RELAY_BATCH_BYTES: usize = 128 * 1024;
/// Covers the WebSocket handshake once a way to the server is found
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);

async fn send<S>(tx: &mut S, msg: Message) -> Result<()>
where
    S: Sink<Message> + Unpin,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    tokio::time::timeout(SEND_TIMEOUT, tx.send(msg))
        .await
        .context("control connection stalled")??;
    Ok(())
}

/// Message limits leave room for netmaps that grow with the mesh. Writes are
/// buffered so relayed frames share TLS records and system calls.
fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_size(16 * 1024)
        // Straight to TLS: what waits here waits in front of small frames
        .write_buffer_size(0)
        .max_write_buffer_size(512 * 1024)
        // As much as the server sends (`MAX_NETMAP` in its server.rs)
        .max_message_size(Some(4 << 20))
        .max_frame_size(Some(4 << 20))
}

async fn run_once(
    engine: &Engine,
    target: &Target,
    token: &str,
    key: Key,
    relay_out: &mut crate::engine::RelayOut,
) -> Result<Option<Assignment>> {
    let server = target.url.as_str();
    let mut req = poll_url(server)?.into_client_request()?;
    req.headers_mut().insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}"))?,
    );
    req.headers_mut()
        .insert(CAPABILITY_HEADER, HeaderValue::from_static("1"));
    let dialed = crate::transport::dial_reporting(target, |e| problem(engine, e)).await?;
    // Its mesh address is no STUN server for the tunnel's own socket
    let server_addr = dialed.ends.map(|e| e.server);
    if let Some(addr) = server_addr.filter(
        |a| !matches!(a, std::net::SocketAddr::V4(v4) if engine.mesh_cidr().contains(*v4.ip())),
    ) {
        engine.set_control_addr(addr);
    }
    match server_addr {
        Some(addr) => tracing::info!(via = %dialed.via, %addr, "control connection established"),
        None => tracing::info!(via = %dialed.via, "control connection established"),
    }
    engine.set_control_via(Some(dialed.via));
    let handshake = tokio_tungstenite::client_async_with_config(req, dialed.io, Some(ws_config()));
    let ws = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake)
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "no answer from {server} within {}s",
                    HANDSHAKE_TIMEOUT.as_secs()
                ),
            )
        })?
        .with_context(|| format!("connecting to {server}"))?
        .0;
    let local = dialed.ends.and_then(|e| e.local);
    let result = session(engine, ws, local, key, relay_out).await;
    engine.set_control_via(None);
    result
}

/// `local`: this device's address on the connection, if it is a direct one
pub(crate) async fn session<S>(
    engine: &Engine,
    ws: tokio_tungstenite::WebSocketStream<S>,
    local: Option<std::net::IpAddr>,
    key: Key,
    relay_out: &mut crate::engine::RelayOut,
) -> Result<Option<Assignment>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    // Frames queued while disconnected are stale and WireGuard retries on its own
    while relay_out.try_recv().is_some() {}
    engine.control_connected.store(true, Ordering::Relaxed);
    engine.set_control_problem(None);
    tracing::info!("connected to control server");

    let (mut tx, mut rx) = ws.split();
    let mut endpoints = engine.subscribe_endpoints();
    let send_endpoints = |eps| -> Result<Message> {
        Ok(Message::text(serde_json::to_string(
            &ClientMessage::Endpoints { endpoints: eps },
        )?))
    };
    let current = endpoints.borrow_and_update().clone();
    send(&mut tx, send_endpoints(current)?).await?;
    let mut advertise = engine.subscribe_advertise_exit();
    let mut advertise_routes = engine.subscribe_advertise_routes();
    let mut relay_others = engine.subscribe_relay_others();
    let hostinfo = |exit_node, routes, relay| -> Result<Message> {
        Ok(Message::text(serde_json::to_string(
            &ClientMessage::Hostinfo {
                exit_node,
                routes,
                lan: crate::lan::ports(),
                relay,
            },
        )?))
    };
    let offer = *advertise.borrow_and_update();
    let routes = advertise_routes.borrow_and_update().clone();
    let relay = *relay_others.borrow_and_update();
    send(&mut tx, hostinfo(offer, routes, relay)?).await?;
    let mut helper_code = engine.subscribe_helper_code();
    let helper_msg = |code| -> Result<Message> {
        Ok(Message::text(serde_json::to_string(
            &ClientMessage::HelperCode { code },
        )?))
    };
    let code = helper_code.borrow_and_update().clone();
    if code.is_some() {
        send(&mut tx, helper_msg(code)?).await?;
    }
    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut heard = Heard {
        engine,
        at: Instant::now(),
        answer_by: None,
        key,
        relay_rx: crate::engine::RelayRx::new(),
    };
    // Biased so a relay frame delays control traffic by at most the frame being written
    loop {
        tokio::select! {
            biased;
            msg = rx.next() => {
                heard.at = Instant::now();
                if let Some(end) = heard.take(msg).await? {
                    return Ok(end);
                }
            }
            changed = endpoints.changed() => {
                changed?;
                let eps = endpoints.borrow_and_update().clone();
                tracing::debug!(?eps, "reporting endpoints");
                send(&mut tx, send_endpoints(eps)?).await?;
            }
            changed = advertise.changed() => {
                changed?;
                let offer = *advertise.borrow_and_update();
                let routes = advertise_routes.borrow().clone();
                let msg = hostinfo(offer, routes, *relay_others.borrow())?;
                send(&mut tx, msg).await?;
            }
            changed = advertise_routes.changed() => {
                changed?;
                let routes = advertise_routes.borrow_and_update().clone();
                let offer = *advertise.borrow();
                let msg = hostinfo(offer, routes, *relay_others.borrow())?;
                send(&mut tx, msg).await?;
            }
            changed = relay_others.changed() => {
                changed?;
                let relay = *relay_others.borrow_and_update();
                let msg = hostinfo(*advertise.borrow(), advertise_routes.borrow().clone(), relay)?;
                send(&mut tx, msg).await?;
            }
            changed = helper_code.changed() => {
                changed?;
                let code = helper_code.borrow_and_update().clone();
                send(&mut tx, helper_msg(code)?).await?;
            }
            () = engine.control_reset.notified() => {
                bail!("reconnecting: routes changed");
            }
            () = engine.control_check.notified() => {
                address_kept(engine, local)?;
                // On another network, addresses come and go for a while
                (heard.answer_by).get_or_insert(tokio::time::Instant::now() + CHECK_TIMEOUT);
                send(&mut tx, Message::Ping(CHECK.into())).await?;
            }
            () = async { tokio::time::sleep_until(heard.answer_by.unwrap()).await }, if heard.answer_by.is_some() => {
                bail!("the connection did not survive sleep or a network change");
            }
            _ = ping.tick() => {
                if heard.at.elapsed() > DEAD_AFTER {
                    bail!("no word from the server for {}s", heard.at.elapsed().as_secs());
                }
                send(&mut tx, Message::Ping(Vec::new().into())).await?;
            }
            Some(first) = relay_out.recv() => {
                // Frames already queued go out with it, flushed (and encrypted) together
                let batch = async {
                    let mut bytes = first.len();
                    tx.feed(Message::binary(first)).await?;
                    while bytes < RELAY_BATCH_BYTES {
                        // Taken from the queue only then, as a small one may
                        // have come that goes first
                        tx.flush().await?;
                        let Some(next) = relay_out.try_recv() else { break };
                        bytes += next.len();
                        tx.feed(Message::binary(next)).await?;
                    }
                    tx.flush().await
                };
                let mut batch = std::pin::pin!(tokio::time::timeout(SEND_TIMEOUT, batch));
                // On a slow line that takes a while, and what comes in is not
                // to wait for it
                let mut doubted = false;
                loop {
                    tokio::select! {
                        biased;
                        sent = &mut batch => {
                            if doubted {
                                engine.control_check.notify_one();
                            }
                            sent.context("control connection stalled")??;
                            break;
                        }
                        msg = rx.next() => {
                            heard.at = Instant::now();
                            if let Some(end) = heard.take(msg).await? {
                                return Ok(end);
                            }
                        }
                        // Asking the server has to wait for the batch, too
                        () = engine.control_check.notified() => {
                            address_kept(engine, local)?;
                            doubted = true;
                        }
                    }
                }
            }
        }
    }
}

/// Fails if the connection comes from an address this device no longer has
fn address_kept(engine: &Engine, local: Option<std::net::IpAddr>) -> Result<()> {
    if local.is_some_and(|a| engine.lost_address(a)) {
        engine.control_check.notify_one();
        bail!("reconnecting: this device has another address now");
    }
    Ok(())
}

/// What the server has said
struct Heard<'a> {
    engine: &'a Engine,
    /// Its last word
    at: Instant,
    /// When it has to have answered a check
    answer_by: Option<tokio::time::Instant>,
    /// This device's
    key: Key,
    relay_rx: crate::engine::RelayRx,
}

impl Drop for Heard<'_> {
    /// The connection did not survive sleep or another network: the next try
    /// is worth making at once
    fn drop(&mut self) {
        if self.answer_by.is_some() {
            self.engine.control_check.notify_one();
        }
    }
}

impl Heard<'_> {
    /// How the session ends, if it does
    async fn take(
        &mut self,
        msg: Option<Result<Message, tokio_tungstenite::tungstenite::Error>>,
    ) -> Result<Option<Option<Assignment>>> {
        let engine = self.engine;
        match msg {
            Some(Ok(Message::Text(text))) => match serde_json::from_str::<ServerMessage>(&text) {
                Ok(ServerMessage::NetMap(nm)) => {
                    tracing::debug!(peers = nm.peers.len(), "netmap received");
                    let current = Assignment {
                        ip: engine.self_ip(),
                        cidr: engine.mesh_cidr(),
                    };
                    if let Some(assignment) = assignment_change(&nm, self.key, current)? {
                        // Keep listening for a corrected assignment while this range
                        // conflicts with one of the device's local networks.
                        if let Err(e) = Engine::validate_mesh_network(assignment.cidr) {
                            engine.control_connected.store(false, Ordering::Relaxed);
                            problem(engine, &e);
                            return Ok(None);
                        }
                        return Ok(Some(Some(assignment)));
                    }
                    if !engine.control_connected.swap(true, Ordering::Relaxed) {
                        engine.set_control_problem(None);
                    }
                    engine.apply_netmap(nm);
                }
                Err(e) => tracing::warn!("bad server message: {e}"),
            },
            Some(Ok(Message::Binary(frame))) => {
                engine.receive_relay(&frame, &mut self.relay_rx).await;
            }
            Some(Ok(Message::Close(_))) | None => return Ok(Some(None)),
            Some(Ok(Message::Pong(p))) if p.as_ref() == CHECK => self.answer_by = None,
            Some(Ok(_)) => {}
            Some(Err(e)) => return Err(e.into()),
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Ws = tokio_tungstenite::WebSocketStream<retail_control::BoxIo>;

    async fn member(target: &Target, token: &str) -> Ws {
        let mut req = poll_url(&target.url)
            .unwrap()
            .into_client_request()
            .unwrap();
        let bearer = HeaderValue::from_str(&format!("Bearer {token}")).unwrap();
        req.headers_mut().insert(AUTHORIZATION, bearer);
        req.headers_mut()
            .insert(CAPABILITY_HEADER, HeaderValue::from_static("1"));
        let dialed = crate::transport::dial(target).await.unwrap();
        tokio_tungstenite::client_async(req, dialed.io)
            .await
            .unwrap()
            .0
    }

    /// Reads on until the server has nothing more to say: the peers of the
    /// last netmap, `None` once it closed the connection
    async fn peers(ws: &mut Ws) -> Option<Vec<String>> {
        let mut last = Vec::new();
        while let Ok(msg) = tokio::time::timeout(Duration::from_millis(400), ws.next()).await {
            match msg {
                Some(Ok(Message::Text(t))) => {
                    let ServerMessage::NetMap(nm) = serde_json::from_str(&t).unwrap();
                    last = nm.peers.into_iter().map(|p| p.hostname).collect();
                    last.sort();
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return None,
                Some(Ok(_)) => {}
            }
        }
        Some(last)
    }

    /// A device says once per connection what it offers, also while its key
    /// is expired
    #[tokio::test]
    async fn what_an_expired_device_offers_counts_once_it_is_renewed() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let dir = std::env::temp_dir().join(format!("retail-expired-{}", std::process::id()));
        let start = async || {
            retail_control::Server::start(retail_control::Config {
                data_dir: dir.clone(),
                listen: "127.0.0.1:0".parse().unwrap(),
                extra_listen: Vec::new(),
                stun_listen: "127.0.0.1:0".parse().unwrap(),
                stun_advertise: vec![],
                tls: retail_control::Tls::SelfSigned,
                reality: None,
            })
            .await
            .unwrap()
        };
        let reach = |server: &retail_control::Server| Target {
            url: format!("https://127.0.0.1:{}", server.port()),
            pin: server.pin(),
            ..Default::default()
        };
        let server = start().await;
        let mine = [retail_proto::group::MINE];
        let (_, code) = server.set_named_key("home", None, &mine).await.unwrap();
        let req = RegisterRequest {
            auth_key: code,
            node_key: Key([1; 32]),
            hostname: "router".into(),
            os: "linux".into(),
            token: None,
            key_proof: None,
            configurable_mesh: true,
        };
        let router = register(&reach(&server), &req).await.unwrap();
        server.stop().await;
        let file = dir.join(retail_control::DATA_FILE);
        let mut data: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        data["nodes"][0]["expires_at"] = 1.into();
        std::fs::write(&file, data.to_string()).unwrap();

        let server = start().await;
        let mut ws = member(&reach(&server), &router.token).await;
        let net: retail_proto::route::Ipv4Net = "192.168.1.0/24".parse().unwrap();
        let offer = ClientMessage::Hostinfo {
            exit_node: true,
            routes: vec![net],
            lan: Vec::new(),
            relay: false,
        };
        let offer = serde_json::to_string(&offer).unwrap();
        ws.send(Message::Text(offer.into())).await.unwrap();
        let offered = async |ws: &mut Ws| {
            assert!(peers(ws).await.is_some());
            let node = server.nodes().await.unwrap().remove(0);
            (node.expired, node.exit_node, node.advertised_routes)
        };
        assert_eq!(offered(&mut ws).await, (true, false, vec![]));
        assert!(server.renew(router.node_id, false).unwrap());
        assert_eq!(offered(&mut ws).await, (false, true, vec![net]));
        server.stop().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn removing_an_invites_devices_reaches_every_other_one() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let dir = std::env::temp_dir().join(format!("retail-invited-{}", std::process::id()));
        let server = retail_control::Server::start(retail_control::Config {
            data_dir: dir.clone(),
            listen: "127.0.0.1:0".parse().unwrap(),
            extra_listen: Vec::new(),
            stun_listen: "127.0.0.1:0".parse().unwrap(),
            stun_advertise: vec![],
            tls: retail_control::Tls::SelfSigned,
            reality: None,
        })
        .await
        .unwrap();
        let target = Target {
            url: format!("https://127.0.0.1:{}", server.port()),
            pin: server.pin(),
            ..Default::default()
        };
        let mine = [retail_proto::group::MINE];
        let (guests, guest_code) = server.set_named_key("guests", None, &mine).await.unwrap();
        let (_, home_code) = server.set_named_key("home", None, &mine).await.unwrap();
        let mut tokens = Vec::new();
        for (i, (name, code)) in [
            ("guest1", &guest_code),
            ("guest2", &guest_code),
            ("desk", &home_code),
            ("away", &home_code),
        ]
        .into_iter()
        .enumerate()
        {
            let req = RegisterRequest {
                auth_key: code.clone(),
                node_key: Key([i as u8 + 1; 32]),
                hostname: name.into(),
                os: "linux".into(),
                token: None,
                key_proof: None,
                configurable_mesh: true,
            };
            tokens.push(register(&target, &req).await.unwrap().token);
        }
        // Off since, but it knows the others
        let mut away = member(&target, &tokens[3]).await;
        assert_eq!(peers(&mut away).await.unwrap().len(), 3);
        drop(away);
        let mut guest = member(&target, &tokens[0]).await;
        let mut desk = member(&target, &tokens[2]).await;
        assert_eq!(peers(&mut guest).await.unwrap().len(), 3);
        assert_eq!(
            peers(&mut desk).await.unwrap(),
            ["away", "guest1", "guest2"]
        );

        // `desk` reads on, as a running device does
        let desk = tokio::spawn(async move { (peers(&mut desk).await, desk) });
        let gone = server.remove_invited(guests, &[]).await.unwrap();
        assert_eq!(gone.map(|g| g.len()), Some(2));
        let pending = || async {
            let nodes = server.nodes().await.unwrap();
            nodes
                .into_iter()
                .filter(|n| n.removal_pending)
                .map(|n| n.hostname)
                .collect::<Vec<_>>()
        };
        // Answered at once by the one connected; the other has yet to hear
        assert_eq!(pending().await, ["away"]);
        assert_eq!(peers(&mut guest).await, None, "cut off");
        let (left, _desk) = desk.await.unwrap();
        assert_eq!(left.unwrap(), ["away"]);

        let mut away = member(&target, &tokens[3]).await;
        assert_eq!(peers(&mut away).await.unwrap(), ["desk"]);
        assert!(pending().await.is_empty());

        // Neither the token nor the invite lets a removed device back in
        let back = RegisterRequest {
            auth_key: guest_code,
            node_key: Key([1; 32]),
            hostname: "guest1".into(),
            os: "linux".into(),
            token: Some(tokens[0].clone()),
            key_proof: None,
            configurable_mesh: true,
        };
        assert!(register(&target, &back).await.is_err());
        server.stop().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn server_words_lose_escape_sequences() {
        assert_eq!(printable("bad\u{1b}[2J\r\ninvite"), "bad[2Jinvite");
        assert_eq!(printable(&"x".repeat(1000)).len(), 300);
    }

    #[test]
    fn url_helpers() {
        assert_eq!(
            normalize_server(" https://vpn.example.com/ ").unwrap(),
            "https://vpn.example.com"
        );
        assert!(normalize_server("vpn.example.com").is_err());
        assert_eq!(
            poll_url("https://a.b:8443").unwrap(),
            "wss://a.b:8443/api/v1/poll"
        );
        assert_eq!(
            poll_url("http://10.0.0.1:8080").unwrap(),
            "ws://10.0.0.1:8080/api/v1/poll"
        );
        assert_eq!(default_stun_server("http://10.0.0.1:8080"), "10.0.0.1:3478");
        assert_eq!(
            default_stun_server("https://vpn.example.com/x"),
            "vpn.example.com:3478"
        );
        assert_eq!(
            default_stun_server("http://[2001:db8::1]:8080"),
            "[2001:db8::1]:3478"
        );
    }
}
