//! Connects the web admin page (`retail_web`) to the daemon and keeps its
//! listeners: loopback always, the mesh address while this device hosts the
//! network, is a member of it, and has allowed at least one device.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use retail_proto::api::{InviteRequest, InviteResponse, ServerStartRequest, ServerStatus};
use retail_proto::route::Ipv4Net;
use retail_web::{BoxFut, ClientSource, WebAdmin};

use crate::backend::Backend;

struct Glue {
    backend: Arc<Backend>,
    state_dir: PathBuf,
}

fn text(e: anyhow::Error) -> String {
    format!("{e:#}")
}

impl retail_web::Backend for Glue {
    fn status(&self) -> BoxFut<'_, ServerStatus> {
        Box::pin(self.backend.server_status())
    }
    fn start(&self) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async {
            let req = ServerStartRequest {
                join: true,
                ..Default::default()
            };
            self.backend.server_start(req).await.map_err(text)
        })
    }
    fn stop(&self) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async { self.backend.server_stop().await.map_err(text) })
    }
    fn wireguard(
        &self,
        req: retail_proto::api::WireguardRequest,
    ) -> BoxFut<'_, Result<retail_proto::api::WireguardResponse, String>> {
        Box::pin(async move { self.backend.server_wireguard(req).await.map_err(text) })
    }
    fn set_mesh_cidr(&self, cidr: String) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async move { self.backend.set_mesh_cidr(&cidr).await.map_err(text) })
    }
    fn invite(&self, req: InviteRequest) -> BoxFut<'_, Result<InviteResponse, String>> {
        Box::pin(async move { self.backend.server_invite(req).await.map_err(text) })
    }
    fn named_code(&self, id: i64) -> BoxFut<'_, Result<String, String>> {
        Box::pin(async move { self.backend.host.named_code(id).await.map_err(text) })
    }
    fn revoke(&self, id: i64) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async move {
            self.backend
                .host
                .revoke_invite(id)
                .await
                .map(|_| ())
                .map_err(text)
        })
    }
    fn remove_invited(&self, id: i64, keep: Vec<i64>) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async move {
            match self.backend.server_remove_invited(id, keep).await {
                Ok(true) => Ok(()),
                Ok(false) => Err("no such invite".into()),
                Err(e) => Err(text(e)),
            }
        })
    }
    fn delete_node(&self, id: i64, revoke_invite: bool) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async move {
            self.backend
                .host
                .delete_node(id, revoke_invite)
                .await
                .map(|_| ())
                .map_err(text)
        })
    }
    fn admins(&self) -> Vec<i64> {
        self.backend.host.web_admins()
    }
    fn set_admin(&self, id: i64, allowed: bool) -> Result<(), String> {
        self.backend.host.set_web_admin(id, allowed).map_err(text)
    }
    fn addresses(&self) -> BoxFut<'_, Option<retail_web::Addresses>> {
        Box::pin(self.backend.host.mesh_addresses())
    }
    fn own_ip(&self) -> BoxFut<'_, Option<Ipv4Addr>> {
        Box::pin(self.backend.own_mesh_ip())
    }
    fn own_mesh_cidr(&self) -> BoxFut<'_, Option<Ipv4Net>> {
        Box::pin(self.backend.own_mesh_cidr())
    }
    fn clients(&self) -> Vec<ClientSource> {
        clients(&self.state_dir)
    }
    fn upload_dir(&self, variant: &str) -> Option<PathBuf> {
        if !STANDARD.contains(&variant) {
            return None;
        }
        let dir = retail_web::clients_dir(&self.state_dir).join(variant);
        // Files given now are for this version: none of another stay beside them
        if let Err(e) = crate::releases::renew(&dir, &wanted(variant)) {
            tracing::warn!("{}: {e}", dir.display());
            return None;
        }
        Some(dir)
    }
    fn set_acl(&self, acl: Option<retail_proto::acl::AclPolicy>) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async move { self.backend.host.set_acl(acl).await.map_err(text) })
    }
    fn set_tags(&self, id: i64, tags: Vec<String>) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async move { self.backend.host.set_tags(id, &tags).await.map_err(text) })
    }
    fn set_group(&self, group: retail_proto::group::Group) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async move { self.backend.host.set_group(group).await.map_err(text) })
    }
    fn delete_group(&self, id: i64) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async move { self.backend.host.delete_group(id).await.map_err(text) })
    }
    fn set_node_groups(&self, id: i64, groups: Vec<i64>) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async move {
            let host = &self.backend.host;
            host.set_node_groups(id, &groups).await.map_err(text)
        })
    }
    fn set_invite_groups(&self, id: i64, groups: Vec<i64>) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async move {
            let host = &self.backend.host;
            host.set_invite_groups(id, &groups).await.map_err(text)
        })
    }
    fn set_tunnel(&self, on: bool) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async move { self.backend.host.set_tunnel(on).await.map_err(text) })
    }
    fn set_helper_device(&self, id: Option<i64>) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async move { self.backend.host.set_helper_device(id).await.map_err(text) })
    }
    fn set_routes(&self, id: i64, routes: Vec<Ipv4Net>) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async move {
            self.backend
                .host
                .set_routes(id, &routes)
                .await
                .map_err(text)
        })
    }
    fn renew(&self, id: i64, never: bool) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async move { self.backend.host.renew(id, never).await.map_err(text) })
    }
    fn set_expiry(
        &self,
        key_days: Option<u32>,
        inactive_days: Option<u32>,
    ) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async move {
            self.backend
                .host
                .set_expiry(key_days, inactive_days)
                .await
                .map_err(text)
        })
    }
    fn backup(&self, passphrase: String) -> BoxFut<'_, Result<String, String>> {
        Box::pin(async move { self.backend.host.backup(&passphrase).await.map_err(text) })
    }
    fn restore(&self, backup: String, passphrase: String) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async move {
            self.backend
                .host
                .restore(&backup, &passphrase)
                .await
                .map_err(text)
        })
    }
    fn fetch_client(&self, variant: &str) -> BoxFut<'_, Result<(), String>> {
        let variant = variant.to_string();
        Box::pin(async move {
            if !STANDARD.contains(&variant.as_str()) {
                return Err("no official build of that client".into());
            }
            // The whole set goes to the clients folder, which wins over this
            // device's own programs when those lack a file
            let dir = retail_web::clients_dir(&self.state_dir).join(&variant);
            crate::releases::fetch(&variant, &wanted(&variant), &dir)
                .await
                .map_err(text)
        })
    }
}

fn exe(name: &str, os: &str) -> String {
    if os == "windows" {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

/// The client for one `<os>-<arch>` from the files in `dir`, which count only
/// if `current`: of this server's version. `state_dir` keeps their compressed
/// copies, under a name that is no `<os>-<arch>`.
fn source(id: &str, dir: &Path, current: bool, state_dir: &Path) -> Option<ClientSource> {
    let (os, arch) = id.split_once('-')?;
    let label = match os {
        "windows" => "Windows",
        "linux" => "Linux",
        "macos" => "macOS",
        _ => return None,
    };
    let label = match (os, arch) {
        ("macos", "aarch64") => "macOS (Apple silicon)".to_string(),
        ("macos", "x86_64") => "macOS (Intel)".to_string(),
        (_, "x86_64") => label.to_string(),
        _ => format!("{label} {arch}"),
    };
    let tray = dir.join(exe("retail-tray", os));
    let mut missing = Vec::new();
    if !current || !tray.is_file() {
        missing.push(exe("retail-tray", os));
    }
    let mut files = Vec::new();
    for name in wanted(id).into_iter().skip(1) {
        let path = dir.join(&name);
        if current && path.is_file() {
            files.push((name, path));
        } else if name != exe("retail-app", os) {
            missing.push(name);
        }
        // Without the main app the installer still works, and the daemon it
        // installs adds it (update.rs)
    }
    Some(ClientSource {
        id: id.to_string(),
        label,
        os: os.to_string(),
        tray,
        files,
        missing,
        packed: retail_web::clients_dir(state_dir).join(".packed").join(id),
        fetchable: fetchable(id),
    })
}

/// Whether the official release has a client for `id`
fn fetchable(id: &str) -> bool {
    STANDARD.contains(&id) && crate::releases::base().is_some()
}

/// The client in its folder of the state. Programs of another version
/// are fetched again where they can be; where not, they are the owner's own.
fn kept(id: &str, state_dir: &Path) -> Option<ClientSource> {
    let dir = retail_web::clients_dir(state_dir).join(id);
    let current = !fetchable(id) || crate::releases::is_current(&dir);
    source(id, &dir, current, state_dir)
}

/// The tray first, then what installs next to it
fn wanted(id: &str) -> Vec<String> {
    let os = id.split('-').next().unwrap_or(id);
    let mut w = vec![
        exe("retail-tray", os),
        exe("retaild", os),
        exe("retail", os),
    ];
    // There is none for 32-bit ARM
    if id != "linux-arm" {
        w.push(exe("retail-app", os));
    }
    if os == "windows" {
        w.push("wintun.dll".to_string());
    }
    w
}

/// Always offered, so the page can ask for the files of a missing one
const STANDARD: [&str; 5] = [
    "windows-x86_64",
    "linux-x86_64",
    "linux-aarch64",
    "macos-aarch64",
    "macos-x86_64",
];

/// This device's own programs, then any in `<state>/clients/<os>-<arch>/`
fn clients(state_dir: &Path) -> Vec<ClientSource> {
    let own_id = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    let mut out = Vec::new();
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        && let Some(s) = source(&own_id, &dir, true, state_dir)
    {
        out.push(s);
    }
    if let Ok(entries) = std::fs::read_dir(retail_web::clients_dir(state_dir)) {
        let mut extra: Vec<ClientSource> = entries
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| kept(&e.file_name().to_string_lossy(), state_dir))
            .collect();
        extra.sort_by(|a, b| a.id.cmp(&b.id));
        for s in extra {
            // A complete set in the folder replaces this device's own if that lacks files
            match out.iter().position(|o| o.id == s.id) {
                Some(i) if !out[i].missing.is_empty() && s.missing.is_empty() => out[i] = s,
                Some(_) => {}
                None => out.push(s),
            }
        }
    }
    for id in STANDARD {
        if !out.iter().any(|o| o.id == id)
            && let Some(s) = kept(id, state_dir)
        {
            out.push(s);
        }
    }
    let rank = |id: &str| {
        STANDARD
            .iter()
            .position(|s| *s == id)
            .unwrap_or(STANDARD.len())
    };
    out.sort_by_key(|o| rank(&o.id));
    out
}

/// Starts the loopback listener and the task that opens and closes the mesh
/// one. `port` 0 turns the page off.
pub async fn start(backend: Arc<Backend>, state_dir: PathBuf, port: u16) -> Option<WebAdmin> {
    if port == 0 {
        return None;
    }
    let glue = Arc::new(Glue {
        backend: backend.clone(),
        state_dir,
    });
    let web = WebAdmin::new(glue, port);
    match tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await {
        Ok(l) => {
            let w = web.clone();
            tokio::spawn(async move {
                if let Err(e) = w.serve_local(l).await {
                    tracing::warn!("web admin stopped: {e}");
                }
            });
        }
        Err(e) => {
            tracing::warn!("web admin: not listening on 127.0.0.1:{port}: {e}");
            return None;
        }
    }
    let w = web.clone();
    tokio::spawn(async move {
        let mut serving: Option<(Ipv4Addr, tokio::task::JoinHandle<()>)> = None;
        loop {
            let ip = backend.own_mesh_ip().await;
            let admins = backend.host.web_admins();
            let wanted = ip.filter(|_| !admins.is_empty());
            if serving.as_ref().map(|(ip, _)| *ip) != wanted {
                if let Some((_, task)) = serving.take() {
                    task.abort();
                }
                if let Some(ip) = wanted {
                    match tokio::net::TcpListener::bind(SocketAddr::from((ip, port))).await {
                        Ok(l) => {
                            tracing::info!(
                                "web admin open to allowed devices at http://{ip}:{port}"
                            );
                            let w = w.clone();
                            serving = Some((
                                ip,
                                tokio::spawn(async move {
                                    if let Err(e) = w.serve_mesh(l, ip).await {
                                        tracing::warn!("web admin (network) stopped: {e}");
                                    }
                                }),
                            ));
                        }
                        Err(e) => {
                            tracing::debug!("web admin: not yet listening on {ip}:{port}: {e}")
                        }
                    }
                }
            }
            let at = (serving.as_ref()).map(|(ip, _)| std::net::SocketAddrV4::new(*ip, port));
            backend.host.set_managers(at.map(|at| (at, admins))).await;
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    });
    Some(web)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that updated itself kept handing out the programs it had
    /// fetched for its former version, in every installer it made
    #[test]
    fn programs_of_another_version_are_fetched_again() {
        let id = "windows-x86_64";
        let state = std::env::temp_dir().join(format!("retail-clients-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        let dir = retail_web::clients_dir(&state).join(id);
        std::fs::create_dir_all(&dir).unwrap();
        for f in wanted(id) {
            std::fs::write(dir.join(f), "MZ").unwrap();
        }
        let missing = || {
            let all = clients(&state);
            let c = all.iter().find(|c| c.id == id).unwrap();
            assert!(c.fetchable);
            !c.missing.is_empty()
        };
        // As versions up to 1.3.0 left them: nothing says which version
        assert!(missing(), "programs of an unknown version");
        std::fs::write(dir.join(".version"), "1.1.6").unwrap();
        assert!(missing(), "programs of an older version");
        std::fs::write(dir.join(".version"), env!("CARGO_PKG_VERSION")).unwrap();
        assert!(!missing(), "programs of this version");
        let _ = std::fs::remove_dir_all(state);
    }
}
