//! Joining again: after a server came back from a backup, and back to the
//! network left when joining another one fails.
//!
//! No tunnel ever starts here (see [`device`]), so joining always ends in an
//! error; what counts is which registration the device is left with.

use super::*;
use retail_control::{Config, DATA_FILE, Server, Tls};
use retail_proto::group::MINE;
use retail_proto::invite::{Invite, encode_pin};
use std::path::Path;

const PASSPHRASE: &str = "correct horse";

fn temp_dir(name: &str) -> PathBuf {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let dir = std::env::temp_dir().join(format!("retail-rejoin-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// No system takes this name for a network device
fn device(dir: &Path) -> Arc<Backend> {
    let b = Backend::new(Options {
        state_dir: dir.to_path_buf(),
        listen_port: 0,
        tun_name: Some("no/such device, its name is too long".into()),
        memory_limit_mb: None,
    });
    Arc::new(b.unwrap())
}

/// One that nothing else takes before it is used, or between a stop and the
/// next start: below those that systems give out by themselves
fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let first = 20_000 + (std::process::id() % 100) as u16 * 100;
    loop {
        let port = first + NEXT.fetch_add(1, Ordering::Relaxed);
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

async fn serve(dir: &Path, port: u16) -> Server {
    Server::start(Config {
        data_dir: dir.to_path_buf(),
        listen: ([127, 0, 0, 1], port).into(),
        extra_listen: Vec::new(),
        stun_listen: "127.0.0.1:0".parse().unwrap(),
        stun_advertise: vec![],
        tls: Tls::SelfSigned,
        reality: None,
    })
    .await
    .unwrap()
}

fn code(addr: String, pin: Option<[u8; 32]>, key: String) -> UpRequest {
    let invite = Invite {
        addrs: vec![addr],
        pin: pin.as_ref().map(encode_pin),
        key,
        reality: None,
        fronts: vec![],
    };
    UpRequest {
        invite: Some(invite.encode()),
        ..Default::default()
    }
}

async fn invite(s: &Server) -> UpRequest {
    let hour = Duration::from_secs(3600);
    let key = s.create_key(false, hour, &[MINE]).await.unwrap();
    code(format!("127.0.0.1:{}", s.port()), s.pin(), key)
}

/// Joined, but for the tunnel
async fn join(b: &Arc<Backend>, req: UpRequest) {
    let e = format!("{:#}", b.up(req).await.unwrap_err());
    assert!(!e.contains("registration rejected"), "{e}");
}

async fn now(b: &Backend) -> Persisted {
    b.persisted.lock().await.clone()
}

async fn host(b: &Arc<Backend>, port: u16, join: bool) {
    let req = ServerStartRequest {
        join,
        port: Some(port),
        ..Default::default()
    };
    let started = b.server_start(req).await;
    if let Err(e) = started {
        let e = format!("{e:#}");
        assert!(join && !e.contains("registration rejected"), "{e}");
        assert!(!e.contains("different server key"), "{e}");
        assert!(b.host.pin().await.is_some(), "it does not run: {e}");
        eprintln!("hosting on {port}, but not connected: {e}");
    }
}

async fn restore(b: &Backend, backup: &str) {
    b.server_stop().await.unwrap();
    b.host.restore(backup, PASSPHRASE).await.unwrap();
}

/// The device is in the network it hosts, with a token that works there
async fn in_own_network(b: &Backend) -> bool {
    let p = now(b).await;
    b.own_node().await.is_some_and(|(.., in_use)| in_use)
        && b.host.accepts(p.token.as_deref().unwrap()).await
}

#[tokio::test]
async fn the_host_joins_a_restored_server_that_does_not_know_it() {
    let dir = temp_dir("unknown");
    let (b, port) = (device(&dir), free_port());
    host(&b, port, false).await;
    let backup = b.host.backup(PASSPHRASE).await.unwrap();
    host(&b, port, true).await;
    assert!(in_own_network(&b).await);

    restore(&b, &backup).await;
    host(&b, port, true).await;
    assert!(in_own_network(&b).await);
    b.server_stop().await.unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn the_host_joins_a_restored_server_that_knows_an_older_token() {
    let dir = temp_dir("older");
    let (b, port) = (device(&dir), free_port());
    host(&b, port, true).await;
    let backup = b.host.backup(PASSPHRASE).await.unwrap();
    let before = now(&b).await;
    let again = b.host.self_invite().await.unwrap();
    join(
        &b,
        UpRequest {
            invite: Some(again),
            ..Default::default()
        },
    )
    .await;
    assert_ne!(now(&b).await.token, before.token);

    restore(&b, &backup).await;
    host(&b, port, true).await;
    assert!(in_own_network(&b).await);
    assert_eq!(now(&b).await.node_id, before.node_id, "the same member");
    b.server_stop().await.unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn the_page_cannot_remove_the_servers_own_device() {
    let dir = temp_dir("own-stays");
    let (b, port) = (device(&dir), free_port());
    host(&b, port, true).await;
    let own = b.own_node().await.unwrap().0;
    assert!(b.server_delete_other(own, true).await.is_err());
    assert!(in_own_network(&b).await);
    b.server_stop().await.unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

/// Device numbers given out after the backup are given out again, to others
#[tokio::test]
async fn who_may_manage_comes_from_the_backup_too() {
    let dir = temp_dir("managers");
    let (b, port) = (device(&dir), free_port());
    host(&b, port, false).await;
    b.host.set_web_admin(3, true).unwrap();
    let backup = b.host.backup(PASSPHRASE).await.unwrap();
    b.host.set_web_admin(9, true).unwrap();
    restore(&b, &backup).await;
    assert_eq!(b.host.web_admins(), [3]);
    let _ = std::fs::remove_dir_all(dir);
}

/// Its own server had the same address, and another certificate
#[tokio::test]
async fn a_device_that_hosted_before_joins_the_server_it_restored() {
    let (dir, old) = (temp_dir("moved-new"), temp_dir("moved-old"));
    let (a, b, port) = (device(&old), device(&dir), free_port());
    host(&a, port, true).await;
    let backup = a.host.backup(PASSPHRASE).await.unwrap();
    a.server_stop().await.unwrap();

    host(&b, port, true).await;
    let own = now(&b).await;
    restore(&b, &backup).await;
    host(&b, port, true).await;
    assert!(in_own_network(&b).await);
    let p = now(&b).await;
    assert_ne!(p.private_key, own.private_key, "a key per network");
    assert_eq!(p.saved.len(), 1, "the replaced network is gone");
    b.server_stop().await.unwrap();
    let _ = (std::fs::remove_dir_all(dir), std::fs::remove_dir_all(old));
}

/// The same while it is in a third network: the replaced one is only saved
#[tokio::test]
async fn a_saved_registration_with_the_replaced_server_is_not_used() {
    let (dir, old, third) = (temp_dir("sv-new"), temp_dir("sv-old"), temp_dir("sv-3"));
    let (a, b, port) = (device(&old), device(&dir), free_port());
    host(&a, port, true).await;
    let backup = a.host.backup(PASSPHRASE).await.unwrap();
    a.server_stop().await.unwrap();

    host(&b, port, true).await;
    let other = serve(&third, 0).await;
    join(&b, invite(&other).await).await;
    // As it is when joining worked
    let own = format!("https://127.0.0.1:{port}");
    if now(&b).await.server.as_ref() == Some(&own) {
        let there = format!("https://127.0.0.1:{}", other.port());
        let _ = b.switch_server(&there).await;
    }
    restore(&b, &backup).await;
    host(&b, port, true).await;
    let p = now(&b).await;
    let mine = p.saved.iter().find(|s| s.server == own).unwrap();
    assert_eq!(mine.server_pin, b.host.pin().await);
    assert!(b.host.accepts(mine.token.as_deref().unwrap()).await);
    b.server_stop().await.unwrap();
    other.stop().await;
    for d in [dir, old, third] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// It was a member of the network it now hosts, and stays that member
#[tokio::test]
async fn a_member_that_restores_the_server_stays_the_same_member() {
    let (dir, old) = (temp_dir("member-new"), temp_dir("member-old"));
    let (a, b) = (device(&old), device(&dir));
    let (port_a, port_b) = (free_port(), free_port());
    host(&a, port_a, false).await;
    let req = InviteRequest {
        groups: vec![MINE],
        ..Default::default()
    };
    let mut code = Invite::decode(&a.server_invite(req).await.unwrap().code).unwrap();
    code.addrs = vec![format!("127.0.0.1:{port_a}")];
    let code = UpRequest {
        invite: Some(code.encode()),
        ..Default::default()
    };
    join(&b, code).await;
    let member = now(&b).await;
    let backup = a.host.backup(PASSPHRASE).await.unwrap();
    a.server_stop().await.unwrap();

    host(&b, port_b, true).await;
    let _ = b
        .switch_server(&format!("https://127.0.0.1:{port_b}"))
        .await;
    restore(&b, &backup).await;
    host(&b, port_b, true).await;
    assert!(in_own_network(&b).await);
    let p = now(&b).await;
    assert_eq!(p.private_key, member.private_key);
    assert_eq!(p.node_id, member.node_id);
    b.server_stop().await.unwrap();
    let _ = (std::fs::remove_dir_all(dir), std::fs::remove_dir_all(old));
}

#[tokio::test]
async fn a_device_that_joined_again_after_the_backup_joins_the_restored_server() {
    let (dir, data) = (temp_dir("again"), temp_dir("again-server"));
    let b = device(&dir);
    let server = serve(&data, 0).await;
    let port = server.port();
    join(&b, invite(&server).await).await;
    let first = now(&b).await;
    let backup = server.snapshot().unwrap();
    join(&b, invite(&server).await).await;
    assert_ne!(now(&b).await.token, first.token);
    server.stop().await;

    std::fs::write(data.join(DATA_FILE), backup).unwrap();
    let server = serve(&data, port).await;
    assert!(!server.accepts(now(&b).await.token.as_deref().unwrap()));
    join(&b, invite(&server).await).await;
    let p = now(&b).await;
    assert!(server.accepts(p.token.as_deref().unwrap()));
    assert_eq!((p.node_id, p.ip), (first.node_id, first.ip));
    assert_eq!(server.nodes().await.unwrap().len(), 1);
    server.stop().await;
    let _ = (std::fs::remove_dir_all(dir), std::fs::remove_dir_all(data));
}

/// In a network whose session cannot start: it has no address
fn connected(dir: &Path) -> Persisted {
    let mut p = Persisted {
        server: Some("https://127.0.0.1:1".into()),
        token: Some("kept-token".into()),
        node_id: Some(5),
        server_pin: Some(encode_pin(&[7; 32])),
        want_running: true,
        ..Default::default()
    };
    p.ensure_private_key();
    p.prefs.exit_node = Some(Key([9; 32]));
    p.save(&dir.join("state.json")).unwrap();
    p
}

async fn is_back_in(b: &Backend, before: &Persisted) {
    let p = now(b).await;
    assert_eq!(p.current(), before.current());
    assert_eq!(p.prefs.exit_node, before.prefs.exit_node);
    assert!(p.want_running);
    // It tried to connect there again
    let e = b.last_error.lock().unwrap().clone();
    assert_eq!(e.as_deref(), Some("no IP assigned"));
}

#[tokio::test]
async fn without_a_key_for_another_server_the_device_goes_back() {
    let dir = temp_dir("no-key");
    let before = connected(&dir);
    let b = device(&dir);
    let req = UpRequest {
        server: "https://127.0.0.1:2".into(),
        ..Default::default()
    };
    let e = b.up(req).await.unwrap_err().to_string();
    assert!(e.contains("not registered"), "{e}");
    is_back_in(&b, &before).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn an_invite_with_another_pin_than_the_saved_one_brings_it_back() {
    let dir = temp_dir("saved-pin");
    let mut before = connected(&dir);
    before.saved.push(Profile {
        server: "https://127.0.0.1:2".into(),
        token: Some("other-token".into()),
        server_pin: Some(encode_pin(&[1; 32])),
        ..Default::default()
    });
    before.save(&dir.join("state.json")).unwrap();
    let b = device(&dir);
    let req = code("127.0.0.1:2".into(), Some([2; 32]), "key".into());
    let e = b.up(req).await.unwrap_err().to_string();
    assert!(e.contains("different server key"), "{e}");
    is_back_in(&b, &before).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_failed_save_brings_the_device_back() {
    let (dir, data) = (temp_dir("save"), temp_dir("save-server"));
    let before = connected(&dir);
    let b = device(&dir);
    let server = serve(&data, 0).await;
    std::fs::create_dir(dir.join("state.json.tmp")).unwrap();
    let e = b.up(invite(&server).await).await.unwrap_err().to_string();
    assert!(e.starts_with("writing"), "{e}");
    is_back_in(&b, &before).await;
    server.stop().await;
    let _ = (std::fs::remove_dir_all(dir), std::fs::remove_dir_all(data));
}

/// Registered, but the tunnel does not start: back to the network that
/// worked, with the new one saved to switch to
#[tokio::test]
async fn a_tunnel_that_does_not_start_brings_the_device_back() {
    let (dir, data) = (temp_dir("tunnel"), temp_dir("tunnel-server"));
    let before = connected(&dir);
    let b = device(&dir);
    let server = serve(&data, 0).await;
    join(&b, invite(&server).await).await;
    is_back_in(&b, &before).await;
    let saved = Persisted::load(&dir.join("state.json")).unwrap();
    assert_eq!(saved.current(), before.current());
    let there = format!("https://127.0.0.1:{}", server.port());
    let new = saved.saved.iter().find(|s| s.server == there).unwrap();
    assert!(server.accepts(new.token.as_deref().unwrap()));
    server.stop().await;
    let _ = (std::fs::remove_dir_all(dir), std::fs::remove_dir_all(data));
}

/// The same server at a new address, which does not answer
#[tokio::test]
async fn a_new_address_that_does_not_work_is_not_kept() {
    let dir = temp_dir("address");
    let before = connected(&dir);
    let b = device(&dir);
    let req = code("127.0.0.1:2".into(), Some([7; 32]), "key".into());
    assert!(b.up(req).await.is_err());
    is_back_in(&b, &before).await;
    let _ = std::fs::remove_dir_all(dir);
}

/// Whoever asked for it (an app, `retail up`) ends while the server has not
/// answered yet
#[tokio::test]
async fn joining_goes_on_when_the_asker_leaves() {
    let dir = temp_dir("asker");
    let before = connected(&dir);
    let b = device(&dir);
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = silent.local_addr().unwrap().to_string();
    let req = code(addr, Some([2; 32]), "key".into());
    let asked = crate::local_api::up(axum::extract::State(b.clone()), axum::Json(req));
    let wait = Duration::from_millis(300);
    assert!(tokio::time::timeout(wait, asked).await.is_err());
    // Now it refuses
    drop(silent);
    is_back_in(&b, &before).await;
    let _ = std::fs::remove_dir_all(dir);
}
