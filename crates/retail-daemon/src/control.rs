use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures_util::{Sink, SinkExt, StreamExt};
use retail_proto::DEFAULT_STUN_PORT;
use retail_proto::Key;
use retail_proto::api::{
    ApiError, ClientMessage, NetMap, RegisterRequest, RegisterResponse, ServerMessage,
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

pub async fn register(target: &Target, req: &RegisterRequest) -> Result<RegisterResponse> {
    let body = serde_json::to_vec(req)?;
    let resp = crate::http::post_json(target, "/api/v1/register", &body)
        .await
        .with_context(|| format!("contacting {}", target.url))?;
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
    if let Some(addr) = dialed.server_addr.filter(
        |a| !matches!(a, std::net::SocketAddr::V4(v4) if engine.mesh_cidr().contains(*v4.ip())),
    ) {
        engine.set_control_addr(addr);
    }
    match dialed.server_addr {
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
    let result = session(engine, ws, key, relay_out).await;
    engine.set_control_via(None);
    result
}
pub(crate) async fn session<S>(
    engine: &Engine,
    ws: tokio_tungstenite::WebSocketStream<S>,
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
    let mut last_inbound = Instant::now();
    let mut answer_by: Option<tokio::time::Instant> = None;
    let current = Assignment {
        ip: engine.self_ip(),
        cidr: engine.mesh_cidr(),
    };

    let mut relay_rx = crate::engine::RelayRx::new();
    // Biased so a relay frame delays control traffic by at most the frame being written
    loop {
        tokio::select! {
            biased;
            msg = rx.next() => {
                last_inbound = Instant::now();
                match msg {
                    Some(Ok(Message::Text(text))) => match serde_json::from_str::<ServerMessage>(&text) {
                        Ok(ServerMessage::NetMap(nm)) => {
                            tracing::debug!(peers = nm.peers.len(), "netmap received");
                            if let Some(assignment) = assignment_change(&nm, key, current)? {
                                // Keep listening for a corrected assignment while this range
                                // conflicts with one of the device's local networks.
                                if let Err(e) = Engine::validate_mesh_network(assignment.cidr) {
                                    engine.control_connected.store(false, Ordering::Relaxed);
                                    problem(engine, &e);
                                    continue;
                                }
                                return Ok(Some(assignment));
                            }
                            if !engine.control_connected.swap(true, Ordering::Relaxed) {
                                engine.set_control_problem(None);
                            }
                            engine.apply_netmap(nm);
                        }
                        Err(e) => tracing::warn!("bad server message: {e}"),
                    },
                    Some(Ok(Message::Binary(frame))) => engine.receive_relay(&frame, &mut relay_rx).await,
                    Some(Ok(Message::Close(_))) | None => return Ok(None),
                    Some(Ok(Message::Pong(p))) if p.as_ref() == CHECK => answer_by = None,
                    Some(Ok(_)) => {}
                    Some(Err(e)) => return Err(e.into()),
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
                answer_by = Some(tokio::time::Instant::now() + CHECK_TIMEOUT);
                send(&mut tx, Message::Ping(CHECK.into())).await?;
            }
            () = async { tokio::time::sleep_until(answer_by.unwrap()).await }, if answer_by.is_some() => {
                bail!("the connection did not survive sleep or a network change");
            }
            _ = ping.tick() => {
                if last_inbound.elapsed() > DEAD_AFTER {
                    bail!("no word from the server for {}s", last_inbound.elapsed().as_secs());
                }
                send(&mut tx, Message::Ping(Vec::new().into())).await?;
            }
            Some(first) = relay_out.recv() => {
                // Frames already queued go out with it, flushed (and encrypted) together
                let batch = async {
                    let mut bytes = first.len();
                    tx.feed(Message::binary(first)).await?;
                    while bytes < RELAY_BATCH_BYTES {
                        let Some(next) = relay_out.try_recv() else { break };
                        bytes += next.len();
                        tx.feed(Message::binary(next)).await?;
                    }
                    tx.flush().await
                };
                tokio::time::timeout(SEND_TIMEOUT, batch).await.context("control connection stalled")??;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
