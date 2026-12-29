//! Loopback HTTP API for the `retail` CLI. Every request needs the
//! `X-Retail-Local` header (a custom header forces a CORS preflight, which is
//! never answered) and a loopback `Host` (defeats DNS rebinding). Requests that
//! change anything also need the token from `retail_proto::local::token_path`,
//! readable only by users allowed to control retail. Stopping the daemon and
//! giving a proxy the Windows sign-in need the administrator token
//! (`retail_proto::local::admin_token_path`).

use std::sync::Arc;

use axum::extract::Path;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use retail_proto::api::{
    ApiError, HelperStartRequest, HelperStatus, InviteRequest, PrefsRequest, ServerSelect,
    ServerStartRequest, SshAccess, SshAction, SshAnswer, SshDeviceRequest, SshOpen, SystemProxy,
    TrustAction, UpRequest,
};

use crate::backend::Backend;

pub const LOCAL_HEADER: &str = "x-retail-local";

#[cfg(target_os = "macos")]
pub fn bind_unix(
    addr: std::net::SocketAddr,
) -> anyhow::Result<Option<(tokio::net::UnixListener, UnixSocketPath)>> {
    use anyhow::Context;
    use std::os::unix::fs::PermissionsExt;

    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        return Ok(None);
    }
    let Some(path) = retail_proto::local::macos_socket_path(addr) else {
        return Ok(None);
    };
    let dir = path
        .parent()
        .context("the local API socket needs a directory")?;
    // /var/run is group-writable on macOS. A directory directly under
    // /private/var can keep the entire socket path protected.
    anyhow::ensure!(
        dir.parent().is_some_and(retail_proto::programs::root_only),
        "the local API socket parent is writable by users other than root"
    );
    retail_proto::programs::make_root_only(dir)
        .context("creating the local API socket directory")?;
    if let Some(stale) = retail_proto::local::macos_socket(addr)? {
        std::fs::remove_file(stale).context("removing the old local API socket")?;
    }
    let listener = tokio::net::UnixListener::bind(&path)
        .with_context(|| format!("binding local API on {}", path.display()))?;
    let path = UnixSocketPath(path);
    // Access to the token still controls mutations, the same as on TCP.
    std::fs::set_permissions(&path.0, std::fs::Permissions::from_mode(0o666))
        .context("setting permissions on the local API socket")?;
    Ok(Some((listener, path)))
}

#[cfg(target_os = "macos")]
pub struct UnixSocketPath(std::path::PathBuf);

#[cfg(target_os = "macos")]
impl Drop for UnixSocketPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Who is at the other end of the local API's socket
#[cfg(target_os = "macos")]
#[derive(Clone, Copy)]
pub struct UnixCaller(Option<u32>);

#[cfg(target_os = "macos")]
impl
    axum::extract::connect_info::Connected<
        axum::serve::IncomingStream<'_, tokio::net::UnixListener>,
    > for UnixCaller
{
    fn connect_info(s: axum::serve::IncomingStream<'_, tokio::net::UnixListener>) -> Self {
        UnixCaller(s.io().peer_cred().ok().map(|c| c.uid()))
    }
}

/// Who a request comes from, as the kernel says. `None` where it does not (a
/// TCP connection on macOS), and on Windows for all but terminals.
#[derive(Clone)]
struct Uid(crate::ssh::Caller);

/// Whether the request carried the administrator token
#[derive(Clone, Copy)]
struct Admin(bool);

pub fn router(
    backend: Arc<Backend>,
    token: Arc<String>,
    admin: Arc<String>,
    api: std::net::SocketAddr,
) -> Router {
    Router::new()
        .route("/status", get(status))
        .route("/up", post(up))
        .route("/down", post(down))
        .route("/logout", post(logout))
        .route("/update/check", post(update_check))
        .route("/update/install", post(update_install))
        .route("/servers/switch", post(switch_server))
        .route("/servers/forget", post(forget_server))
        .route("/prefs", post(prefs))
        .route("/wake", post(wake))
        .route("/files/{id}/accept", post(accept_file))
        .route("/files/{id}/decline", post(decline_file))
        .route("/files/{id}/saved", post(file_saved))
        .route("/trust", post(trust))
        .route("/ssh/access", post(ssh_access))
        .route("/ssh/devices", post(ssh_device))
        .route("/ssh/requests/{id}", post(ssh_answer))
        .route("/ssh/sessions/{id}/end", post(ssh_end))
        .route("/ssh/open", post(ssh_open))
        .route("/ssh/stream/{ticket}", post(ssh_stream))
        .route("/server", get(server_status))
        .route("/server/start", post(server_start))
        .route("/server/stop", post(server_stop))
        .route("/server/mesh-cidr", post(server_mesh_cidr))
        .route("/server/invite", post(server_invite))
        .route("/server/wireguard", post(server_wireguard))
        .route("/server/nodes/{id}/delete", post(server_delete_node))
        .route("/server/nodes/{id}/tags", post(server_tags))
        .route("/server/nodes/{id}/groups", post(server_node_groups))
        .route("/server/groups", post(server_group))
        .route("/server/groups/{id}/delete", post(server_delete_group))
        .route("/server/nodes/{id}/admin", post(server_admin))
        .route("/server/nodes/{id}/routes", post(server_routes))
        .route("/server/nodes/{id}/renew", post(server_renew))
        .route("/server/expiry", post(server_expiry))
        .route("/server/backup", post(server_backup))
        .route("/server/restore", post(server_restore))
        .route("/server/audit", get(server_audit))
        .route("/server/acl", post(server_acl))
        .route("/server/helper-device", post(server_helper_device))
        .route("/server/tunnel", post(server_tunnel))
        .route("/server/invites/{id}/revoke", post(server_revoke_invite))
        .route("/server/invites/{id}/groups", post(server_invite_groups))
        .route("/server/invites/{id}/remove", post(server_remove_invited))
        // POST so the guard asks for the token: the answer is a reusable invite
        .route("/server/invites/{id}/code", post(server_named_code))
        // The installer of a named invite, for the tray's server window
        .route(
            "/server/invites/{id}/package/{variant}",
            post(server_package),
        )
        .route("/server/clients", get(server_clients))
        .route("/server/clients/{variant}/fetch", post(server_fetch_client))
        .route(
            "/server/clients/{variant}/{name}",
            post(server_supply_client)
                .layer(axum::extract::DefaultBodyLimit::max(retail_web::MAX_UPLOAD)),
        )
        .route("/helper", get(helper_status))
        // POST so the guard asks for the token: the code carries the helper's secret
        .route("/helper/status", post(helper_status_with_code))
        .route("/helper/start", post(helper_start))
        .route("/helper/stop", post(helper_stop))
        .route("/proxy/system", post(system_proxy))
        .route("/web/login", post(web_login))
        .route("/shutdown", post(shutdown))
        .layer(middleware::from_fn(move |req: Request, next: Next| {
            guard(token.clone(), admin.clone(), api, req, next)
        }))
        .with_state(backend)
}

async fn guard(
    token: Arc<String>,
    admin: Arc<String>,
    api: std::net::SocketAddr,
    mut req: Request,
    next: Next,
) -> Response {
    let host_ok = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(|h| h.rsplit_once(':').map_or(h, |(name, _)| name))
        .is_some_and(|name| matches!(name, "127.0.0.1" | "localhost" | "[::1]"));
    if !host_ok || !req.headers().contains_key(LOCAL_HEADER) {
        return error(StatusCode::FORBIDDEN, "forbidden");
    }
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0);
    let user = peer.and_then(|p| local_user(p, api));
    let terminals = req.uri().path().starts_with("/ssh/");
    if terminals || req.method() != axum::http::Method::GET {
        let given = req
            .headers()
            .get(retail_proto::local::TOKEN_HEADER)
            .map(|v| v.as_bytes());
        let token = given.is_some_and(|g| same_secret(g, token.as_bytes()));
        // Nor may such a program choose which devices get in
        let guarded = terminals || req.uri().path() == "/trust";
        if !allowed(guarded, token, user.is_some()) {
            if user.is_some() {
                return error(
                    StatusCode::FORBIDDEN,
                    "this needs the token: sign in to this computer again",
                );
            }
            return error(
                StatusCode::FORBIDDEN,
                "not allowed: run as administrator/root, or (Linux) join the `retail` group",
            );
        }
    }
    let is_admin = req
        .headers()
        .get(retail_proto::local::ADMIN_HEADER)
        .is_some_and(|g| same_secret(g.as_bytes(), admin.as_bytes()))
        || user == Some(LocalUser::Root);
    req.extensions_mut().insert(Admin(is_admin));
    #[cfg(target_os = "macos")]
    let uid = req
        .extensions()
        .get::<axum::extract::ConnectInfo<UnixCaller>>()
        .and_then(|c| c.0.0);
    #[cfg(target_os = "linux")]
    let uid = peer.and_then(|p| retail_proto::listener::peer_uid(p, api));
    #[cfg(windows)]
    let uid = (peer.filter(|_| terminals)).and_then(|p| crate::ssh::login::who(p, api, is_admin));
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    let uid = None;
    req.extensions_mut().insert(Uid(uid));
    next.run(req).await
}

/// Whether a request may change something. Being the user is not enough for
/// terminals: a program shut in a sandbox or container that shares this
/// computer's network has the user's number too, but not their files, and a
/// terminal would be the way out.
fn allowed(terminals: bool, token: bool, user: bool) -> bool {
    token || (user && !terminals)
}

#[derive(Clone, Copy, PartialEq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
enum LocalUser {
    Root,
    Member,
}

/// On Linux, who is asking, from the kernel's socket table: root, or a
/// member of the `retail` group as /etc/group says now. A user added to the
/// group can use the tray app at once, before signing in again gives their
/// processes the group (and the token file). Elsewhere the token decides.
#[cfg(target_os = "linux")]
fn local_user(peer: std::net::SocketAddr, api: std::net::SocketAddr) -> Option<LocalUser> {
    let uid = retail_proto::listener::peer_uid(peer, api)?;
    if uid == 0 {
        return Some(LocalUser::Root);
    }
    in_group(uid, "retail").then_some(LocalUser::Member)
}

#[cfg(not(target_os = "linux"))]
fn local_user(_peer: std::net::SocketAddr, _api: std::net::SocketAddr) -> Option<LocalUser> {
    None
}

/// Whether the user is in `group`, by name in its member list or as their
/// primary group
#[cfg(target_os = "linux")]
fn in_group(uid: u32, group: &str) -> bool {
    let (Ok(passwd), Ok(groups)) = (
        std::fs::read_to_string("/etc/passwd"),
        std::fs::read_to_string("/etc/group"),
    ) else {
        return false;
    };
    let Some((name, primary)) = passwd.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.len() > 3 && f[2].parse() == Ok(uid)).then(|| (f[0].to_string(), f[3].to_string()))
    }) else {
        return false;
    };
    groups.lines().any(|l| {
        let f: Vec<&str> = l.split(':').collect();
        f.len() > 3 && f[0] == group && (f[2] == primary || f[3].split(',').any(|m| m == name))
    })
}

/// Ends the daemon the way a service stop would, undoing its system changes
/// (Windows has no stop signal for it). Administrators only.
async fn shutdown(
    State(b): State<Arc<Backend>>,
    axum::Extension(Admin(admin)): axum::Extension<Admin>,
) -> Response {
    if !admin {
        return error(
            StatusCode::FORBIDDEN,
            "only an administrator can stop retaild",
        );
    }
    b.stop_requested.notify_one();
    StatusCode::NO_CONTENT.into_response()
}

fn error(status: StatusCode, msg: impl Into<String>) -> Response {
    (
        status,
        Json(ApiError {
            error: msg.into(),
            reason: None,
            detail: None,
        }),
    )
        .into_response()
}

fn failed(e: anyhow::Error) -> Response {
    error(StatusCode::BAD_REQUEST, format!("{e:#}"))
}

/// `failed` for a request that contacts the server: says why it could not be reached
fn not_reached(e: anyhow::Error) -> Response {
    let reason =
        Some(crate::failure::classify(&e)).filter(|r| *r != retail_proto::api::FailReason::Other);
    (
        StatusCode::BAD_REQUEST,
        Json(ApiError {
            error: format!("{e:#}"),
            reason,
            detail: Some(crate::failure::detail(&e)),
        }),
    )
        .into_response()
}

async fn status(State(b): State<Arc<Backend>>) -> Response {
    Json(b.status().await).into_response()
}

pub(crate) async fn up(State(b): State<Arc<Backend>>, Json(req): Json<UpRequest>) -> Response {
    match b.up(req).await {
        Ok(()) => Json(b.status().await).into_response(),
        Err(e) => not_reached(e),
    }
}

async fn down(State(b): State<Arc<Backend>>) -> Response {
    match b.down().await {
        Ok(()) => Json(b.status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn logout(State(b): State<Arc<Backend>>) -> Response {
    match b.logout().await {
        Ok(()) => Json(b.status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn update_check(State(b): State<Arc<Backend>>) -> Response {
    match b.updater.check().await {
        Ok(()) => Json(b.status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn update_install(State(b): State<Arc<Backend>>) -> Response {
    match b.updater.start_install() {
        Ok(()) => Json(b.status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn switch_server(State(b): State<Arc<Backend>>, Json(req): Json<ServerSelect>) -> Response {
    match b.switch_server(&req.server).await {
        Ok(()) => Json(b.status().await).into_response(),
        Err(e) => not_reached(e),
    }
}

async fn forget_server(State(b): State<Arc<Backend>>, Json(req): Json<ServerSelect>) -> Response {
    match b.forget_server(&req.server).await {
        Ok(()) => Json(b.status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn prefs(
    State(b): State<Arc<Backend>>,
    axum::Extension(Admin(admin)): axum::Extension<Admin>,
    Json(req): Json<PrefsRequest>,
) -> Response {
    match b.set_prefs(req, admin).await {
        Ok(()) => Json(b.status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn accept_file(
    State(b): State<Arc<Backend>>,
    axum::extract::Path(id): axum::extract::Path<u64>,
) -> Response {
    match b.accept_file(id) {
        Ok((offer, body)) => {
            let mut r = Response::new(body);
            r.headers_mut()
                .insert(axum::http::header::CONTENT_LENGTH, offer.size.into());
            r.headers_mut().insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/octet-stream"),
            );
            r
        }
        Err(e) => failed(e),
    }
}

async fn decline_file(
    State(b): State<Arc<Backend>>,
    axum::extract::Path(id): axum::extract::Path<u64>,
) -> Response {
    b.decline_file(id);
    Json(serde_json::json!({})).into_response()
}

async fn file_saved(
    State(b): State<Arc<Backend>>,
    axum::extract::Path(id): axum::extract::Path<u64>,
) -> Response {
    b.file_saved(id);
    Json(serde_json::json!({})).into_response()
}

async fn done(b: &Backend, result: anyhow::Result<()>) -> Response {
    match result {
        Ok(()) => Json(b.status().await).into_response(),
        Err(e) => failed(e),
    }
}

/// Goes on when the app that asked has given up waiting: what was turned off
/// or blocked is not to stay as it was
async fn to_the_end<T: Send + 'static>(
    work: impl Future<Output = anyhow::Result<T>> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::spawn(work).await?
}

async fn trust(State(b): State<Arc<Backend>>, Json(req): Json<TrustAction>) -> Response {
    let work = {
        let b = b.clone();
        async move { b.trust(req).await }
    };
    done(&b, to_the_end(work).await).await
}

async fn ssh_access(
    State(b): State<Arc<Backend>>,
    axum::Extension(uid): axum::Extension<Uid>,
    Json(req): Json<SshAccess>,
) -> Response {
    let gives = req.on == Some(true) || req.always_own == Some(true);
    let work = {
        let b = b.clone();
        async move { b.ssh_access(uid.0, req).await }
    };
    // Turned on later than the user was told it failed would be a surprise
    let result = if gives {
        work.await
    } else {
        to_the_end(work).await
    };
    done(&b, result).await
}

async fn ssh_device(
    State(b): State<Arc<Backend>>,
    axum::Extension(uid): axum::Extension<Uid>,
    Json(req): Json<SshDeviceRequest>,
) -> Response {
    let gives = req.action == SshAction::Allow;
    let work = {
        let b = b.clone();
        async move { b.ssh_device(uid.0, req).await }
    };
    let result = if gives {
        work.await
    } else {
        to_the_end(work).await
    };
    done(&b, result).await
}

async fn ssh_answer(
    State(b): State<Arc<Backend>>,
    Path(id): Path<u64>,
    axum::Extension(uid): axum::Extension<Uid>,
    Json(req): Json<SshAnswer>,
) -> Response {
    done(&b, b.ssh_answer(uid.0, id, req).await).await
}

async fn ssh_end(State(b): State<Arc<Backend>>, Path(id): Path<u64>) -> Response {
    b.ssh_end(id);
    done(&b, Ok(())).await
}

/// A line of JSON for each step, and the connection closes after the last
async fn ssh_open(State(b): State<Arc<Backend>>, Json(req): Json<SshOpen>) -> Response {
    let steps = match b.ssh_open(req).await {
        Ok(s) => s,
        Err(e) => return failed(e),
    };
    let lines = futures_util::stream::unfold(steps, |mut steps| async {
        let mut line = serde_json::to_vec(&steps.recv().await?);
        if let Ok(l) = &mut line {
            l.push(b'\n');
        }
        Some((line, steps))
    });
    Response::new(axum::body::Body::from_stream(lines))
}

/// Becomes the connection to the other device's SSH server
async fn ssh_stream(
    State(b): State<Arc<Backend>>,
    Path(ticket): Path<String>,
    mut req: Request,
) -> Response {
    let Some(upgrade) = (req.extensions_mut()).remove::<hyper::upgrade::OnUpgrade>() else {
        return error(StatusCode::BAD_REQUEST, "not an upgrade");
    };
    let terminal = match b.ssh_take(&ticket).await {
        Ok(t) => t,
        Err(e) => return failed(e),
    };
    tokio::spawn(async move {
        if let Ok(local) = upgrade.await {
            terminal.run(hyper_util::rt::TokioIo::new(local)).await;
        }
    });
    (
        StatusCode::SWITCHING_PROTOCOLS,
        [
            (header::CONNECTION, "upgrade"),
            (header::UPGRADE, "retail-ssh"),
        ],
    )
        .into_response()
}

async fn wake(
    State(b): State<Arc<Backend>>,
    Json(req): Json<retail_proto::api::WakeRequest>,
) -> Response {
    match b.wake(&req.peer).await {
        Ok(sent_by) => Json(retail_proto::api::WakeResponse { sent_by }).into_response(),
        Err(e) => failed(e),
    }
}

async fn server_status(State(b): State<Arc<Backend>>) -> Response {
    Json(b.server_status().await).into_response()
}

async fn server_start(
    State(b): State<Arc<Backend>>,
    Json(req): Json<ServerStartRequest>,
) -> Response {
    match b.server_start(req).await {
        Ok(()) => Json(b.server_status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn server_stop(State(b): State<Arc<Backend>>) -> Response {
    match b.server_stop().await {
        Ok(()) => Json(b.server_status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn server_mesh_cidr(
    State(b): State<Arc<Backend>>,
    Json(req): Json<retail_proto::api::MeshCidrRequest>,
) -> Response {
    match b.set_mesh_cidr(&req.mesh_cidr).await {
        Ok(()) => Json(b.server_status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn server_named_code(State(b): State<Arc<Backend>>, Path(id): Path<i64>) -> Response {
    match b.host.named_code(id).await {
        Ok(code) => Json(retail_proto::api::InviteResponse {
            code,
            expires_at: 0,
        })
        .into_response(),
        Err(e) => failed(e),
    }
}

const NO_WEB: &str = "the web admin page is off, which also makes installers";

async fn server_clients(State(b): State<Arc<Backend>>) -> Response {
    match b.web.get() {
        Some(web) => Json(web.clients()).into_response(),
        None => failed(anyhow::anyhow!(NO_WEB)),
    }
}

async fn server_fetch_client(
    State(b): State<Arc<Backend>>,
    Path(variant): Path<String>,
) -> Response {
    let Some(web) = b.web.get() else {
        return failed(anyhow::anyhow!(NO_WEB));
    };
    match web.fetch(&variant).await {
        Ok(()) => Json(web.clients()).into_response(),
        Err(e) => failed(anyhow::anyhow!(e)),
    }
}

async fn server_supply_client(
    State(b): State<Arc<Backend>>,
    Path((variant, name)): Path<(String, String)>,
    body: axum::body::Body,
) -> Response {
    match b.web.get() {
        Some(web) => web.supply(&variant, &name, body).await,
        None => failed(anyhow::anyhow!(NO_WEB)),
    }
}

/// Whether a device may manage the network from where it is
async fn server_admin(
    State(b): State<Arc<Backend>>,
    Path(id): Path<i64>,
    Json(req): Json<retail_proto::api::AdminRequest>,
) -> Response {
    let s = b.server_status().await;
    let refused = match s.nodes.iter().find(|n| n.id == id) {
        _ if !req.allowed => None,
        None => Some("no such device"),
        Some(_) if s.own == Some(id) => Some("this device hosts the network and manages it anyway"),
        Some(_) => None,
    };
    if let Some(why) = refused {
        return failed(anyhow::anyhow!(why));
    }
    match b.host.set_web_admin(id, req.allowed) {
        Ok(()) => Json(b.server_status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn server_package(
    State(b): State<Arc<Backend>>,
    Path((id, variant)): Path<(i64, String)>,
) -> Response {
    match b.web.get() {
        Some(web) => web.package(id, &variant).await,
        None => failed(anyhow::anyhow!(NO_WEB)),
    }
}

async fn helper_status(State(b): State<Arc<Backend>>) -> Response {
    Json(HelperStatus {
        code: None,
        ..b.helper.status().await
    })
    .into_response()
}

async fn helper_status_with_code(State(b): State<Arc<Backend>>) -> Response {
    Json(b.helper.status().await).into_response()
}

async fn helper_start(
    State(b): State<Arc<Backend>>,
    Json(req): Json<HelperStartRequest>,
) -> Response {
    match b.helper.start(&req).await {
        Ok(()) => Json(b.helper.status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn helper_stop(State(b): State<Arc<Backend>>) -> Response {
    match b.helper.stop().await {
        Ok(()) => Json(b.helper.status().await).into_response(),
        Err(e) => failed(e),
    }
}

/// A one-time link that signs this device's browser in to the web admin page
async fn web_login(State(b): State<Arc<Backend>>) -> Response {
    match b.web.get() {
        Some(web) => Json(serde_json::json!({ "url": web.login_link() })).into_response(),
        None => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the web admin page is off (retaild --web-port)",
        ),
    }
}

/// From the tray app; held in memory only
async fn system_proxy(Json(req): Json<SystemProxy>) -> Response {
    crate::proxy::set_user(&req.proxies);
    Json(()).into_response()
}

async fn server_invite(State(b): State<Arc<Backend>>, Json(req): Json<InviteRequest>) -> Response {
    match b.server_invite(req).await {
        Ok(inv) => Json(inv).into_response(),
        Err(e) => failed(e),
    }
}

async fn server_wireguard(
    State(b): State<Arc<Backend>>,
    Json(req): Json<retail_proto::api::WireguardRequest>,
) -> Response {
    match b.server_wireguard(req).await {
        Ok(r) => Json(r).into_response(),
        Err(e) => failed(e),
    }
}

async fn server_delete_node(
    State(b): State<Arc<Backend>>,
    Path(id): Path<i64>,
    body: axum::body::Bytes,
) -> Response {
    // The body is optional: older callers send none
    let req: retail_proto::api::RemoveRequest = match body.is_empty() {
        true => Default::default(),
        false => match serde_json::from_slice(&body) {
            Ok(r) => r,
            Err(e) => return error(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()),
        },
    };
    match b.host.delete_node(id, req.revoke_invite).await {
        Ok(true) => Json(b.server_status().await).into_response(),
        Ok(false) => error(StatusCode::NOT_FOUND, "no such device"),
        Err(e) => failed(e),
    }
}

/// `limit=N` of a query string (without axum's query feature, which would
/// pull in a URL-encoding crate for one number)
fn query_limit(uri: &axum::http::Uri) -> Option<usize> {
    uri.query()?
        .split('&')
        .find_map(|kv| kv.strip_prefix("limit="))
        .and_then(|v| v.parse().ok())
}

/// The audit log, like the device list in `/server` readable without the
/// token: it holds names and changes, no secrets. `?limit=N` (default 100).
async fn server_audit(State(b): State<Arc<Backend>>, uri: axum::http::Uri) -> Response {
    match b.host.audit(query_limit(&uri).unwrap_or(100)).await {
        Ok(entries) => Json(retail_proto::api::AuditResponse { entries }).into_response(),
        Err(e) => failed(e),
    }
}

async fn server_tags(
    State(b): State<Arc<Backend>>,
    Path(id): Path<i64>,
    Json(req): Json<retail_proto::api::TagsRequest>,
) -> Response {
    match b.host.set_tags(id, &req.tags).await {
        Ok(()) => Json(b.server_status().await).into_response(),
        Err(e) => failed(e),
    }
}

/// Changes a group, or makes one when its id is 0
async fn server_group(
    State(b): State<Arc<Backend>>,
    Json(req): Json<retail_proto::group::Group>,
) -> Response {
    match b.host.set_group(req).await {
        Ok(()) => Json(b.server_status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn server_delete_group(State(b): State<Arc<Backend>>, Path(id): Path<i64>) -> Response {
    match b.host.delete_group(id).await {
        Ok(()) => Json(b.server_status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn server_node_groups(
    State(b): State<Arc<Backend>>,
    Path(id): Path<i64>,
    Json(req): Json<retail_proto::api::GroupsRequest>,
) -> Response {
    match b.host.set_node_groups(id, &req.groups).await {
        Ok(()) => Json(b.server_status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn server_invite_groups(
    State(b): State<Arc<Backend>>,
    Path(id): Path<i64>,
    Json(req): Json<retail_proto::api::GroupsRequest>,
) -> Response {
    match b.host.set_invite_groups(id, &req.groups).await {
        Ok(()) => Json(b.server_status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn server_routes(
    State(b): State<Arc<Backend>>,
    Path(id): Path<i64>,
    Json(req): Json<retail_proto::api::RoutesRequest>,
) -> Response {
    match b.host.set_routes(id, &req.routes).await {
        Ok(()) => Json(b.server_status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn server_renew(
    State(b): State<Arc<Backend>>,
    Path(id): Path<i64>,
    Json(req): Json<retail_proto::api::RenewRequest>,
) -> Response {
    match b.host.renew(id, req.never).await {
        Ok(()) => Json(b.server_status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn server_expiry(
    State(b): State<Arc<Backend>>,
    Json(req): Json<retail_proto::api::ExpiryRequest>,
) -> Response {
    match b
        .host
        .set_expiry(req.key_expiry_days, req.remove_inactive_days)
        .await
    {
        Ok(()) => Json(b.server_status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn server_backup(
    State(b): State<Arc<Backend>>,
    Json(req): Json<retail_proto::api::BackupRequest>,
) -> Response {
    match b.host.backup(&req.passphrase).await {
        Ok(backup) => Json(retail_proto::api::BackupResponse { backup }).into_response(),
        Err(e) => failed(e),
    }
}

async fn server_restore(
    State(b): State<Arc<Backend>>,
    Json(req): Json<retail_proto::api::RestoreRequest>,
) -> Response {
    match b.host.restore(&req.backup, &req.passphrase).await {
        Ok(()) => Json(b.server_status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn server_acl(
    State(b): State<Arc<Backend>>,
    Json(req): Json<retail_proto::api::AclRequest>,
) -> Response {
    match b.host.set_acl(req.acl).await {
        Ok(()) => Json(b.server_status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn server_helper_device(
    State(b): State<Arc<Backend>>,
    Json(req): Json<retail_proto::api::HelperDeviceRequest>,
) -> Response {
    if req.id.is_some() && req.id == b.server_status().await.own {
        return failed(anyhow::anyhow!(
            "the device hosting the server cannot be its helper node"
        ));
    }
    match b.host.set_helper_device(req.id).await {
        Ok(()) => Json(b.server_status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn server_tunnel(
    State(b): State<Arc<Backend>>,
    Json(req): Json<retail_proto::api::TunnelRequest>,
) -> Response {
    match b.host.set_tunnel(req.on).await {
        Ok(()) => Json(b.server_status().await).into_response(),
        Err(e) => failed(e),
    }
}

async fn server_revoke_invite(State(b): State<Arc<Backend>>, Path(id): Path<i64>) -> Response {
    match b.host.revoke_invite(id).await {
        Ok(true) => Json(b.server_status().await).into_response(),
        Ok(false) => error(StatusCode::NOT_FOUND, "no such invite"),
        Err(e) => failed(e),
    }
}

async fn server_remove_invited(
    State(b): State<Arc<Backend>>,
    Path(id): Path<i64>,
    Json(req): Json<retail_proto::api::RemoveInvitedRequest>,
) -> Response {
    match b.server_remove_invited(id, req.keep).await {
        Ok(true) => Json(b.server_status().await).into_response(),
        Ok(false) => error(StatusCode::NOT_FOUND, "no such invite"),
        Err(e) => failed(e),
    }
}

/// Runs in time independent of where the inputs differ
fn same_secret(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::allowed;

    #[test]
    fn terminals_take_more_than_being_the_user() {
        for (terminals, token, user, ok) in [
            (false, false, false, false),
            (false, false, true, true),
            (false, true, false, true),
            (true, false, true, false),
            (true, true, false, true),
        ] {
            assert_eq!(
                allowed(terminals, token, user),
                ok,
                "{terminals} {token} {user}"
            );
        }
    }
}
