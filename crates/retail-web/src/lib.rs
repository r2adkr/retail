//! Web admin page for a network hosted by retaild. Reachable from two places
//! only, never the internet:
//! - this device, at `127.0.0.1`: a one-time login link (from the tray or
//!   `retail server web`) is exchanged for a session cookie and the page's
//!   key, since any local program can reach loopback
//! - devices of the network the host allowed, at the host's mesh address.
//!   WireGuard authenticates the source address, so they need no login.
//!
//! Every request must name the listener in `Host` (defeats DNS rebinding), and
//! every change needs the `X-Retail-Web` header, which other sites cannot send
//! without a CORS preflight that is never answered.

mod package;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::serve::ListenerExt;
use axum::{Json, Router};
use retail_proto::api::{
    ApiError, ClientFiles, InviteRequest, InviteResponse, MeshCidrRequest, ServerStatus,
};
use retail_proto::route::Ipv4Net;
use serde::{Deserialize, Serialize};

pub use package::ClientSource;

pub type BoxFut<'a, T> = Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// A network's range, and each device's number and address
pub type Addresses = (Ipv4Net, Vec<(i64, Ipv4Addr)>);

/// What the page drives, implemented by the daemon
pub trait Backend: Send + Sync + 'static {
    fn status(&self) -> BoxFut<'_, ServerStatus>;
    fn start(&self) -> BoxFut<'_, Result<(), String>>;
    fn stop(&self) -> BoxFut<'_, Result<(), String>>;
    fn set_mesh_cidr(&self, cidr: String) -> BoxFut<'_, Result<(), String>>;
    fn invite(&self, req: InviteRequest) -> BoxFut<'_, Result<InviteResponse, String>>;
    fn named_code(&self, id: i64) -> BoxFut<'_, Result<String, String>>;
    fn revoke(&self, id: i64) -> BoxFut<'_, Result<(), String>>;
    /// Revokes an invite and removes the devices that joined with it, but for
    /// `keep` and the hosting device
    fn remove_invited(&self, id: i64, keep: Vec<i64>) -> BoxFut<'_, Result<(), String>>;
    /// With `revoke_invite`, the invite it joined with stops working too
    fn delete_node(&self, id: i64, revoke_invite: bool) -> BoxFut<'_, Result<(), String>>;
    /// The networks a device may route
    fn set_routes(&self, id: i64, routes: Vec<Ipv4Net>) -> BoxFut<'_, Result<(), String>>;
    /// A new key lifetime, or none with `never`
    fn renew(&self, id: i64, never: bool) -> BoxFut<'_, Result<(), String>>;
    fn set_expiry(
        &self,
        key_days: Option<u32>,
        inactive_days: Option<u32>,
    ) -> BoxFut<'_, Result<(), String>>;
    /// The server's data, encrypted with the passphrase
    fn backup(&self, passphrase: String) -> BoxFut<'_, Result<String, String>>;
    /// Replaces the server's data with a backup's, while it is stopped
    fn restore(&self, backup: String, passphrase: String) -> BoxFut<'_, Result<(), String>>;
    /// Node ids allowed to open this page over the network
    fn admins(&self) -> Vec<i64>;
    fn set_admin(&self, id: i64, allowed: bool) -> Result<(), String>;
    /// While the server runs. Asked for every connection, so it is less than
    /// `status`.
    fn addresses(&self) -> BoxFut<'_, Option<Addresses>>;
    /// This device's address in the network it hosts, while it is a member
    fn own_ip(&self) -> BoxFut<'_, Option<Ipv4Addr>>;
    fn own_mesh_cidr(&self) -> BoxFut<'_, Option<Ipv4Net>>;
    /// Prebuilt clients this device can hand out, one per OS and architecture
    fn clients(&self) -> Vec<ClientSource>;
    /// Where uploaded files for a client variant go
    fn upload_dir(&self, variant: &str) -> Option<PathBuf>;
    /// Fetches a client's missing files from the official release
    fn fetch_client(&self, variant: &str) -> BoxFut<'_, Result<(), String>>;
    /// Changes a group, or makes one when its id is 0
    fn set_group(&self, group: retail_proto::group::Group) -> BoxFut<'_, Result<(), String>>;
    fn delete_group(&self, id: i64) -> BoxFut<'_, Result<(), String>>;
    /// The groups a device is in
    fn set_node_groups(&self, id: i64, groups: Vec<i64>) -> BoxFut<'_, Result<(), String>>;
    /// The groups an invite adds devices to
    fn set_invite_groups(&self, id: i64, groups: Vec<i64>) -> BoxFut<'_, Result<(), String>>;
    /// Rules that narrow what groups allow; `None`: groups alone decide
    fn set_acl(&self, acl: Option<retail_proto::acl::AclPolicy>) -> BoxFut<'_, Result<(), String>>;
    fn set_tags(&self, id: i64, tags: Vec<String>) -> BoxFut<'_, Result<(), String>>;
    /// Adds a phone with a plain WireGuard app, or gives it new settings
    fn wireguard(
        &self,
        req: retail_proto::api::WireguardRequest,
    ) -> BoxFut<'_, Result<retail_proto::api::WireguardResponse, String>>;
    /// A member device as the helper node (`None`: none)
    fn set_helper_device(&self, id: Option<i64>) -> BoxFut<'_, Result<(), String>>;
    /// The internet tunnel on or off
    fn set_tunnel(&self, on: bool) -> BoxFut<'_, Result<(), String>>;
}

/// Uploaded program files may be this large
pub const MAX_UPLOAD: usize = if cfg!(test) { 1 << 20 } else { 200 << 20 };

const SESSION_COOKIE: &str = "retail_web";
const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);
const LOGIN_TTL: Duration = Duration::from_secs(120);
const CHANGE_HEADER: &str = "x-retail-web";

#[derive(Clone)]
pub struct WebAdmin {
    backend: Arc<dyn Backend>,
    /// By their cookie. A browser sends that to every port of this address, so
    /// each has a key too, which the page keeps where only it can read it.
    sessions: Arc<Mutex<HashMap<String, (Instant, String)>>>,
    /// Good for one download each: a link cannot carry the key
    tickets: Arc<Mutex<HashMap<String, Instant>>>,
    logins: Arc<Mutex<HashMap<String, Instant>>>,
    port: u16,
}

#[derive(Clone, Copy, PartialEq)]
enum Listener {
    Local,
    Mesh(Ipv4Addr),
}

#[derive(Clone)]
struct Ctx {
    web: WebAdmin,
    listener: Listener,
}

impl WebAdmin {
    pub fn new(backend: Arc<dyn Backend>, port: u16) -> Self {
        WebAdmin {
            backend,
            sessions: Arc::default(),
            tickets: Arc::default(),
            logins: Arc::default(),
            port,
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// A link that signs the browser in once, within two minutes
    pub fn login_link(&self) -> String {
        let token = random_token();
        let mut logins = self.logins.lock().unwrap();
        logins.retain(|_, t| t.elapsed() < LOGIN_TTL);
        logins.insert(token.clone(), Instant::now());
        format!("http://127.0.0.1:{}/login?t={token}", self.port)
    }

    /// Serves this device's browser until the listener fails
    pub async fn serve_local(&self, listener: tokio::net::TcpListener) -> std::io::Result<()> {
        self.serve(listener, Listener::Local).await
    }

    /// Serves allowed devices of the network at this device's mesh address
    pub async fn serve_mesh(
        &self,
        listener: tokio::net::TcpListener,
        ip: Ipv4Addr,
    ) -> std::io::Result<()> {
        self.serve(listener, Listener::Mesh(ip)).await
    }

    async fn serve(
        &self,
        listener: tokio::net::TcpListener,
        which: Listener,
    ) -> std::io::Result<()> {
        let ctx = Ctx {
            web: self.clone(),
            listener: which,
        };
        let app = Router::new()
            .route("/", get(page))
            .route("/login", get(login).post(login))
            .route("/api/status", get(status))
            .route("/api/server/start", post(start))
            .route("/api/server/stop", post(stop))
            .route("/api/mesh-cidr", post(set_mesh_cidr))
            .route("/api/invites", post(create_invite))
            .route("/api/wireguard", post(wireguard))
            .route("/api/invites/{id}/code", post(named_code))
            .route("/api/invites/{id}/revoke", post(revoke))
            .route("/api/invites/{id}/groups", post(set_invite_groups))
            .route("/api/invites/{id}/remove", post(remove_invited))
            .route("/api/nodes/{id}/delete", post(delete_node))
            .route("/api/nodes/{id}/admin", post(set_admin))
            .route("/api/nodes/{id}/tags", post(set_tags))
            .route("/api/nodes/{id}/groups", post(set_node_groups))
            .route("/api/groups", post(set_group))
            .route("/api/groups/{id}/delete", post(delete_group))
            .route("/api/nodes/{id}/routes", post(set_routes))
            .route("/api/nodes/{id}/renew", post(renew))
            .route("/api/expiry", post(set_expiry))
            .route("/api/backup", post(backup))
            .route(
                "/api/restore",
                post(restore).layer(axum::extract::DefaultBodyLimit::max(64 << 20)),
            )
            .route("/api/acl", post(set_acl))
            .route("/api/helper-device", post(set_helper_device))
            .route("/api/tunnel", post(set_tunnel))
            .route("/api/qr", post(qr))
            .route("/api/ticket", post(ticket))
            .route("/api/clients/{variant}/fetch", post(fetch_client))
            .route(
                "/api/clients/{variant}/{name}",
                post(upload).layer(axum::extract::DefaultBodyLimit::max(MAX_UPLOAD)),
            )
            .route("/download/{invite}/{variant}", get(download))
            .layer(middleware::from_fn_with_state(ctx.clone(), guard))
            .layer(middleware::from_fn(no_framing))
            .with_state(ctx.clone());
        let app = app.into_make_service_with_connect_info::<SocketAddr>();
        match which {
            Listener::Local => axum::serve(listener, app).await,
            Listener::Mesh(own) => {
                let allowed = Allowed { listener, ctx, own };
                axum::serve(allowed.tap_io(|_| {}), app).await
            }
        }
    }
}

/// Connections from devices that may manage the network. The others' end at
/// once: whether a request is allowed shows only when all of it is here, and
/// until then a device that never sends one would hold its connection, as many
/// as it likes.
struct Allowed {
    listener: tokio::net::TcpListener,
    ctx: Ctx,
    own: Ipv4Addr,
}

impl axum::serve::Listener for Allowed {
    type Io = tokio::net::TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (io, peer) = axum::serve::Listener::accept(&mut self.listener).await;
            if mesh_allowed(&self.ctx, peer.ip(), self.own).await {
                // One that went away without a word keeps nothing here
                let idle = Duration::from_secs(60);
                let ka = socket2::TcpKeepalive::new()
                    .with_time(idle)
                    .with_interval(idle / 4);
                let _ = socket2::SockRef::from(&io).set_tcp_keepalive(&ka);
                return (io, peer);
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

/// On the mesh listener a request is authorized by where it comes from, so a
/// page another site frames would be too: no page here may be framed
async fn no_framing(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.insert(
        header::X_FRAME_OPTIONS,
        header::HeaderValue::from_static("DENY"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static("frame-ancestors 'none'"),
    );
    resp
}

fn random_token() -> String {
    use base64::Engine;
    let mut b = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut b);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

fn deny(status: StatusCode, msg: &str) -> Response {
    (
        status,
        Json(ApiError {
            error: msg.into(),
            reason: None,
        }),
    )
        .into_response()
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| {
            let (k, v) = c.trim().split_once('=')?;
            (k == name).then(|| v.to_string())
        })
}

/// The exact `Host` values each listener answers to
fn host_ok(headers: &HeaderMap, which: Listener, port: u16) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) else {
        return false;
    };
    match which {
        Listener::Local => {
            host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}")
        }
        Listener::Mesh(ip) => host == format!("{ip}:{port}"),
    }
}

async fn guard(
    State(ctx): State<Ctx>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    let port = ctx.web.port;
    if !host_ok(req.headers(), ctx.listener, port) {
        return deny(StatusCode::FORBIDDEN, "unexpected Host");
    }
    if req.method() != Method::GET && req.method() != Method::POST {
        return deny(StatusCode::METHOD_NOT_ALLOWED, "GET or POST");
    }
    // The sign-in form is posted from a local file (origin `null`); its
    // one-time token is the proof, so it needs no page header
    let sign_in = req.uri().path() == "/login" && ctx.listener == Listener::Local;
    if req.method() == Method::POST && !sign_in {
        let origin_ok = req
            .headers()
            .get(header::ORIGIN)
            .and_then(|o| o.to_str().ok())
            .is_none_or(|o| {
                let host = req
                    .headers()
                    .get(header::HOST)
                    .and_then(|h| h.to_str().ok())
                    .unwrap_or("");
                o == format!("http://{host}")
            });
        if !req.headers().contains_key(CHANGE_HEADER) || !origin_ok {
            return deny(
                StatusCode::FORBIDDEN,
                "changes need the page's own requests",
            );
        }
    }
    let allowed = match ctx.listener {
        Listener::Local => req.uri().path() == "/login" || ctx.web.signed_in(&req),
        Listener::Mesh(own) => mesh_allowed(&ctx, peer.ip(), own).await,
    };
    if !allowed {
        if req.method() == Method::GET && req.uri().path() == "/" && ctx.listener == Listener::Local
        {
            return (StatusCode::UNAUTHORIZED, Html(SIGN_IN_PAGE)).into_response();
        }
        return deny(StatusCode::UNAUTHORIZED, "not allowed");
    }
    next.run(req).await
}

impl WebAdmin {
    /// Whether a request has a session's cookie and, for all but the page
    /// itself, which says nothing, its key
    fn signed_in(&self, req: &Request) -> bool {
        let Some(id) = cookie(req.headers(), SESSION_COOKIE) else {
            return false;
        };
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|_, (t, _)| t.elapsed() < SESSION_TTL);
        let Some((_, key)) = sessions.get(&id) else {
            return false;
        };
        match req.uri().path() {
            "/" => true,
            p if p.starts_with("/download/") => {
                let ticket = req.uri().query().and_then(|q| q.strip_prefix("t="));
                ticket
                    .and_then(|t| self.tickets.lock().unwrap().remove(t))
                    .is_some_and(|t| t.elapsed() < LOGIN_TTL)
            }
            _ => (req.headers().get(CHANGE_HEADER)).is_some_and(|k| k == key.as_str()),
        }
    }
}

/// WireGuard only lets a peer send from its own mesh address, which maps to
/// the node the host allowed. This device's own address does not count:
/// local programs reach that too.
async fn mesh_allowed(ctx: &Ctx, peer: IpAddr, own: Ipv4Addr) -> bool {
    let IpAddr::V4(ip) = peer.to_canonical() else {
        return false;
    };
    if ip == own {
        return false;
    }
    let admins = ctx.web.backend.admins();
    if admins.is_empty() {
        return false;
    }
    let Some((cidr, nodes)) = ctx.web.backend.addresses().await else {
        return false;
    };
    // After renumbering, wait for the host tunnel to authenticate the new addresses.
    cidr.contains(ip)
        && ctx.web.backend.own_mesh_cidr().await == Some(cidr)
        && nodes
            .iter()
            .any(|(id, at)| *at == ip && admins.contains(id))
}

/// The one-time sign-in, from a link (`?t=`) or, so the token stays off
/// command lines and out of history, a form the CLI or tray app has the
/// browser post from a private file (`t=` in the body)
async fn login(State(ctx): State<Ctx>, uri: axum::http::Uri, body: String) -> Response {
    let field = |s: &str| {
        s.split('&')
            .find_map(|kv| kv.strip_prefix("t="))
            .map(str::to_string)
    };
    let token = field(uri.query().unwrap_or(""))
        .or_else(|| field(&body))
        .unwrap_or_default();
    let valid = {
        let mut logins = ctx.web.logins.lock().unwrap();
        logins
            .remove(&token)
            .is_some_and(|t| t.elapsed() < LOGIN_TTL)
    };
    if !valid || ctx.listener != Listener::Local {
        return (StatusCode::UNAUTHORIZED, Html(SIGN_IN_PAGE)).into_response();
    }
    let (session, key) = (random_token(), random_token());
    ctx.web
        .sessions
        .lock()
        .unwrap()
        .insert(session.clone(), (Instant::now(), key.clone()));
    let cookie = format!(
        "{SESSION_COOKIE}={session}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}",
        SESSION_TTL.as_secs()
    );
    // Moving on from this page rather than redirecting: a navigation the page
    // itself starts is same-site, so the strict cookie goes along even when
    // the sign-in came from a local file
    let next = format!(
        "<!DOCTYPE html><meta charset=\"utf-8\"><title>retail</title>\
         <script>localStorage.setItem(\"key\",\"{key}\");location.replace(\"/\")</script>"
    );
    (
        [
            (header::SET_COOKIE, cookie),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        Html(next),
    )
        .into_response()
}

/// For one download within two minutes
async fn ticket(State(ctx): State<Ctx>) -> Response {
    let ticket = random_token();
    let mut tickets = ctx.web.tickets.lock().unwrap();
    tickets.retain(|_, t| t.elapsed() < LOGIN_TTL);
    tickets.insert(ticket.clone(), Instant::now());
    Json(serde_json::json!({ "ticket": ticket })).into_response()
}

async fn page() -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Html(PAGE)).into_response()
}

#[derive(Serialize)]
struct StatusView {
    server: ServerStatus,
    admins: Vec<i64>,
    clients: Vec<ClientFiles>,
    /// Where allowed devices open this page
    mesh_url: Option<String>,
    /// Opened on the server's own device, where backups are made
    local: bool,
    /// The device this page is open on, if not the server's own
    from_ip: Option<IpAddr>,
}

async fn status(State(ctx): State<Ctx>, ConnectInfo(peer): ConnectInfo<SocketAddr>) -> Response {
    let b = &ctx.web.backend;
    let view = StatusView {
        server: b.status().await,
        admins: b.admins(),
        clients: ctx.web.clients(),
        mesh_url: (b.own_ip().await).map(|ip| format!("http://{ip}:{}", ctx.web.port)),
        local: ctx.listener == Listener::Local,
        from_ip: (ctx.listener != Listener::Local).then(|| peer.ip()),
    };
    Json(view).into_response()
}

fn done(r: Result<(), String>) -> Response {
    match r {
        Ok(()) => Json(serde_json::json!({"ok": true})).into_response(),
        Err(e) => deny(StatusCode::BAD_REQUEST, &e),
    }
}

async fn start(State(ctx): State<Ctx>) -> Response {
    done(ctx.web.backend.start().await)
}

async fn stop(State(ctx): State<Ctx>) -> Response {
    done(ctx.web.backend.stop().await)
}

async fn set_mesh_cidr(State(ctx): State<Ctx>, Json(req): Json<MeshCidrRequest>) -> Response {
    done(ctx.web.backend.set_mesh_cidr(req.mesh_cidr).await)
}

async fn create_invite(State(ctx): State<Ctx>, Json(req): Json<InviteRequest>) -> Response {
    match ctx.web.backend.invite(req).await {
        Ok(inv) => Json(inv).into_response(),
        Err(e) => deny(StatusCode::BAD_REQUEST, &e),
    }
}

async fn wireguard(
    State(ctx): State<Ctx>,
    Json(req): Json<retail_proto::api::WireguardRequest>,
) -> Response {
    match ctx.web.backend.wireguard(req).await {
        Ok(r) => Json(r).into_response(),
        Err(e) => deny(StatusCode::BAD_REQUEST, &e),
    }
}

async fn named_code(State(ctx): State<Ctx>, Path(id): Path<i64>) -> Response {
    match ctx.web.backend.named_code(id).await {
        Ok(code) => Json(InviteResponse {
            code,
            expires_at: 0,
        })
        .into_response(),
        Err(e) => deny(StatusCode::BAD_REQUEST, &e),
    }
}

async fn revoke(State(ctx): State<Ctx>, Path(id): Path<i64>) -> Response {
    done(ctx.web.backend.revoke(id).await)
}

async fn remove_invited(
    State(ctx): State<Ctx>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(id): Path<i64>,
    Json(req): Json<retail_proto::api::RemoveInvitedRequest>,
) -> Response {
    let b = &ctx.web.backend;
    let mut keep = req.keep;
    // Whoever manages from another device does not cut themselves off
    if let Listener::Mesh(_) = ctx.listener {
        let nodes = b.status().await.nodes;
        let from = nodes.iter().filter(|n| IpAddr::V4(n.ip) == peer.ip());
        keep.extend(from.map(|n| n.id));
    }
    done(b.remove_invited(id, keep).await)
}

async fn delete_node(
    State(ctx): State<Ctx>,
    Path(id): Path<i64>,
    body: axum::body::Bytes,
) -> Response {
    let req: retail_proto::api::RemoveRequest = serde_json::from_slice(&body).unwrap_or_default();
    done(ctx.web.backend.delete_node(id, req.revoke_invite).await)
}

async fn set_routes(
    State(ctx): State<Ctx>,
    Path(id): Path<i64>,
    Json(req): Json<retail_proto::api::RoutesRequest>,
) -> Response {
    done(ctx.web.backend.set_routes(id, req.routes).await)
}

async fn renew(
    State(ctx): State<Ctx>,
    Path(id): Path<i64>,
    Json(req): Json<retail_proto::api::RenewRequest>,
) -> Response {
    done(ctx.web.backend.renew(id, req.never).await)
}

async fn set_expiry(
    State(ctx): State<Ctx>,
    Json(req): Json<retail_proto::api::ExpiryRequest>,
) -> Response {
    done(
        ctx.web
            .backend
            .set_expiry(req.key_expiry_days, req.remove_inactive_days)
            .await,
    )
}

/// A backup holds the server's keys, so only the server's own device makes
/// or restores one, not devices allowed to manage it over the network
async fn backup(
    State(ctx): State<Ctx>,
    Json(req): Json<retail_proto::api::BackupRequest>,
) -> Response {
    if ctx.listener != Listener::Local {
        return deny(
            StatusCode::FORBIDDEN,
            "backups are made on the server's own device",
        );
    }
    match ctx.web.backend.backup(req.passphrase).await {
        Ok(backup) => Json(retail_proto::api::BackupResponse { backup }).into_response(),
        Err(e) => deny(StatusCode::BAD_REQUEST, &e),
    }
}

async fn restore(
    State(ctx): State<Ctx>,
    Json(req): Json<retail_proto::api::RestoreRequest>,
) -> Response {
    if ctx.listener != Listener::Local {
        return deny(
            StatusCode::FORBIDDEN,
            "backups are restored on the server's own device",
        );
    }
    done(ctx.web.backend.restore(req.backup, req.passphrase).await)
}

async fn set_admin(
    State(ctx): State<Ctx>,
    Path(id): Path<i64>,
    Json(req): Json<retail_proto::api::AdminRequest>,
) -> Response {
    done(ctx.web.backend.set_admin(id, req.allowed))
}

async fn set_tags(
    State(ctx): State<Ctx>,
    Path(id): Path<i64>,
    Json(req): Json<retail_proto::api::TagsRequest>,
) -> Response {
    done(ctx.web.backend.set_tags(id, req.tags).await)
}

async fn set_group(
    State(ctx): State<Ctx>,
    Json(req): Json<retail_proto::group::Group>,
) -> Response {
    done(ctx.web.backend.set_group(req).await)
}

async fn delete_group(State(ctx): State<Ctx>, Path(id): Path<i64>) -> Response {
    done(ctx.web.backend.delete_group(id).await)
}

async fn set_node_groups(
    State(ctx): State<Ctx>,
    Path(id): Path<i64>,
    Json(req): Json<retail_proto::api::GroupsRequest>,
) -> Response {
    done(ctx.web.backend.set_node_groups(id, req.groups).await)
}

async fn set_invite_groups(
    State(ctx): State<Ctx>,
    Path(id): Path<i64>,
    Json(req): Json<retail_proto::api::GroupsRequest>,
) -> Response {
    done(ctx.web.backend.set_invite_groups(id, req.groups).await)
}

async fn set_acl(
    State(ctx): State<Ctx>,
    Json(req): Json<retail_proto::api::AclRequest>,
) -> Response {
    done(ctx.web.backend.set_acl(req.acl).await)
}

async fn set_helper_device(
    State(ctx): State<Ctx>,
    Json(req): Json<retail_proto::api::HelperDeviceRequest>,
) -> Response {
    // The device hosting the server cannot be its own helper
    if req.id.is_some() && req.id == ctx.web.backend.status().await.own {
        return deny(
            StatusCode::BAD_REQUEST,
            "the device hosting the server cannot be its helper node",
        );
    }
    done(ctx.web.backend.set_helper_device(req.id).await)
}

async fn set_tunnel(
    State(ctx): State<Ctx>,
    Json(req): Json<retail_proto::api::TunnelRequest>,
) -> Response {
    done(ctx.web.backend.set_tunnel(req.on).await)
}

async fn upload(
    State(ctx): State<Ctx>,
    Path((variant, name)): Path<(String, String)>,
    body: axum::body::Body,
) -> Response {
    let here = ctx.listener == Listener::Local;
    store(ctx.web.backend.as_ref(), &variant, &name, body, here).await
}

/// Stores one program file for a client variant (a macOS build, say), so
/// the page can hand that client out. Only the files a client needs are
/// accepted, and only if they are executables for that system. `here`: from
/// this device, not another one.
async fn store(
    b: &dyn Backend,
    variant: &str,
    name: &str,
    body: axum::body::Body,
    here: bool,
) -> Response {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;
    let Some(dir) = b.upload_dir(variant) else {
        return deny(StatusCode::NOT_FOUND, "no such client");
    };
    let os = variant.split('-').next().unwrap_or("");
    let exe = |n: &str| {
        if os == "windows" {
            format!("{n}.exe")
        } else {
            n.to_string()
        }
    };
    let mut wanted = vec![
        exe("retail-tray"),
        exe("retaild"),
        exe("retail"),
        exe("retail-app"),
    ];
    if os == "windows" {
        wanted.push("wintun.dll".into());
    }
    if !wanted.iter().any(|w| w == name) {
        return deny(
            StatusCode::BAD_REQUEST,
            &format!("expected one of: {}", wanted.join(", ")),
        );
    }
    // From another device, only missing files may be supplied: the files
    // present (an official set checked against its checksums, or ones the
    // owner put there) go into every installer and are replaced only here
    if !here && tokio::fs::try_exists(dir.join(name)).await.unwrap_or(true) {
        return deny(
            StatusCode::CONFLICT,
            "this file is already there; it can only be replaced on the server's own device",
        );
    }
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        return deny(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    let tmp = dir.join(format!("{name}.upload"));
    let result: Result<(), String> = async {
        let mut file = tokio::fs::File::create(&tmp)
            .await
            .map_err(|e| e.to_string())?;
        let mut stream = body.into_data_stream();
        let mut head: Vec<u8> = Vec::new();
        // A body that is streamed is not held to the router's limit
        let mut room = MAX_UPLOAD;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| e.to_string())?;
            room = (room.checked_sub(chunk.len())).ok_or("this file is too large")?;
            if head.len() < 4 {
                head.extend_from_slice(&chunk[..chunk.len().min(4 - head.len())]);
            }
            file.write_all(&chunk).await.map_err(|e| e.to_string())?;
        }
        file.flush().await.map_err(|e| e.to_string())?;
        if !executable_for(os, &head) {
            return Err(format!("this is not a {os} program file"));
        }
        Ok(())
    }
    .await;
    if let Err(e) = result {
        let _ = tokio::fs::remove_file(&tmp).await;
        return deny(StatusCode::BAD_REQUEST, &e);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
    }
    match tokio::fs::rename(&tmp, dir.join(name)).await {
        Ok(()) => Json(serde_json::json!({"ok": true})).into_response(),
        Err(e) => deny(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

/// PE for Windows, ELF for Linux, Mach-O (or universal) for macOS
fn executable_for(os: &str, head: &[u8]) -> bool {
    match os {
        "windows" => head.starts_with(b"MZ"),
        "linux" => head.starts_with(b"\x7fELF"),
        "macos" => matches!(
            head,
            [0xcf, 0xfa, 0xed, 0xfe] | [0xce, 0xfa, 0xed, 0xfe] | [0xca, 0xfe, 0xba, 0xbe]
        ),
        _ => false,
    }
}

#[derive(Deserialize)]
struct QrReq {
    text: String,
}

/// An SVG QR code, so phones can scan invite codes off the page
async fn qr(Json(req): Json<QrReq>) -> Response {
    if req.text.len() > 2048 {
        return deny(StatusCode::PAYLOAD_TOO_LARGE, "too long for a QR code");
    }
    let Ok(code) = qrcode::QrCode::new(req.text.as_bytes()) else {
        return deny(StatusCode::BAD_REQUEST, "cannot encode");
    };
    let n = code.width();
    let quiet = 4;
    let size = n + 2 * quiet;
    let mut path = String::new();
    for (i, c) in code.to_colors().iter().enumerate() {
        if *c == qrcode::Color::Dark {
            path.push_str(&format!("M{} {}h1v1h-1z", i % n + quiet, i / n + quiet));
        }
    }
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {size} {size}" shape-rendering="crispEdges"><rect width="{size}" height="{size}" fill="#fff"/><path d="{path}" fill="#000"/></svg>"##
    );
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        svg,
    )
        .into_response()
}

async fn fetch_client(State(ctx): State<Ctx>, Path(variant): Path<String>) -> Response {
    done(ctx.web.backend.fetch_client(&variant).await)
}

/// A client for one OS with the named invite's current code inside. Missing
/// program files come from the official release first, when possible.
async fn download(
    State(ctx): State<Ctx>,
    Path((invite, variant)): Path<(i64, String)>,
) -> Response {
    ctx.web.package(invite, &variant).await
}

impl WebAdmin {
    /// The client package of a named invite for one `<os>-<arch>`, fetching
    /// the official client first if this server lacks it. Also served to the
    /// tray app through the daemon's local API.
    pub async fn package(&self, invite: i64, variant: &str) -> Response {
        package_response(self.backend.as_ref(), invite, variant).await
    }

    /// The programs installers are made of, one entry per kind of system
    pub fn clients(&self) -> Vec<ClientFiles> {
        (self.backend.clients().into_iter())
            .map(|c| ClientFiles {
                id: c.id,
                label: c.label,
                missing: c.missing,
                fetchable: c.fetchable,
            })
            .collect()
    }

    pub async fn fetch(&self, variant: &str) -> Result<(), String> {
        self.backend.fetch_client(variant).await
    }

    /// Takes a program file from this device's user
    pub async fn supply(&self, variant: &str, name: &str, body: axum::body::Body) -> Response {
        store(self.backend.as_ref(), variant, name, body, true).await
    }
}

async fn package_response(b: &dyn Backend, invite: i64, variant: &str) -> Response {
    let find = || b.clients().into_iter().find(|c| c.id == variant);
    let Some(mut source) = find() else {
        return deny(StatusCode::NOT_FOUND, "no such client");
    };
    if !source.missing.is_empty() && source.fetchable {
        if let Err(e) = b.fetch_client(variant).await {
            return deny(StatusCode::BAD_GATEWAY, &e);
        }
        match find() {
            Some(s) => source = s,
            None => return deny(StatusCode::NOT_FOUND, "no such client"),
        }
    }
    if !source.missing.is_empty() {
        return deny(
            StatusCode::NOT_FOUND,
            &format!(
                "files missing for this client: {}",
                source.missing.join(", ")
            ),
        );
    }
    let code = match b.named_code(invite).await {
        Ok(c) => c,
        Err(e) => return deny(StatusCode::BAD_REQUEST, &e),
    };
    let status = b.status().await;
    let name = status
        .invites
        .iter()
        .find(|i| i.id == invite)
        .and_then(|i| i.name.clone())
        .unwrap_or_default();
    match package::build(&source, &code, &name).await {
        Ok((len, body)) => {
            let file = package::file_name(&source, &name);
            let disposition = format!("attachment; filename=\"{file}\"");
            (
                [
                    (header::CONTENT_TYPE, "application/octet-stream".to_string()),
                    (header::CONTENT_LENGTH, len.to_string()),
                    (header::CONTENT_DISPOSITION, disposition),
                    (header::CACHE_CONTROL, "no-store".to_string()),
                ],
                body,
            )
                .into_response()
        }
        Err(e) => deny(StatusCode::INTERNAL_SERVER_ERROR, &format!("{e}")),
    }
}

/// Directory of prebuilt clients for other systems: `<dir>/<os>-<arch>/`
pub fn clients_dir(state_dir: &std::path::Path) -> PathBuf {
    state_dir.join("clients")
}

const PAGE: &str = include_str!("page.html");

const SIGN_IN_PAGE: &str = r#"<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>retail</title><style>body{font:15px system-ui,sans-serif;background:#f6f7f9;color:#1f2328;display:grid;place-items:center;min-height:100vh;margin:0}
main{background:#fff;border-radius:14px;padding:28px 32px;max-width:420px;box-shadow:0 1px 3px #0001}h1{font-size:18px;margin:0 0 10px}code{background:#eef2ff;padding:2px 6px;border-radius:6px}
@media(prefers-color-scheme:dark){body{background:#16181d;color:#e6e8eb}main{background:#1f2228}code{background:#24304a}}</style>
<main><h1>Sign-in needed</h1><p>Click <b>Manage on the web</b> on retail's server page, or run <code>retail server web</code> on this computer. A link works once, within 2 minutes.</p></main>
<script>const T={ko:["로그인이 필요합니다","retail의 서버 화면에서 <b>웹에서 관리</b>를 누르거나, 이 컴퓨터에서 <code>retail server web</code>을 실행하세요. 링크는 2분 안에 한 번만 쓸 수 있습니다."],
ja:["ログインが必要です","retail のサーバー画面で <b>Web で管理</b> を押すか、このコンピューターで <code>retail server web</code> を実行してください。リンクは 2 分以内に 1 回だけ使えます。"],
zh:["需要登录","请在 retail 的服务器页面中点击 <b>在网页中管理</b>，或在这台电脑上运行 <code>retail server web</code>。链接只能在 2 分钟内使用一次。"],
es:["Hay que iniciar sesión","Pulsa <b>Gestionar en la web</b> en la página del servidor de retail, o ejecuta <code>retail server web</code> en este equipo. Un enlace sirve una vez, en 2 minutos."]};
const l=(navigator.languages||[navigator.language]).map(x=>String(x).slice(0,2).toLowerCase()).find(x=>T[x]||x==="en");
if(T[l]){document.documentElement.lang=l;document.querySelector("h1").textContent=T[l][0];document.querySelector("p").innerHTML=T[l][1]}</script></html>"#;

#[cfg(test)]
mod tests;
