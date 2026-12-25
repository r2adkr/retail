use super::*;
use retail_proto::api::ServerNode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Default)]
struct Fake {
    admins: Mutex<Vec<i64>>,
    started: Mutex<u32>,
    mesh_cidr: Mutex<Option<Ipv4Net>>,
    active_mesh_cidr: Mutex<Option<Ipv4Net>>,
    removed: Mutex<Vec<(i64, Vec<i64>)>>,
    /// Changes to groups, in the order asked for
    grouped: Mutex<Vec<String>>,
    uploads: Option<PathBuf>,
}

impl Fake {
    fn grouped(&self, what: String) {
        self.grouped.lock().unwrap().push(what);
    }
}

impl Backend for Fake {
    fn addresses(&self) -> BoxFut<'_, Option<Addresses>> {
        Box::pin(async {
            let s = self.status().await;
            let of = s.nodes.iter().map(|n| (n.id, n.ip));
            Some((s.mesh_cidr(), of.collect()))
        })
    }
    fn status(&self) -> BoxFut<'_, ServerStatus> {
        Box::pin(async {
            let mesh_cidr = *self.mesh_cidr.lock().unwrap();
            let base = u32::from(mesh_cidr.unwrap_or(retail_proto::mesh::DEFAULT_CIDR).addr());
            let node = |id, ip| ServerNode {
                wireguard: false,
                removal_pending: false,
                groups: vec![retail_proto::group::MINE],
                id,
                hostname: format!("n{id}"),
                os: "linux".into(),
                ip: Ipv4Addr::from(ip),
                online: true,
                exit_node: false,
                last_seen: None,
                dns_name: format!("n{id}.retail.internal"),
                tags: Vec::new(),
                advertised_routes: Vec::new(),
                approved_routes: Vec::new(),
                expires_at: None,
                expired: false,
                invite_id: None,
            };
            ServerStatus {
                running: *self.started.lock().unwrap() != 0,
                mesh_cidr,
                nodes: vec![node(1, base + 1), node(2, base + 2)],
                own: Some(1),
                ..Default::default()
            }
        })
    }
    fn start(&self) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async {
            *self.started.lock().unwrap() += 1;
            Ok(())
        })
    }
    fn stop(&self) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn set_mesh_cidr(&self, cidr: String) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async move {
            *self.mesh_cidr.lock().unwrap() = Some(cidr.parse()?);
            Ok(())
        })
    }
    fn invite(&self, req: InviteRequest) -> BoxFut<'_, Result<InviteResponse, String>> {
        self.grouped(format!("new invite {:?}", req.groups));
        Box::pin(async {
            Ok(InviteResponse {
                code: "retail1.x".into(),
                expires_at: 0,
            })
        })
    }
    fn named_code(&self, _: i64) -> BoxFut<'_, Result<String, String>> {
        Box::pin(async { Ok("retail1.x".into()) })
    }
    fn revoke(&self, _: i64) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn remove_invited(&self, id: i64, keep: Vec<i64>) -> BoxFut<'_, Result<(), String>> {
        self.removed.lock().unwrap().push((id, keep));
        Box::pin(async { Ok(()) })
    }
    fn delete_node(&self, _: i64, _: bool) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn set_routes(
        &self,
        _: i64,
        _: Vec<retail_proto::route::Ipv4Net>,
    ) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn renew(&self, _: i64, _: bool) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn set_expiry(&self, _: Option<u32>, _: Option<u32>) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn backup(&self, _: String) -> BoxFut<'_, Result<String, String>> {
        Box::pin(async { Ok("{}".into()) })
    }
    fn restore(&self, _: String, _: String) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn admins(&self) -> Vec<i64> {
        self.admins.lock().unwrap().clone()
    }
    fn set_admin(&self, id: i64, allowed: bool) -> Result<(), String> {
        let mut a = self.admins.lock().unwrap();
        a.retain(|x| *x != id);
        if allowed {
            a.push(id);
        }
        Ok(())
    }
    fn own_ip(&self) -> BoxFut<'_, Option<Ipv4Addr>> {
        // In another network now
        Box::pin(async { None })
    }
    fn own_mesh_cidr(&self) -> BoxFut<'_, Option<Ipv4Net>> {
        Box::pin(async {
            Some(
                self.active_mesh_cidr
                    .lock()
                    .unwrap()
                    .unwrap_or(retail_proto::mesh::DEFAULT_CIDR),
            )
        })
    }
    fn clients(&self) -> Vec<ClientSource> {
        Vec::new()
    }
    fn upload_dir(&self, _: &str) -> Option<PathBuf> {
        self.uploads.clone()
    }
    fn set_acl(&self, _: Option<retail_proto::acl::AclPolicy>) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn set_tags(&self, _: i64, _: Vec<String>) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn set_group(&self, g: retail_proto::group::Group) -> BoxFut<'_, Result<(), String>> {
        let reach = (g.reach.all, g.reach.groups, g.reach.nodes);
        self.grouped(format!(
            "{} {} {reach:?} {} {} {}",
            g.id, g.name, g.files, g.exit_node, g.ssh
        ));
        Box::pin(async { Ok(()) })
    }
    fn delete_group(&self, id: i64) -> BoxFut<'_, Result<(), String>> {
        self.grouped(format!("delete {id}"));
        Box::pin(async { Ok(()) })
    }
    fn set_node_groups(&self, id: i64, groups: Vec<i64>) -> BoxFut<'_, Result<(), String>> {
        self.grouped(format!("node {id} {groups:?}"));
        Box::pin(async { Ok(()) })
    }
    fn set_invite_groups(&self, id: i64, groups: Vec<i64>) -> BoxFut<'_, Result<(), String>> {
        self.grouped(format!("invite {id} {groups:?}"));
        Box::pin(async { Ok(()) })
    }
    fn set_tunnel(&self, _: bool) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn wireguard(
        &self,
        req: retail_proto::api::WireguardRequest,
    ) -> BoxFut<'_, Result<retail_proto::api::WireguardResponse, String>> {
        self.grouped(format!("phone {} {:?}", req.name, req.groups));
        Box::pin(async { Err("no phones here".into()) })
    }
    fn set_helper_device(&self, _: Option<i64>) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn fetch_client(&self, _: &str) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async { Err("offline".into()) })
    }
}

async fn request(port: u16, raw: String) -> (u16, String) {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    s.write_all(raw.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let text = String::from_utf8_lossy(&out).to_string();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    (status, text)
}

fn get(port: u16, path: &str, extra: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{extra}Connection: close\r\n\r\n")
}

fn post(port: u16, path: &str, extra: &str) -> String {
    post_json(port, path, extra, "{}")
}

fn post_json(port: u16, path: &str, extra: &str, body: &str) -> String {
    format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{body}",
        body.len()
    )
}

#[tokio::test]
async fn local_access_rules() {
    let fake = Arc::new(Fake::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let web = WebAdmin::new(fake.clone(), port);
    let server = web.clone();
    tokio::spawn(async move { server.serve_local(listener).await });

    let (code, text) = request(port, get(port, "/", "")).await;
    assert_eq!(code, 401, "no session");
    assert!(
        text.contains("x-frame-options: DENY") && text.contains("frame-ancestors 'none'"),
        "{text}"
    );
    assert_eq!(request(port, get(port, "/api/status", "")).await.0, 401);
    assert_eq!(request(port, get(port, "/login?t=guess", "")).await.0, 401);

    let link = web.login_link();
    let path = link.split_once(&format!("{port}")).unwrap().1.to_string();
    let (code, text) = request(port, get(port, &path, "")).await;
    assert_eq!(code, 200, "{text}");
    assert!(
        text.contains("location.replace(\"/\")"),
        "the page moves on to the admin page: {text}"
    );
    let cookie = text
        .lines()
        .find_map(|l| l.strip_prefix("set-cookie: "))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    assert!(cookie.starts_with("retail_web="));
    let key = (text.split_once("setItem(\"key\",\"").unwrap().1)
        .split_once('"')
        .unwrap()
        .0;
    assert_eq!(
        request(port, get(port, &path, "")).await.0,
        401,
        "a login link works once"
    );

    // The same sign-in posted from a local file, as the CLI and tray app do
    let token = web.login_link().rsplit_once("t=").unwrap().1.to_string();
    let form = format!(
        "POST /login HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: null\r\nContent-Type: application/x-www-form-urlencoded\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\nt={token}",
        token.len() + 2
    );
    let (code, text) = request(port, form.clone()).await;
    assert_eq!(code, 200, "{text}");
    assert!(text.contains("set-cookie: retail_web="), "{text}");
    assert_eq!(
        request(port, form).await.0,
        401,
        "a posted sign-in works once too"
    );

    // Another program on this device can come by the cookie, and has no more
    // than the page itself then
    let c = format!("Cookie: {cookie}\r\n");
    assert_eq!(request(port, get(port, "/", &c)).await.0, 200);
    for wrong in [c.clone(), format!("{c}X-Retail-Web: 1\r\n")] {
        for path in ["/api/status", "/download/1/linux-x86_64"] {
            assert_eq!(request(port, get(port, path, &wrong)).await.0, 401);
        }
    }
    let one = format!("{c}X-Retail-Web: 1\r\n");
    assert_eq!(request(port, post(port, "/api/ticket", &one)).await.0, 401);
    let k = format!("{c}X-Retail-Web: {key}\r\n");
    assert_eq!(request(port, get(port, "/api/status", &k)).await.0, 200);
    let key_alone = format!("X-Retail-Web: {key}\r\n");
    let r = request(port, get(port, "/api/status", &key_alone)).await;
    assert_eq!(r.0, 401);

    // A download has the cookie and a ticket, good for one
    let (_, reply) = request(port, post(port, "/api/ticket", &k)).await;
    let ticket: serde_json::Value =
        serde_json::from_str(reply.split_once("\r\n\r\n").unwrap().1).unwrap();
    let ticket = ticket["ticket"].as_str().unwrap();
    let path = format!("/download/1/linux-x86_64?t={ticket}");
    assert_eq!(request(port, get(port, &path, "")).await.0, 401);
    // Let in, though this server has no such client
    assert_eq!(request(port, get(port, &path, &c)).await.0, 404);
    assert_eq!(request(port, get(port, &path, &c)).await.0, 401);

    let foreign = format!(
        "GET /api/status HTTP/1.1\r\nHost: evil.example:{port}\r\n{c}Connection: close\r\n\r\n"
    );
    assert_eq!(request(port, foreign).await.0, 403, "DNS rebinding");
    assert_eq!(
        request(port, post(port, "/api/server/start", &c)).await.0,
        403,
        "change without the page header"
    );
    let cross = format!("{k}Origin: http://evil.example\r\n");
    assert_eq!(
        request(port, post(port, "/api/server/start", &cross))
            .await
            .0,
        403,
        "other origin"
    );
    let ok = format!("{k}Origin: http://127.0.0.1:{port}\r\n");
    let body = r#"{"mesh_cidr":"10.87.0.0/24"}"#;
    for (headers, expected) in [
        ("X-Retail-Web: 1\r\n", 401),
        (c.as_str(), 403),
        (cross.as_str(), 403),
        (ok.as_str(), 200),
    ] {
        assert_eq!(
            request(port, post_json(port, "/api/mesh-cidr", headers, body))
                .await
                .0,
            expected
        );
    }
    let (_, reply) = request(port, get(port, "/api/status", &k)).await;
    let status: serde_json::Value =
        serde_json::from_str(reply.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(status["server"]["running"], false);
    assert_eq!(status["server"]["mesh_cidr"], "10.87.0.0/24");
    assert_eq!(
        request(port, post(port, "/api/server/start", &ok)).await.0,
        200
    );
    assert_eq!(*fake.started.lock().unwrap(), 1);
}

#[tokio::test]
async fn clearing_an_invite_keeps_the_device_it_is_done_from() {
    let fake = Arc::new(Fake::default());
    let ctx = |listener| Ctx {
        web: WebAdmin::new(fake.clone(), 41180),
        listener,
    };
    let own = Ipv4Addr::new(100, 64, 0, 1);
    for (listener, from) in [
        (Listener::Mesh(own), [100, 64, 0, 2]),
        (Listener::Local, [127, 0, 0, 1]),
    ] {
        let peer = SocketAddr::from((from, 5000));
        let req = retail_proto::api::RemoveInvitedRequest { keep: vec![9] };
        let r = remove_invited(State(ctx(listener)), ConnectInfo(peer), Path(7), Json(req)).await;
        assert_eq!(r.status(), StatusCode::OK);
    }
    assert_eq!(
        *fake.removed.lock().unwrap(),
        [(7, vec![9, 2]), (7, vec![9])]
    );
}

#[tokio::test]
async fn the_hosting_device_is_known_while_in_another_network() {
    let ctx = Ctx {
        web: WebAdmin::new(Arc::new(Fake::default()), 41180),
        listener: Listener::Local,
    };
    for (id, expected) in [
        (Some(1), StatusCode::BAD_REQUEST),
        (Some(2), StatusCode::OK),
        (None, StatusCode::OK),
    ] {
        let req = retail_proto::api::HelperDeviceRequest { id };
        let r = set_helper_device(State(ctx.clone()), Json(req)).await;
        assert_eq!(r.status(), expected, "{id:?}");
    }
}

/// Who may not manage the network cannot hold connections open either
#[tokio::test]
async fn only_allowed_devices_keep_a_connection() {
    let fake = Arc::new(Fake::default());
    let cidr: Ipv4Net = "127.0.0.0/24".parse().unwrap();
    *fake.mesh_cidr.lock().unwrap() = Some(cidr);
    *fake.active_mesh_cidr.lock().unwrap() = Some(cidr);
    // Node 1 is 127.0.0.1, which the test connects from
    fake.set_admin(2, true).unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let web = WebAdmin::new(fake.clone(), port);
    let own = Ipv4Addr::new(127, 0, 0, 9);
    let server = tokio::spawn(async move { web.serve_mesh(l, own).await });
    let connect = || tokio::net::TcpStream::connect(("127.0.0.1", port));
    let ends = async |mut s: tokio::net::TcpStream| {
        let mut b = [0; 1];
        let read = tokio::time::timeout(Duration::from_secs(5), s.read(&mut b));
        // Closed, or reset if something it sent was not read
        read.await.is_ok_and(|r| r.is_err() || r.unwrap() == 0)
    };
    assert!(ends(connect().await.unwrap()).await, "silent");
    let mut half = connect().await.unwrap();
    let _ = half.write_all(b"GET / HTTP/1.1\r\n").await;
    assert!(ends(half).await, "half a request");

    fake.set_admin(1, true).unwrap();
    let ask =
        format!("GET /api/status HTTP/1.1\r\nHost: {own}:{port}\r\nConnection: close\r\n\r\n");
    assert_eq!(request(port, ask).await.0, 200);
    server.abort();
}

/// Passes requests on to the page at `port` as if they had been made to
/// `own`: only one address of this computer is there on every system, and
/// the page does not listen to itself
fn addressed_to(own: Ipv4Addr, port: u16) -> std::net::SocketAddrV4 {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let here = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let (mut asked, mut b) = (Vec::new(), [0; 4096]);
            let whole = |asked: &[u8]| {
                let text = String::from_utf8_lossy(asked).to_string();
                let (head, body) = text.split_once("\r\n\r\n")?;
                let n = head.split("Content-Length: ").nth(1)?.lines().next()?;
                (body.len() == n.parse::<usize>().ok()?).then_some(text)
            };
            let text = loop {
                let n = s.read(&mut b).unwrap();
                asked.extend_from_slice(&b[..n]);
                if let Some(t) = whole(&asked) {
                    break t;
                }
            };
            let host = format!("Host: 127.0.0.1:{here}\r\n");
            assert!(text.contains(&host));
            let text = text.replace(&host, &format!("Host: {own}:{port}\r\n"));
            let mut page = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            let _ = page.write_all(text.as_bytes());
            let _ = std::io::copy(&mut page, &mut s);
        }
    });
    std::net::SocketAddrV4::new(Ipv4Addr::LOCALHOST, here)
}

/// retail's app manages a network through this page's requests
#[tokio::test]
async fn the_app_of_an_allowed_device_can_do_what_the_page_can() {
    use retail_client::manage::At;
    let fake = Arc::new(Fake::default());
    let cidr: Ipv4Net = "127.0.0.0/24".parse().unwrap();
    *fake.mesh_cidr.lock().unwrap() = Some(cidr);
    *fake.active_mesh_cidr.lock().unwrap() = Some(cidr);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let web = WebAdmin::new(fake.clone(), port);
    let own = Ipv4Addr::new(127, 0, 0, 9);
    let server = tokio::spawn(async move { web.serve_mesh(l, own).await });
    let at = At::There(addressed_to(own, port));
    let asks = move || {
        let soon = Duration::from_secs(5);
        assert_eq!(at.status().unwrap().nodes.len(), 2);
        assert!(at.clients().unwrap().is_empty());
        for (path, body) in [
            ("/server/nodes/2/tags", r#"{"tags":["a"]}"#),
            ("/server/nodes/2/groups", r#"{"groups":[2]}"#),
            ("/server/nodes/2/routes", r#"{"routes":["10.1.0.0/16"]}"#),
            ("/server/nodes/2/renew", r#"{"never":true}"#),
            ("/server/nodes/2/admin", r#"{"allowed":false}"#),
            ("/server/nodes/2/delete", r#"{"revoke_invite":true}"#),
            ("/server/nodes/2/delete", "{}"),
            ("/server/groups", r#"{"id":0,"name":"Games"}"#),
            ("/server/groups/10/delete", "{}"),
            ("/server/invites/5/groups", r#"{"groups":[2]}"#),
            ("/server/invites/5/remove", r#"{"keep":[1]}"#),
            ("/server/invites/5/revoke", "{}"),
            ("/server/acl", r#"{"acl":{"rules":[]}}"#),
            ("/server/expiry", r#"{"key_expiry_days":30}"#),
            ("/server/helper-device", r#"{"id":2}"#),
            ("/server/tunnel", r#"{"on":true}"#),
            ("/server/mesh-cidr", r#"{"mesh_cidr":"127.0.0.0/24"}"#),
        ] {
            let body: serde_json::Value = serde_json::from_str(body).unwrap();
            let done = at.change(path, &body, soon);
            assert!(done.is_ok(), "{path}: {done:?}");
        }
        // Whoever got into it is not to let in more, nor to put programs into
        // the installers of others
        let more = serde_json::json!({"allowed": true});
        let more = at.change("/server/nodes/2/admin", &more, soon);
        assert!(more.unwrap_err().contains("own device"));
        let program = std::env::temp_dir().join("retail-tray");
        std::fs::write(&program, b"\x7fELF").unwrap();
        let given = at.supply("linux-x86_64", &program);
        assert!(given.unwrap_err().contains("own device"));
        let invite = serde_json::json!({"reusable": false, "groups": [2]});
        let made: InviteResponse = at.post("/server/invite", &invite, soon).unwrap();
        assert_eq!(made.code, "retail1.x");
        let none = serde_json::json!({});
        let code: InviteResponse = at.post("/server/invites/5/code", &none, soon).unwrap();
        assert_eq!(code.code, "retail1.x");
        // Refused by what the page is for, not for want of the request
        let phone = serde_json::json!({"name": "phone", "groups": [2]});
        let phone = at.post::<serde_json::Value>("/server/wireguard", &phone, soon);
        assert_eq!(phone.unwrap_err(), "no phones here");
        assert_eq!(at.fetch("linux-x86_64").unwrap_err(), "offline");
    };
    fake.set_admin(1, true).unwrap();
    tokio::task::spawn_blocking(asks).await.unwrap();
    fake.set_admin(1, false).unwrap();
    let refused = tokio::task::spawn_blocking(move || at.status()).await;
    let refused = refused.unwrap().unwrap_err();
    let words = "This device may no longer manage that network.";
    assert_eq!(refused, retail_client::i18n::tr(words));
    server.abort();
}

#[tokio::test]
async fn mesh_access_follows_the_allow_list() {
    let fake = Arc::new(Fake::default());
    let web = WebAdmin::new(fake.clone(), 41180);
    let own = Ipv4Addr::new(100, 64, 0, 1);
    let ctx = Ctx {
        web,
        listener: Listener::Mesh(own),
    };
    let peer = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 2));
    assert!(!mesh_allowed(&ctx, peer, own).await, "empty allow list");
    fake.set_admin(2, true).unwrap();
    assert!(mesh_allowed(&ctx, peer, own).await);
    assert!(
        !mesh_allowed(&ctx, IpAddr::V4(own), own).await,
        "this device's own address"
    );
    fake.set_admin(1, true).unwrap();
    assert!(
        !mesh_allowed(&ctx, IpAddr::V4(own), own).await,
        "even if listed"
    );
    assert!(
        !mesh_allowed(&ctx, IpAddr::V4(Ipv4Addr::new(100, 64, 0, 9)), own).await,
        "unknown node"
    );
    assert!(
        !mesh_allowed(&ctx, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5)), own).await,
        "outside the mesh"
    );
    fake.set_admin(2, false).unwrap();
    assert!(!mesh_allowed(&ctx, peer, own).await, "allowance removed");

    fake.set_mesh_cidr("10.87.0.0/24".into()).await.unwrap();
    *fake.active_mesh_cidr.lock().unwrap() = Some("10.87.0.0/24".parse().unwrap());
    fake.set_admin(2, true).unwrap();
    let own = Ipv4Addr::new(10, 87, 0, 1);
    let peer = IpAddr::V4(Ipv4Addr::new(10, 87, 0, 2));
    let ctx = Ctx {
        web: ctx.web,
        listener: Listener::Mesh(own),
    };
    assert!(mesh_allowed(&ctx, peer, own).await, "custom mesh");
    assert!(!mesh_allowed(&ctx, IpAddr::V4(own), own).await);
    fake.set_mesh_cidr("10.87.0.0/25".into()).await.unwrap();
    assert!(
        !mesh_allowed(&ctx, peer, own).await,
        "configured range changed while the tunnel still uses the old overlapping range"
    );
}

#[tokio::test]
async fn groups_change_as_the_page_asks() {
    let fake = Arc::new(Fake::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let web = WebAdmin::new(fake.clone(), port);
    (web.sessions.lock().unwrap()).insert("s".into(), (Instant::now(), "k".into()));
    tokio::spawn(async move { web.serve_local(listener).await });
    for (path, body) in [
        (
            "/api/groups",
            r#"{"id":0,"name":"Games","reach":{"all":false,"groups":[2],"nodes":[7]},"files":true,"exit_node":false,"ssh":true}"#,
        ),
        ("/api/groups/10/delete", "{}"),
        ("/api/nodes/7/groups", r#"{"groups":[]}"#),
        ("/api/invites/9/groups", r#"{"groups":[1,10]}"#),
        ("/api/invites", r#"{"reusable":false,"groups":[2]}"#),
    ] {
        let headers = "Cookie: retail_web=s\r\nX-Retail-Web: k\r\n";
        let (code, text) = request(port, post_json(port, path, headers, body)).await;
        assert_eq!(code, 200, "{path}: {text}");
    }
    assert_eq!(
        *fake.grouped.lock().unwrap(),
        [
            "0 Games (false, [2], [7]) true false true",
            "delete 10",
            "node 7 []",
            "invite 9 [1, 10]",
            "new invite [2]",
        ]
    );
}

#[test]
fn the_page_has_its_texts_in_every_language() {
    let mut table: HashMap<String, Vec<String>> = HashMap::new();
    for line in PAGE.lines().filter(|l| l.starts_with('"')) {
        let row = format!("{{{}}}", line.trim_end_matches(','));
        table.extend(serde_json::from_str::<HashMap<_, _>>(&row).expect(line));
    }
    let holes = |s: &str| {
        let mut h: Vec<_> = (s.split('{').skip(1))
            .filter_map(|p| Some(p.split_once('}')?.0.to_string()))
            .collect();
        h.sort();
        h
    };
    for (en, others) in &table {
        assert_eq!(others.len(), 4, "{en}");
        for o in others {
            assert_eq!(holes(o), holes(en), "{o}");
        }
    }
    // In the page's own elements, and where its script asks for one by name
    let marked = PAGE.split("data-t").skip(1).filter_map(|p| {
        let text = p.split_once('>')?.1.split_once('<')?.0;
        (!p.starts_with(']')).then(|| text.to_string())
    });
    let asked = (PAGE.match_indices("t(\""))
        .filter(|(i, _)| !PAGE[..*i].ends_with(char::is_alphanumeric))
        .map(|(i, _)| {
            let literal = serde_json::Deserializer::from_str(&PAGE[i + 2..]);
            literal.into_iter::<String>().next().unwrap().unwrap()
        });
    for text in marked.chain(asked) {
        assert!(table.contains_key(&text), "{text}");
    }
}

#[test]
fn uploads_must_be_programs_for_that_system() {
    assert!(executable_for("windows", b"MZ\x90\x00"));
    assert!(executable_for("linux", b"\x7fELF"));
    assert!(executable_for("macos", &[0xcf, 0xfa, 0xed, 0xfe]));
    assert!(executable_for("macos", &[0xca, 0xfe, 0xba, 0xbe]));
    assert!(!executable_for("macos", b"\x7fELF"));
    assert!(!executable_for("windows", b"#!/b"));
}

/// Nothing is left of one that is too large, sent in pieces as it comes
#[tokio::test]
async fn an_upload_ends_at_the_limit() {
    let dir = std::env::temp_dir().join(format!("retail-upload-{}", std::process::id()));
    let b = Fake {
        uploads: Some(dir.clone()),
        ..Default::default()
    };
    let send = async |size: usize| {
        let mut program = vec![0; size];
        program[..4].copy_from_slice(b"\x7fELF");
        let pieces = program.chunks(64 << 10).map(<[u8]>::to_vec);
        let pieces: Vec<_> = pieces.map(Ok::<_, std::io::Error>).collect();
        let body = axum::body::Body::from_stream(futures_util::stream::iter(pieces));
        store(&b, "linux-x86_64", "retail", body).await.status()
    };
    assert_eq!(send(MAX_UPLOAD + 1).await, StatusCode::BAD_REQUEST);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    assert_eq!(send(MAX_UPLOAD).await, StatusCode::OK);
    assert!(dir.join("retail").exists());
    let _ = std::fs::remove_dir_all(dir);
}
