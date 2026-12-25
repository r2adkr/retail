//! Two engines, and between them a connection over loopback in place of the
//! tunnel's. Where the system has `ssh` and `sshd`, the real ones.

use super::*;
use crate::engine::sim::{Side, addr};
use retail_proto::api::{Node, SshDeviceRequest, SshKnown};
use std::process::Stdio;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinHandle;

/// The asking device is 1, the receiving one 2
struct Pair {
    a: Side,
    b: Side,
    asks: Arc<Ssh>,
    takes: Arc<Ssh>,
    dirs: [PathBuf; 2],
    stop: watch::Sender<bool>,
}

type Opening = JoinHandle<Result<SshReady>>;

impl Pair {
    fn new(name: &str) -> Self {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_test_writer()
            .try_init();
        let base = std::env::temp_dir().join(format!("retail-ssh-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dirs = [base.join("a"), base.join("b")];
        dirs.iter()
            .for_each(|d| std::fs::create_dir_all(d).unwrap());
        let pair = Pair {
            a: Side::new(1),
            b: Side::new(2),
            asks: Arc::new(Ssh::new(&dirs[0])),
            takes: Arc::new(Ssh::new(&dirs[1])),
            dirs,
            stop: watch::Sender::new(false),
        };
        pair.takes.state.lock().unwrap().serving = Some(pair.me(2));
        pair.grant(true, true);
        pair
    }

    fn me(&self, n: u8) -> Key {
        [&self.a, &self.b][n as usize - 1].node(n).node_key
    }

    /// What the server says about the two
    fn grant(&self, own: bool, ssh: bool) {
        let say = |mut node: Node| {
            (node.own, node.ssh, node.takes_ssh) = (own, ssh, ssh);
            node.dns_name = format!("{}.retail", node.hostname);
            node
        };
        let (a, b) = (say(self.a.node(1)), say(self.b.node(2)));
        self.a.netmap(a.clone(), std::slice::from_ref(&b));
        self.b.netmap(b, &[a]);
    }

    async fn turn_on(&self) {
        let on = SshAccess {
            on: Some(true),
            ..Default::default()
        };
        self.takes.set_access(&self.me(2), None, on).await.unwrap();
    }

    /// As if the user had compared the codes and let it in before
    fn compared(&self) {
        let key = self.me(1);
        let _ = (self.takes).edit(&self.me(2), |n| n.confirm(key, "n1"));
    }

    fn allow(&self, action: SshAction) {
        if action == SshAction::Allow {
            self.compared();
        }
        let (me, engine) = (self.me(2), &self.b.engine);
        self.takes
            .set_device(&me, None, "n1", Some(engine), action)
            .unwrap();
    }

    /// A connection as `serve` would accept it, from the address of `from`
    async fn connect(&self, from: u8) -> TcpStream {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let out = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
        let (conn, _) = l.accept().await.unwrap();
        let (ssh, engine, me) = (self.takes.clone(), self.b.engine.clone(), self.me(2));
        let stop = self.stop.subscribe();
        let caller = Arc::new(Callers::default())
            .enter(IpAddr::V4(addr(from)))
            .unwrap();
        tokio::spawn(async move {
            let done = ssh.receive(&engine, me, (conn, addr(from)), caller, stop);
            if let Err(e) = done.await {
                tracing::debug!("refused: {e:#}");
            }
        });
        out
    }

    async fn ask(&self) -> (Opening, mpsc::Receiver<SshOpening>) {
        let conn = self.connect(1).await;
        let (ssh, engine, me) = (self.asks.clone(), self.a.engine.clone(), self.me(1));
        let (tell, steps) = mpsc::channel(4);
        let opening = tokio::spawn(async move {
            let peer = engine.find_ssh_peer("n2")?;
            ssh.ask(&engine, &me, &peer, conn, &tell).await
        });
        (opening, steps)
    }

    /// `ask` where nobody is to be asked
    async fn answer(&self) -> Result<SshReady> {
        let (opening, _steps) = self.ask().await;
        opening.await.unwrap()
    }

    fn status(&self) -> SshStatus {
        self.takes.status(&self.me(2))
    }

    async fn until(&self, what: &str, is: impl Fn(&SshStatus) -> bool) {
        for _ in 0..2000 {
            if is(&self.status()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{what}: {:?}", self.status());
    }

    /// The system's `ssh`, as `retail ssh` starts it, through the ticket
    async fn ssh(&self, ready: &SshReady, command: &str) -> tokio::process::Child {
        self.ssh_with(ready, &["-T"], command).await
    }

    async fn ssh_with(
        &self,
        ready: &SshReady,
        more: &[&str],
        command: &str,
    ) -> tokio::process::Child {
        use std::os::unix::fs::PermissionsExt;
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let dir = self.dirs[0].join(&ready.ticket);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("key"), &ready.key).unwrap();
        std::fs::set_permissions(dir.join("key"), std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(dir.join("known"), format!("retail {}\n", ready.host_key)).unwrap();
        let child = tokio::process::Command::new("ssh")
            .current_dir(&dir)
            .args(["-F", "none", "-i", "key", "-p", &port.to_string()])
            .args(["-l", &ready.account])
            .args([
                "-oIdentitiesOnly=yes",
                "-oIdentityAgent=none",
                "-oBatchMode=yes",
            ])
            .args(["-oStrictHostKeyChecking=yes", "-oHostKeyAlias=retail"])
            .args([
                "-oUserKnownHostsFile=known",
                "-oGlobalKnownHostsFile=/dev/null",
            ])
            .args(more)
            .args(["127.0.0.1", command])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (ssh, ticket) = (self.asks.clone(), ready.ticket.clone());
        let stop = self.stop.subscribe();
        tokio::spawn(async move {
            let (local, _) = l.accept().await.unwrap();
            let conn = ssh.take(&ticket).expect("the ticket");
            ssh.carry(local, conn, stop).await;
        });
        child
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        self.stop.send_replace(true);
        let _ = std::fs::remove_dir_all(self.dirs[0].parent().unwrap());
    }
}

fn no_sshd() -> bool {
    let none = Ssh::unavailable().is_some() || !Path::new("/usr/bin/ssh").exists();
    if none {
        eprintln!("skipped: no ssh or sshd here");
    }
    none
}

async fn text(child: tokio::process::Child) -> (bool, String, String) {
    let out = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output())
        .await
        .expect("ssh hangs")
        .unwrap();
    let s = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    (out.status.success(), s(&out.stdout), s(&out.stderr))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn from_the_question_to_the_end() {
    if no_sshd() {
        return;
    }
    let p = Pair::new("whole");
    p.turn_on().await;
    let (opening, mut steps) = p.ask().await;
    let name = "n2".to_string();
    let request = p.status().requests.first().cloned();
    let step = steps.recv().await;
    let request = request.unwrap_or_else(|| p.status().requests[0].clone());
    let code = request.code.clone();
    assert!(code.is_some() && !request.outdated);
    assert_eq!(step, Some(SshOpening::Waiting { name, code }));
    assert!(request.name == "n1" && request.node_key == p.me(1));
    assert!(!request.renamed && !request.guest);
    // Answering for a device that was not the one shown does nothing
    let answer = |allow, node_key| SshAnswer {
        allow,
        always: true,
        node_key,
    };
    let other = p
        .takes
        .answer(&p.me(2), None, request.id, answer(true, p.me(2)));
    assert!(other.is_err() && p.status().requests.len() == 1);
    p.takes
        .answer(&p.me(2), None, request.id, answer(true, p.me(1)))
        .unwrap();
    let ready = opening.await.unwrap().unwrap();
    assert!(p.status().requests.is_empty() && p.status().sessions.len() == 1);

    let (ok, out, err) = text(p.ssh(&ready, "echo $((40 + 2)); echo $SSH_AUTH_SOCK").await).await;
    assert!(ok && out == "42\n\n", "{out:?} {err}");
    p.until("the terminal ends", |s| {
        s.sessions.is_empty() && !p.takes.in_use() && !p.asks.in_use()
    })
    .await;
    assert!(p.status().devices[0].last_used.is_some());
    assert!(p.asks.take(&ready.ticket).is_none(), "used once");
    let key = |d: std::fs::DirEntry| d.path().join("host").exists();
    let left = || std::fs::read_dir(&p.takes.dir).unwrap().flatten();
    assert!(!left().any(key), "its key is gone at once");
    for _ in 0..100 {
        if left().count() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(left().count(), 0, "nothing is left");

    // Not asked about again, and nothing of the last time is good for it
    let again = p.answer().await.unwrap();
    assert!(again.key != ready.key && again.host_key != ready.host_key);
    let old = SshReady {
        key: ready.key.clone(),
        ..again
    };
    let (ok, _, err) = text(p.ssh(&old, "echo in").await).await;
    assert!(!ok && err.contains("Permission denied"), "{err}");
    let again = p.answer().await.unwrap();
    let old = SshReady {
        host_key: ready.host_key,
        ..again
    };
    let (ok, _, err) = text(p.ssh(&old, "echo in").await).await;
    assert!(!ok && err.contains("HOST IDENTIFICATION"), "{err}");
}

fn id(args: &[&str]) -> String {
    let out = std::process::Command::new("id")
        .args(args)
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// As the installed daemon does it: root lets an account in, the one of the
/// user who started the test
async fn as_root(name: &str) -> (Pair, String) {
    let user = std::env::var("SUDO_USER").expect("SUDO_USER");
    assert_eq!(id(&["-u"]), "0", "not root");
    let p = Pair::new(name);
    let on = |account: Option<&str>| SshAccess {
        on: Some(true),
        account: account.map(str::to_string),
        ..Default::default()
    };
    let me = p.me(2);
    for bad in [None, Some("root"), Some("no-such-account")] {
        assert!(p.takes.set_access(&me, Some(0), on(bad)).await.is_err());
    }
    p.takes
        .set_access(&me, Some(0), on(Some(&user)))
        .await
        .unwrap();
    p.compared();
    p.takes
        .set_device(&me, Some(0), "n1", Some(&p.b.engine), SshAction::Allow)
        .unwrap();
    (p, user)
}

/// It gives away none of root's rights
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs root, SUDO_USER and RETAILD, a retaild built like this"]
async fn system_ssh_opens_the_account() {
    let (p, user) = as_root("root").await;
    let ready = p.answer().await.unwrap();
    assert_eq!(ready.account, user);
    let command = format!(
        "id -u; id -ru; id -G; echo $HOME; tty; test -w /etc; echo $?; '{}' service terminal",
        std::env::var("RETAILD").expect("RETAILD")
    );
    let (ok, out, err) = text(p.ssh_with(&ready, &["-tt"], &command).await).await;
    println!("{out}{err}");
    let lines: Vec<&str> = out.lines().map(str::trim).collect();
    let uid = id(&["-u", &user]);
    assert!(ok && lines[..2] == [&uid, &uid], "{out} {err}");
    let sorted = |s: &str| {
        let mut groups: Vec<u32> = s.split(' ').map(|g| g.parse().unwrap()).collect();
        groups.sort_unstable();
        groups
    };
    assert_eq!(sorted(lines[2]), sorted(&id(&["-G", &user])));
    assert!(lines[4].starts_with("/dev/tty") && lines[5] == "1", "{out}");
    // An account may not look closely at a retaild that is root's
    assert!(lines[6].contains("goes through retail"), "{out}");

    // What only a person can judge. Not the folders macOS guards (Desktop,
    // Documents, Downloads): it asks on the screen, and `ls` waits for that.
    let ready = p.answer().await.unwrap();
    let command = "launchctl managername; security show-keychain-info 2>&1; echo keychain: $?";
    let (_, out, err) = text(p.ssh(&ready, command).await).await;
    println!("{out}{err}");
}

/// Root's own processes among them, and what the account started, also when
/// the shell that started it is gone
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs root, SUDO_USER and RETAILD, a retaild built like this"]
async fn system_ssh_ends_what_it_started() {
    let (p, _) = as_root("root-end").await;
    let me = p.me(2);
    let running = || {
        let out = std::process::Command::new("pgrep")
            .args(["-fx", "sleep 98765"])
            .output();
        !out.unwrap().stdout.is_empty()
    };
    for command in ["exec sleep 98765", "exec sleep 98765 &"] {
        let decide = |action| {
            let (on, asks) = (&p.takes, Some(&*p.b.engine));
            on.set_device(&me, Some(0), "n1", asks, action).unwrap();
        };
        decide(SshAction::Allow);
        let ready = p.answer().await.unwrap();
        let mut child = p.ssh(&ready, &format!("echo in; {command}")).await;
        let mut line = [0; 3];
        let out = child.stdout.as_mut().unwrap();
        tokio::io::AsyncReadExt::read_exact(out, &mut line)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(running());
        decide(SshAction::Block);
        p.until("the terminal ends", |s| s.sessions.is_empty())
            .await;
        drop(child);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!running(), "still there: {command}");
    }
    let left = std::fs::read_dir(&p.takes.dir).unwrap().count();
    assert_eq!(left, 0, "no keys are left");
}

/// A command without a terminal goes on by itself when its connection ends,
/// so each way of taking a terminal away has to end it too
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn whatever_takes_it_away_ends_what_runs() {
    if no_sshd() {
        return;
    }
    let p = Pair::new("cut");
    p.turn_on().await;
    type Take = fn(&Pair);
    const NOT_OWN: &str = "it is no longer an own device";
    let ways: [(&str, Take); 6] = [
        ("block", |p| p.allow(SshAction::Block)),
        ("end", |p| p.takes.end_session(p.status().sessions[0].id)),
        ("the groups change", |p| p.grant(true, false)),
        ("the device leaves", |p| p.b.netmap(p.b.node(2), &[])),
        (NOT_OWN, |p| p.grant(false, true)),
        ("off", |p| {
            p.takes.edit(&p.me(2), |n| n.on = false).unwrap();
        }),
    ];
    for (i, (way, take)) in ways.into_iter().enumerate() {
        p.allow(SshAction::Allow);
        p.grant(true, true);
        if way == NOT_OWN {
            // Allowed as an own one
            p.allow(SshAction::Forget);
            let key = p.me(1);
            let own = |n: &mut Net| {
                n.always_own(true);
                n.allow_own(key, "n1");
            };
            p.takes.edit(&p.me(2), own).unwrap();
        }
        let ready = p.answer().await.unwrap();
        let mark = p.dirs[1].join(format!("mark-{i}"));
        let run = format!(
            "trap '' HUP TERM; echo $$ > '{m}'; sleep 61; echo late >> '{m}'",
            m = mark.display()
        );
        let ssh = p.ssh(&ready, &run).await;
        let mut pid = String::new();
        for _ in 0..500 {
            pid = std::fs::read_to_string(&mark).unwrap_or_default();
            if pid.ends_with('\n') {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let pid: i32 = pid
            .trim()
            .parse()
            .unwrap_or_else(|_| panic!("{way}: no command runs"));
        take(&p);
        let (ok, ..) = text(ssh).await;
        assert!(!ok, "{way}");
        p.until(way, |s| s.sessions.is_empty()).await;
        for _ in 0..100 {
            // SAFETY: signal 0 only asks
            if unsafe { libc::kill(pid, 0) } != 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // SAFETY: as above
        assert!(unsafe { libc::kill(pid, 0) } != 0, "{way}: it still runs");
    }
}

/// `ssh host 'program &'`: the shell is gone at once, and the program has
/// nothing that leads back to the server but its session
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_runs_in_the_background_ends_too() {
    if no_sshd() {
        return;
    }
    let p = Pair::new("background");
    p.turn_on().await;
    for i in 0..24 {
        p.allow(SshAction::Allow);
        let ready = p.answer().await.unwrap();
        let mark = p.dirs[1].join(format!("mark-{i}"));
        // The later ones let go of the terminal, which closes by itself then
        let (alone, tty) = (i % 6 == 5, if i % 6 == 4 { "-tt" } else { "-T" });
        let run = format!(
            "{} sh -c 'echo $$ > \"{}\"; exec sleep 68' {} &{}",
            if tty == "-tt" { "trap '' HUP;" } else { "" },
            mark.display(),
            if alone {
                "> /dev/null 2>&1 < /dev/null"
            } else {
                ""
            },
            if tty == "-tt" { " sleep 1" } else { "" },
        );
        let mut ssh = p.ssh_with(&ready, &[tty], &run).await;
        let pid = pid_in(&mark).await;
        match i % 6 {
            0 => p.allow(SshAction::Block),
            1 => p.takes.end_session(p.status().sessions[0].id),
            2 => p.takes.edit(&p.me(2), |n| n.on = false).unwrap(),
            3 => ssh.kill().await.unwrap(),
            4 => p.allow(SshAction::Block),
            _ => {}
        }
        p.until("over", |s| s.sessions.is_empty()).await;
        assert!(gone(pid).await, "{i}: it still runs");
        p.takes.edit(&p.me(2), |n| n.on = true).unwrap();
    }
}

/// sshd writes what a device sends it into what it says, line breaks included
#[tokio::test]
async fn a_device_cannot_name_what_is_ended_with_its_terminal() {
    if no_sshd() {
        return;
    }
    let p = Pair::new("named");
    p.turn_on().await;
    p.allow(SshAction::Allow);
    // Another program, in a session whose first process is gone
    let mark = p.dirs[1].join("mark");
    let run = format!("sleep 72 & echo $! > '{}'", mark.display());
    let mut c = tokio::process::Command::new("/bin/sh");
    c.args(["-c", &run]).stdin(Stdio::null());
    // SAFETY: setsid may be called between fork and exec
    unsafe {
        c.pre_exec(|| match libc::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    let mut sh = c.spawn().unwrap();
    let session = sh.id().unwrap();
    sh.wait().await.unwrap();
    let other = login::processes::one(pid_in(&mark).await as u32).unwrap();
    assert_eq!(other.session, session);
    let line = format!("x\ndebug1: session_by_pid: pid {session}\ny");
    let ready = p.answer().await.unwrap();
    let (ok, ..) = text(p.ssh_with(&ready, &["-s"], &line).await).await;
    assert!(!ok, "there is no such subsystem");
    p.until("over", |s| s.sessions.is_empty()).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let still = login::processes::one(other.pid);
    other.signal(libc::SIGKILL);
    assert_eq!(still, Some(other), "it was ended");
}

/// Has `ssh -D <port>` ask for names the server repeats in its log, line breaks
/// included, for as long as it runs
fn flood(port: u16) {
    use std::io::{Read, Write};
    std::thread::spawn(move || {
        let lines = "debug1: session_by_pid: pid 99998\nStarting session: x\n";
        let name = format!("\n{}", lines.repeat(4));
        while let Ok(mut c) = std::net::TcpStream::connect(("127.0.0.1", port)) {
            let mut answer = [0; 2];
            let _ = c.write_all(&[5, 1, 0]);
            let _ = c.read_exact(&mut answer);
            let ask = [&[5, 1, 0, 3, name.len() as u8], name.as_bytes(), &[0, 80]];
            let _ = c.write_all(&ask.concat());
            let _ = c.read(&mut answer);
        }
    });
}

/// A device can have the server write as much as it likes. Its terminal ends
/// at once all the same, and nothing else has to wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flood_of_words_keeps_no_terminal() {
    if no_sshd() {
        return;
    }
    let p = Pair::new("flood");
    p.turn_on().await;
    let worst = Arc::new(Mutex::new(Duration::ZERO));
    let slowest = worst.clone();
    let ticks = tokio::spawn(async move {
        loop {
            let since = Instant::now();
            tokio::time::sleep(Duration::from_millis(10)).await;
            let mut worst = slowest.lock().unwrap();
            *worst = since.elapsed().max(*worst);
        }
    });
    for how in ["block", "end", "close"] {
        p.allow(SshAction::Allow);
        let ready = p.answer().await.unwrap();
        let mark = p.dirs[1].join(how);
        let run = format!("echo $$ > '{}'; exec sleep 74", mark.display());
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let proxy = format!("-D127.0.0.1:{port}");
        let mut ssh = p.ssh_with(&ready, &["-T", &proxy], &run).await;
        let pid = pid_in(&mark).await;
        (0..4).for_each(|_| flood(port));
        tokio::time::sleep(Duration::from_secs(1)).await;
        let since = Instant::now();
        match how {
            "block" => p.allow(SshAction::Block),
            "end" => p.takes.end_session(p.status().sessions[0].id),
            _ => ssh.kill().await.unwrap(),
        }
        assert!(gone(pid).await, "{how}: it still runs");
        eprintln!("{how}: gone after {:?}", since.elapsed());
        p.until("over", |s| s.sessions.is_empty()).await;
    }
    ticks.abort();
    let worst = *worst.lock().unwrap();
    eprintln!("nothing ran for {worst:?} at most");
    assert!(worst < Duration::from_secs(2), "{worst:?}");
}

/// An installation in a terminal goes on when retaild, and the terminal with
/// it, ends
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installing_through_a_terminal_is_finished() {
    if no_sshd() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let p = Pair::new("install");
    p.turn_on().await;
    p.allow(SshAction::Allow);
    let (daemon, mark) = (p.dirs[1].join("daemon"), p.dirs[1].join("mark"));
    let at = mark.display();
    let text_of = format!("#!/bin/sh\necho $@ > \"{at}\"; sleep 3; echo done >> \"{at}\"\n");
    std::fs::write(&daemon, text_of).unwrap();
    std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o755)).unwrap();
    let ready = p.answer().await.unwrap();
    let run = format!(
        "RETAIL_TEST_DAEMON='{}' '{}' --ignored --nocapture says_what_it_runs_in; sleep 71",
        daemon.display(),
        std::env::current_exe().unwrap().display(),
    );
    let mut ssh = p.ssh(&ready, &run).await;
    let mut said = String::new();
    let mut out = tokio::io::BufReader::new(ssh.stdout.take().unwrap());
    while !said.contains("test result") {
        use tokio::io::AsyncBufReadExt;
        let line = out.read_line(&mut said);
        let n = tokio::time::timeout(Duration::from_secs(60), line).await;
        assert!(n.is_ok_and(|n| n.unwrap() > 0), "{said}");
    }
    assert!(said.contains("through retail: true"), "{said}");
    p.allow(SshAction::Block);
    p.until("over", |s| s.sessions.is_empty()).await;
    let said = || std::fs::read_to_string(&mark).unwrap_or_default();
    assert!(!said().contains("done"));
    for _ in 0..100 {
        if said().contains("done") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(said(), "service later 15\ndone\n");
}

/// From the moment the server runs, whenever that is
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_block_during_the_login_ends_it() {
    if no_sshd() {
        return;
    }
    let p = Pair::new("during");
    p.turn_on().await;
    for i in 0..30u64 {
        p.allow(SshAction::Allow);
        let ready = p.answer().await.unwrap();
        let mark = p.dirs[1].join(format!("mark-{i}"));
        let run = format!("trap '' HUP TERM; echo $$ > '{}'; sleep 69", mark.display());
        let _ssh = p.ssh(&ready, &run).await;
        tokio::time::sleep(Duration::from_millis(20 + i * 4)).await;
        p.allow(SshAction::Block);
        p.until("over", |s| s.sessions.is_empty()).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        if mark.exists() {
            assert!(gone(pid_in(&mark).await).await, "{i}: it still runs");
        }
    }
}

/// The process number a command wrote into `mark`, as its first line
async fn pid_in(mark: &Path) -> i32 {
    for _ in 0..500 {
        let said = std::fs::read_to_string(mark).unwrap_or_default();
        if said.ends_with('\n') {
            return said.lines().last().unwrap().trim().parse().unwrap();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("no command runs: {}", mark.display());
}

async fn gone(pid: i32) -> bool {
    for _ in 0..60 {
        // SAFETY: signal 0 only asks
        if unsafe { libc::kill(pid, 0) } != 0 {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// With many processes to look through, `sshd` is gone before its own are
/// found, unless they are looked up first
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_computer_ends_what_runs_too() {
    if no_sshd() {
        return;
    }
    let p = Pair::new("busy");
    p.turn_on().await;
    let mut others = Vec::new();
    for i in 0..4 {
        p.allow(SshAction::Allow);
        let ready = p.answer().await.unwrap();
        let mark = p.dirs[1].join(format!("mark-{i}"));
        let run = format!("echo $$ > '{}'; exec sleep 62", mark.display());
        let _ssh = p.ssh(&ready, &run).await;
        let pid = pid_in(&mark).await;
        others.extend((0..60).map(|_| {
            let mut c = tokio::process::Command::new("sleep");
            c.arg("63").kill_on_drop(true).spawn().unwrap()
        }));
        p.allow(SshAction::Block);
        p.until("cut off", |s| s.sessions.is_empty()).await;
        assert!(gone(pid).await, "{i}: it still runs");
    }
}

/// What is started when the end is near ends too
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_last_minute_start_ends_too() {
    if no_sshd() {
        return;
    }
    let p = Pair::new("last");
    p.turn_on().await;
    for (i, run) in [
        "trap '' HUP; trap 'sleep 64 & echo $! > MARK; wait' TERM; echo $$ > READY; while :; do sleep 0.1; done",
        "trap '' HUP TERM; echo $$ > READY; while :; do sh -c 'echo $$ >> MARK; exec sleep 0.02'; done",
        // The login itself is over. Its shell says what became of `sleep`,
        // which would end it: nobody reads that any more.
        "sh -c 'trap \"\" HUP; trap \"sleep 64 & echo \\$! > MARK; exit\" TERM; echo $$ > READY; while :; do sleep 0.1; done' 2>/dev/null &",
    ]
    .into_iter()
    .enumerate()
    {
        p.allow(SshAction::Allow);
        let ready = p.answer().await.unwrap();
        let (mark, begun) = (p.dirs[1].join(format!("m{i}")), p.dirs[1].join(format!("r{i}")));
        let run = run
            .replace("MARK", &format!("\"{}\"", mark.display()))
            .replace("READY", &format!("\"{}\"", begun.display()));
        let _ssh = p.ssh(&ready, &run).await;
        let first = pid_in(&begun).await;
        p.allow(SshAction::Block);
        p.until("cut off", |s| s.sessions.is_empty()).await;
        assert!(gone(first).await, "{i}: it still runs");
        // On a slow computer it is ended before it has started anything
        let before = std::fs::read(&mark).unwrap_or_default();
        if !before.is_empty() {
            assert!(gone(pid_in(&mark).await).await, "{i}: the other still runs");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let after = std::fs::read(&mark).unwrap_or_default();
        assert_eq!(after, before, "{i}: goes on");
    }
}

/// The asking side is just gone, or this side stops waiting for the end
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_connection_ends_what_runs() {
    if no_sshd() {
        return;
    }
    let p = Pair::new("lost");
    p.turn_on().await;
    p.allow(SshAction::Allow);
    let run =
        |mark: &Path, how: &str| format!("{how} echo $$ > '{}'; exec sleep 65", mark.display());
    let ready = p.answer().await.unwrap();
    let mark = p.dirs[1].join("mark-1");
    let mut ssh = p.ssh(&ready, &run(&mark, "")).await;
    let pid = pid_in(&mark).await;
    // Seen by then, as it is after a moment
    tokio::time::sleep(Duration::from_millis(300)).await;
    ssh.kill().await.unwrap();
    p.until("over", |s| s.sessions.is_empty()).await;
    assert!(gone(pid).await, "it still runs");

    // What was made to outlive its terminal does
    let ready = p.answer().await.unwrap();
    let mark = p.dirs[1].join("mark-2");
    let mut ssh = p.ssh(&ready, &run(&mark, "trap '' HUP;")).await;
    let pid = pid_in(&mark).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    ssh.kill().await.unwrap();
    p.until("over", |s| s.sessions.is_empty()).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    // SAFETY: a process of this test, asked about and then ended
    let there = |pid| unsafe { libc::kill(pid, 0) == 0 && libc::kill(pid, libc::SIGKILL) == 0 };
    assert!(there(pid), "nohup would not work");

    // Nor is that too early for one that has just been started
    for i in 3..9 {
        let ready = p.answer().await.unwrap();
        let mark = p.dirs[1].join(format!("mark-{i}"));
        let run = format!(
            "nohup sh -c 'echo $$ > \"{}\"; exec sleep 65' > /dev/null 2>&1 < /dev/null &",
            mark.display()
        );
        assert!(text(p.ssh(&ready, &run).await).await.0);
        let pid = pid_in(&mark).await;
        p.until("over", |s| s.sessions.is_empty()).await;
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(there(pid), "{i}: nohup does not work");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_that_is_dropped_leaves_nothing() {
    if no_sshd() {
        return;
    }
    let p = Pair::new("dropped");
    p.turn_on().await;
    let me = p.me(2);
    let account = p.takes.state.lock().unwrap().store.net(&me).account;
    let one = wire::OneKey::new().unwrap();
    let l = login::Login::new(&p.takes.dir, "x", &account.unwrap(), &one.public).unwrap();
    let host_key = wire::public_line(&l.host);
    let ready = SshReady {
        name: "n2".into(),
        account: std::env::var("USER").unwrap(),
        host_key,
        key: one.private(),
        ticket: "ticket".into(),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let to = listener.local_addr().unwrap();
    let conn = TcpStream::connect(to).await.unwrap();
    let until = Instant::now() + LOGIN_WITHIN;
    (p.asks.tickets.lock().unwrap()).insert("ticket".into(), Ticket { conn, until });
    let (theirs, _) = listener.accept().await.unwrap();
    let mut running = l.start(&theirs.into_std().unwrap()).unwrap();
    let mark = p.dirs[1].join("mark");
    let run = format!("trap '' HUP TERM; echo $$ > '{}'; sleep 66", mark.display());
    let _ssh = p.ssh(&ready, &run).await;
    let pid = tokio::select! {
        pid = pid_in(&mark) => pid,
        _ = running.ended() => panic!("ended"),
    };
    drop(running);
    assert!(gone(pid).await, "it still runs");
    assert_eq!(std::fs::read_dir(&p.takes.dir).unwrap().count(), 0);
}

/// "Forget" is about the next time
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forgetting_a_device_leaves_its_terminal() {
    if no_sshd() {
        return;
    }
    let p = Pair::new("forget");
    p.turn_on().await;
    p.allow(SshAction::Allow);
    let ready = p.answer().await.unwrap();
    let ssh = p.ssh(&ready, "sleep 1; echo done").await;
    p.allow(SshAction::Forget);
    let (ok, out, err) = text(ssh).await;
    assert!(ok && out == "done\n", "{out} {err}");
    let (opening, mut steps) = p.ask().await;
    assert!(matches!(
        steps.recv().await,
        Some(SshOpening::Waiting { .. })
    ));
    opening.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_without_a_question() {
    let p = Pair::new("refuse");
    let refused = |r: Result<SshReady>| {
        let e = r.map(|_| ()).expect_err("refused").to_string();
        assert_eq!(e, "n2: NotAllowed");
        assert!(p.status().requests.is_empty() && p.status().sessions.is_empty());
    };
    refused(p.answer().await); // Off
    p.takes
        .edit(&p.me(2), |n| {
            n.turn_on(store::Account {
                name: "me".into(),
                uid: 1,
                sid: None,
            });
            n.always_own(true);
        })
        .unwrap();
    p.b.netmap(p.b.node(2), &[p.a.node(1)]);
    refused(p.answer().await); // Its groups do not let it, own or not
    p.grant(true, true);
    p.allow_unchecked(true);
    refused(p.answer().await); // Blocked, though every own device is allowed
}

impl Pair {
    /// As the user did before, whatever account runs the test
    fn allow_unchecked(&self, blocked: bool) {
        let key = self.me(1);
        let _ = self.takes.edit(&self.me(2), |n| match blocked {
            true => n.block(key, "n1"),
            false => n.allow(key, "n1"),
        });
    }
}

impl Ssh {
    fn edit(&self, me: &Key, change: impl Fn(&mut Net)) -> Result<()> {
        self.change(me, self.begin(false), change)
    }
}

fn blocked(d: &SshDevice) -> bool {
    d.state == SshKnown::Blocked
}

/// The last thing the user chose holds, whatever is still being saved
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn taking_away_waits_for_nothing_and_is_not_undone() {
    let p = Arc::new(Pair::new("order"));
    let (me, key) = (p.me(2), p.me(1));
    let account = login::account(&None, None).unwrap();
    let on = |n: &mut Net| n.turn_on(account.clone());
    let off = || SshAccess {
        on: Some(false),
        ..Default::default()
    };
    // "On" tries the server first, and "off" comes meanwhile
    let began = p.takes.begin(false);
    p.takes.set_access(&me, None, off()).await.unwrap();
    let e = p.takes.change(&me, began, on).unwrap_err().to_string();
    assert!(e.contains("in the meantime"), "{e}");
    assert!(!p.status().on && !Ssh::new(&p.dirs[1]).status(&me).on);
    p.takes.edit(&me, on).unwrap();

    // A block while something else is written, and an "allow" behind it
    let saving = p.takes.changing.lock().unwrap();
    let began = p.takes.begin(false);
    let (q, r) = (p.clone(), p.clone());
    let allow = std::thread::spawn(move || q.takes.change(&me, began, |n| n.allow(key, "n1")));
    let block = std::thread::spawn(move || r.allow(SshAction::Block));
    let since = Instant::now();
    while !p.status().devices.iter().any(blocked) {
        assert!(since.elapsed() < Duration::from_secs(2), "the block waits");
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(saving);
    assert!(allow.join().unwrap().is_err());
    block.join().unwrap();
    for ssh in [&*p.takes, &Ssh::new(&p.dirs[1])] {
        let devices = ssh.status(&me).devices;
        assert!(devices.len() == 1 && blocked(&devices[0]));
    }
}

/// Joining or leaving a network can take a while, with terminals still open
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_off_does_not_wait_for_the_network() {
    let p = Pair::new("busy-net");
    let me = p.me(2);
    p.allow_unchecked(false);
    let b = crate::backend::Backend::over(
        p.dirs[1].clone(),
        p.b.engine.clone(),
        [2; 32],
        p.takes.clone(),
    );
    let b = b.await;
    assert!(b.status().await.ssh.is_some_and(|s| s.devices.len() == 1));
    let _joining = b.joining().await;
    let device = SshDeviceRequest {
        device: p.me(1).to_base64(),
        action: SshAction::Block,
    };
    let done = tokio::time::timeout(Duration::from_secs(2), b.ssh_device(None, device));
    done.await.expect("it waits").unwrap();
    assert!(blocked(&p.takes.status(&me).devices[0]));
    assert!(blocked(&b.status().await.ssh.unwrap().devices[0]), "shown");

    // Another one is being joined: what is decided is about the one shown
    for serving in [None, Some(wire::random())] {
        p.takes.state.lock().unwrap().serving = serving;
        p.takes.edit(&me, |n| n.on = true).unwrap();
        assert!(b.status().await.ssh.unwrap().on, "shown");
        let off = SshAccess {
            on: Some(false),
            ..Default::default()
        };
        let done = tokio::time::timeout(Duration::from_secs(2), b.ssh_access(None, off));
        done.await.expect("it waits").unwrap();
        assert!(!p.takes.status(&me).on && !b.status().await.ssh.unwrap().on);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_ended_is_told_for_a_moment() {
    if no_sshd() {
        return;
    }
    let p = Pair::new("recent");
    p.turn_on().await;
    p.allow(SshAction::Allow);
    let mut open = Vec::new();
    for _ in 0..2 {
        let ready = p.answer().await.unwrap();
        open.push(p.ssh(&ready, "sleep 69").await);
    }
    p.until("open", |s| s.sessions.len() == 2).await;
    assert!(p.status().recent.is_empty());
    let ids: Vec<u64> = p.status().sessions.iter().map(|t| t.id).collect();
    p.takes.end_session(ids[0]);
    p.until("closed", |s| s.recent.len() == 1).await;
    assert_eq!(p.status().sessions[0].id, ids[1], "just that one");
    p.takes.end_session(ids[1]);
    p.until("closed", |s| s.sessions.is_empty() && s.recent.len() == 2)
        .await;
    let left = p.status();
    assert!(left.devices[0].state == SshKnown::Allowed && left.devices[0].last_used.is_some());
}

/// Ended by the next start, also when it is off by then
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_killed_daemon_left_ends_though_it_is_off() {
    let p = Pair::new("left");
    let dir = p.takes.dir.join("left");
    std::fs::create_dir_all(&dir).unwrap();
    let mut child = tokio::process::Command::new("sleep")
        .arg("70")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let was = login::processes::one(child.id().unwrap()).unwrap();
    // One written before the computer was started again names others by now
    let old = p.takes.dir.join("old");
    std::fs::create_dir_all(&old).unwrap();
    let mut other = tokio::process::Command::new("sleep")
        .arg("70")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let is = login::processes::one(other.id().unwrap()).unwrap();
    for (dir, boot, p) in [
        (&dir, login::processes::boot(), was),
        (&old, "another".into(), is),
    ] {
        assert!(!boot.is_empty());
        std::fs::write(dir.join("pids"), login::noted(&boot, &[p])).unwrap();
    }
    let (_stop, stopped) = watch::channel(false);
    tokio::spawn(p.takes.clone().serve(p.b.engine.clone(), p.me(2), stopped));
    let ended = tokio::time::timeout(Duration::from_secs(5), child.wait());
    ended.await.expect("it runs on").unwrap();
    assert!(!p.status().on);
    for _ in 0..100 {
        if !old.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!old.exists() && other.try_wait().unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_no_is_quiet_for_a_while_and_a_hang_up_takes_the_question_back() {
    let p = Pair::new("quiet");
    p.takes
        .edit(&p.me(2), |n| {
            n.turn_on(store::Account {
                name: "me".into(),
                uid: 1,
                sid: None,
            })
        })
        .unwrap();
    let (opening, mut steps) = p.ask().await;
    steps.recv().await.unwrap();
    p.until("asked", |s| s.requests.len() == 1).await;
    drop(steps); // `retail ssh` was stopped
    assert!(opening.await.unwrap().is_err());
    p.until("taken back", |s| s.requests.is_empty()).await;

    // A second request of a device takes the place of the first
    let (first, _s1) = p.ask().await;
    p.until("asked", |s| s.requests.len() == 1).await;
    let id = p.status().requests[0].id;
    let (second, _s2) = p.ask().await;
    p.until("the newer", |s| s.requests.iter().any(|r| r.id != id))
        .await;
    assert!(first.await.unwrap().is_err() && p.status().requests.len() == 1);

    // Also when it has asked anew since the question was shown
    let r = p.status().requests[0].clone();
    let answer = |allow| SshAnswer {
        allow,
        always: false,
        node_key: r.node_key,
    };
    assert!(p.takes.answer(&p.me(2), None, id, answer(true)).is_err());
    p.takes.answer(&p.me(2), None, id, answer(false)).unwrap();
    assert!(second.await.unwrap().is_err());
    assert!(p.status().devices.is_empty(), "a no is not a block");
    let (third, _s3) = p.ask().await;
    assert!(third.await.unwrap().is_err(), "not asked again at once");
}

/// "Allow" is for the terminal asked for, "Always allow" for the device
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allowed_once_is_asked_about_again() {
    if no_sshd() {
        return;
    }
    let p = Pair::new("once");
    p.turn_on().await;
    let me = p.me(2);
    let once = |r: &SshRequest| {
        let answer = SshAnswer {
            allow: true,
            always: false,
            node_key: r.node_key,
        };
        p.takes.answer(&me, None, r.id, answer)
    };
    let (opening, _s) = p.ask().await;
    p.until("asked", |s| s.requests.len() == 1).await;
    let first = p.status().requests[0].clone();
    once(&first).unwrap();
    let ready = opening.await.unwrap().unwrap();
    let mut child = p.ssh(&ready, "echo in; exec sleep 60").await;
    // It is listed as open before the login is through
    let said = child.stdout.as_mut().unwrap().read_u8();
    let said = tokio::time::timeout(Duration::from_secs(60), said).await;
    assert_eq!(said.expect("ssh hangs").unwrap(), b'i');
    assert_eq!(p.status().sessions.len(), 1);
    // Kept is only that its code was compared
    let s = p.status();
    assert!(first.code.is_some() && s.requests.is_empty() && s.devices.len() == 1);
    assert!(s.devices[0].state == SshKnown::Ask && s.devices[0].confirmed);

    // While it is open, the next one is a question again
    let (next, _s2) = p.ask().await;
    p.until("asked again", |s| s.requests.len() == 1).await;
    let again = p.status().requests[0].clone();
    assert!(again.code.is_none() && !again.outdated, "known by now");
    assert!(once(&first).is_err(), "the answer was for the first");
    // What another decision changes does not close it
    p.takes.changed();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(p.status().sessions.len(), 1);

    // Let in, but turned off before it is in
    let since = p.status().requests[0].clone();
    {
        let mut s = p.takes.state.lock().unwrap();
        s.requests[0].once = true;
        drop(s);
        p.takes.begin(true);
    }
    assert_eq!(p.status().requests, [since], "it is a question again");

    // A block ends both
    p.allow(SshAction::Block);
    assert!(next.await.unwrap().is_err());
    p.until("cut off", |s| s.sessions.is_empty()).await;
    let (ok, out, _) = text(child).await;
    assert!(!ok && out == "n\n", "{out:?}");
}

/// Whose a device is, the server says, and that opens nothing: the user is
/// asked, once for each
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_own_device_is_asked_about_once() {
    let p = Pair::new("own");
    let mine = login::account(&None, None).unwrap();
    p.takes
        .edit(&p.me(2), |n| {
            n.turn_on(mine.clone());
            n.always_own(true);
        })
        .unwrap();
    let (opening, _steps) = p.ask().await;
    p.until("asked", |s| s.requests.len() == 1).await;
    assert!(p.status().sessions.is_empty());
    let r = p.status().requests[0].clone();
    let yes = SshAnswer {
        allow: true,
        always: false,
        node_key: r.node_key,
    };
    p.takes.answer(&p.me(2), None, r.id, yes).unwrap();
    opening.await.unwrap().unwrap();
    assert_eq!(p.status().devices[0].state, SshKnown::Own);
    // `answer` asks nobody
    p.answer().await.unwrap();
    // Given to another device by the server, the name is worth nothing
    let known = p.takes.state.lock().unwrap().store.net(&p.me(2));
    let mut other = p.b.engine.ssh_peer(&p.me(1), addr(1)).unwrap();
    assert_eq!(known.verdict(&other), Verdict::Open);
    other.key = wire::random();
    assert_eq!(known.verdict(&other), Verdict::Ask);
}

/// What 1.6 sent, and what a server's device could send to get around it
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_code_a_new_device_is_not_let_in() {
    let p = Pair::new("no-code");
    let mine = login::account(&None, None).unwrap();
    p.takes.edit(&p.me(2), |n| n.turn_on(mine.clone())).unwrap();
    // Named before it has ever asked: the key is only what the server says
    let engine = Some(&*p.b.engine);
    let allow = || (p.takes).set_device(&p.me(2), None, "n1", engine, SshAction::Allow);
    assert!(allow().unwrap_err().to_string().contains("compared first"));

    let secret = p.a.engine.secret_with(&p.me(2), wire::LABEL).unwrap();
    let seal = Seal {
        secret: &secret,
        from: p.me(1),
        to: p.me(2),
        nonce: None,
    };
    let ask = Ask {
        nonce: wire::random(),
        key: wire::random(),
        commit: None,
    };
    let mut conn = p.connect(1).await;
    wire::say(&mut conn, &seal, &ask).await.unwrap();
    p.until("asked", |s| s.requests.len() == 1).await;
    let r = p.status().requests[0].clone();
    assert!(r.outdated && r.code.is_none());
    for always in [false, true] {
        let yes = SshAnswer {
            allow: true,
            always,
            node_key: r.node_key,
        };
        assert!(p.takes.answer(&p.me(2), None, r.id, yes).is_err());
    }
    assert!(allow().is_err() && p.status().devices.is_empty());
    // One that was let in before goes on without an update
    p.compared();
    assert!(!p.status().requests[0].outdated);
    allow().unwrap();
    p.until("in", |s| s.requests.is_empty()).await;
}

/// Two that wait at once could be taken for each other
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_two_waiting_devices_show_the_same_code() {
    let p = Pair::new("same");
    let mine = login::account(&None, None).unwrap();
    p.takes.edit(&p.me(2), |n| n.turn_on(mine.clone())).unwrap();
    let (_opening, _steps) = p.ask().await;
    p.until("asked", |s| s.requests.len() == 1).await;
    let peer = p.b.engine.ssh_peer(&p.me(1), addr(1)).unwrap();
    let first = p.status().requests[0].code.clone();
    assert!(first.is_some());
    // The one that waits is another device from here on
    p.takes.state.lock().unwrap().requests[0].peer.key = wire::random();
    let look = |code: &Option<String>| {
        let mut asked = None;
        let answer = (p.takes).look(&p.b.engine, p.me(2), &peer, code, &mut asked);
        (answer, asked.is_some())
    };
    assert!(matches!(look(&first), (Some(Err(Reply::Busy)), false)));
    assert_eq!(p.status().requests.len(), 1, "the first one still waits");
    let other = Some("another".to_string());
    assert!(matches!(look(&other), (None, true)));
    // Those without a code are told apart by having none
    p.takes.state.lock().unwrap().requests[0].code = None;
    assert!(matches!(look(&None), (None, true)));
}

/// Who asks is held to the part it chose first, and may not try many
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_code_cannot_be_picked() {
    let p = Pair::new("pick");
    let mine = login::account(&None, None).unwrap();
    p.takes.edit(&p.me(2), |n| n.turn_on(mine.clone())).unwrap();
    let (from, to) = (p.me(1), p.me(2));
    let secret = p.a.engine.secret_with(&to, wire::LABEL).unwrap();
    let seal = |from, to, nonce| Seal {
        secret: &secret,
        from,
        to,
        nonce,
    };
    let part = wire::random();
    let begin = async || {
        let ask = Ask {
            nonce: wire::random(),
            key: wire::random(),
            commit: Some(wire::commit(&from, &to, &part)),
        };
        let mut conn = p.connect(1).await;
        wire::say(&mut conn, &seal(from, to, None), &ask)
            .await
            .unwrap();
        let line = wire::read_line(&mut conn).await.unwrap();
        let reply = seal(to, from, Some(ask.nonce)).open::<Reply>(&line);
        (conn, ask, reply.unwrap())
    };
    let (mut conn, ask, reply) = begin().await;
    assert!(matches!(reply, Reply::Compare { .. }));
    let other = wire::Reveal {
        part: wire::random(),
    };
    let mine = seal(from, to, Some(ask.nonce));
    wire::say(&mut conn, &mine, &other).await.unwrap();
    assert!(wire::read_line(&mut conn).await.is_err(), "hung up");
    assert!(p.status().requests.is_empty(), "the user is not bothered");
    // Given up as soon as the code is known, they still count
    for _ in 1..CODES {
        assert!(matches!(begin().await.2, Reply::Compare { .. }));
    }
    assert_eq!(begin().await.2, Reply::Busy);
}

/// The account terminals open in is the only one that may let anyone in
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_account_can_only_take_away() {
    let p = Pair::new("account");
    let account = store::Account {
        name: "nobody".into(),
        uid: 4_000_000_000,
        sid: None,
    };
    p.takes
        .edit(&p.me(2), |n| n.turn_on(account.clone()))
        .unwrap();
    let (_opening, _steps) = p.ask().await;
    p.until("asked", |s| s.requests.len() == 1).await;
    let r = p.status().requests[0].clone();
    let me = p.me(2);
    let answer = |allow| SshAnswer {
        allow,
        always: false,
        node_key: r.node_key,
    };
    let always = SshAnswer {
        always: true,
        ..answer(true)
    };
    assert!(p.takes.answer(&me, Some(501), r.id, always).is_err());
    assert!(p.takes.answer(&me, Some(501), r.id, answer(true)).is_err());
    let own = SshAccess {
        always_own: Some(true),
        ..Default::default()
    };
    assert!(p.takes.set_access(&me, Some(501), own).await.is_err());
    let engine = Some(&*p.b.engine);
    let set = |action| p.takes.set_device(&me, Some(501), "n1", engine, action);
    assert!(set(SshAction::Allow).is_err());
    assert!(p.status().devices.is_empty() && !p.status().always_own);
    p.takes.answer(&me, Some(501), r.id, answer(false)).unwrap();
    set(SshAction::Block).unwrap();
    assert!(blocked(&p.status().devices[0]));
    // Forgetting a block gives something back
    assert!(set(SshAction::Forget).is_err());
    let off = SshAccess {
        on: Some(false),
        ..Default::default()
    };
    p.takes.set_access(&me, None, off).await.unwrap();
    assert!(!p.status().on);
    assert!(set(SshAction::Forget).is_err(), "off, but it stays blocked");
    assert!(blocked(&p.status().devices[0]));
    p.allow_unchecked(false);
    set(SshAction::Forget).unwrap();
    assert!(p.status().devices.is_empty());

    // Never turned on, there is no account to ask. By its address, too.
    let p = Pair::new("no-account");
    let set = |device: &str, action| {
        let engine = Some(&*p.b.engine);
        p.takes
            .set_device(&p.me(2), Some(501), device, engine, action)
    };
    set("n1", SshAction::Block).unwrap();
    assert!(set("n3", SshAction::Forget).is_err());
    set(&addr(1).to_string(), SshAction::Forget).unwrap();
    assert!(p.status().devices.is_empty());
}

/// Names come from the server, and it may give one to two devices or move it
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_that_moves_lets_nobody_in() {
    let p = Pair::new("moves");
    let me = p.me(2);
    p.takes
        .edit(&me, |n| {
            n.turn_on(login::account(&None, None).unwrap());
        })
        .unwrap();
    let (_opening, _steps) = p.ask().await;
    p.until("asked", |s| s.requests.len() == 1).await;

    // By name it is the one that asks, though the server has moved the name
    let other = Side::keyed(3, 9);
    let named = |mut node: Node, name: &str| {
        (node.own, node.ssh, node.takes_ssh) = (true, true, true);
        node.dns_name = name.into();
        node
    };
    let (theirs, real) = (other.node(3).node_key, p.me(1));
    let two = [
        named(p.a.node(1), "old.retail"),
        named(other.node(3), "n1.retail"),
    ];
    p.b.netmap(p.b.node(2), &two);
    p.allow(SshAction::Allow);
    assert!(p.status().devices.iter().all(|d| d.node_key == real));
    assert_eq!(p.status().devices.len(), 1);

    // One key is one device, whatever another is called
    let two = [
        named(p.a.node(1), "n1.retail"),
        named(other.node(3), &format!("{}.retail", real.to_base64())),
    ];
    for _ in 0..20 {
        p.b.netmap(p.b.node(2), &[]);
        p.b.netmap(p.b.node(2), &two);
        let found = p.b.engine.find_ssh_peer(&real.to_base64()).unwrap();
        assert_eq!(found.key, real);
    }
    let two = [
        named(p.a.node(1), "n1.retail"),
        named(other.node(3), "N1.retail"),
    ];
    p.b.netmap(p.b.node(2), &two);
    let e = p.b.engine.find_ssh_peer("n1").unwrap_err().to_string();
    assert!(e.contains("2 devices are named n1"), "{e}");

    // Taken back by a name that is another's by now
    p.b.netmap(p.b.node(2), &[named(other.node(3), "n1.retail")]);
    p.allow(SshAction::Block);
    let engine = Some(&*p.b.engine);
    let by_key = || (p.takes).set_device(&me, None, &theirs.to_base64(), engine, SshAction::Allow);
    let e = by_key().unwrap_err().to_string();
    assert!(e.contains("compared first"), "{e}");
    p.takes.edit(&me, |n| n.confirm(theirs, "n1")).unwrap();
    let allowed = p
        .takes
        .set_device(&me, None, "n1", engine, SshAction::Allow);
    let e = allowed.unwrap_err().to_string();
    assert!(e.contains("before") && !e.contains("forget"), "{e}");
    // Nor by its address, or by its former name once it has another
    let allow = |device: &str| (p.takes).set_device(&me, None, device, engine, SshAction::Allow);
    assert!(allow("n1.retail").is_err());
    assert!(allow(&addr(3).to_string()).is_err());
    assert!(p.status().devices.iter().all(blocked));
    // Its key is nobody else's
    by_key().unwrap();
    let after = p.status().devices;
    assert!(after.iter().any(|d| d.node_key == real && blocked(d)));
    assert!(after.iter().any(|d| d.node_key == theirs && !blocked(d)));

    // The same when it has been here under its new name, and is then blocked by
    // the former one
    p.takes
        .edit(&me, |n| {
            n.devices.clear();
            n.allow(real, "n1");
            let peer = p.b.engine.find_ssh_peer("n1").unwrap();
            let moved = SshPeer {
                key: real,
                name: "old".into(),
                ..peer
            };
            n.used(&moved, 1);
        })
        .unwrap();
    p.allow(SshAction::Block);
    assert_eq!(p.status().devices.iter().filter(|d| blocked(d)).count(), 2);
    let e = allow("n1").unwrap_err().to_string();
    assert!(e.contains("another device was named n1 before"), "{e}");
    assert!(p.status().devices.iter().all(blocked));

    // A block takes in everyone the name can mean
    let gone = wire::random();
    p.takes
        .edit(&me, |n| {
            n.devices.clear();
            n.allow(gone, "n1");
            n.allow(theirs, "N1");
        })
        .unwrap();
    p.allow(SshAction::Block);
    let after = p.status();
    assert!(after.devices.len() == 2 && after.devices.iter().all(blocked));
    p.allow(SshAction::Forget);
    assert!(p.status().devices.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disk_that_takes_nothing_lets_nobody_in() {
    let p = Pair::new("disk");
    let me = p.me(2);
    let account = login::account(&None, None).unwrap();
    p.takes.edit(&me, |n| n.turn_on(account.clone())).unwrap();
    p.compared();
    // In the way of the file it is written to
    let tmp = p.dirs[1].join("ssh.json.tmp");
    std::fs::create_dir(&tmp).unwrap();
    let engine = Some(&*p.b.engine);
    let allowed = p
        .takes
        .set_device(&me, None, "n1", engine, SshAction::Allow);
    let e = allowed.unwrap_err().to_string();
    assert!(!e.contains("compared"), "{e}");
    assert_eq!(p.status().devices[0].state, SshKnown::Ask);
    let on = |on| SshAccess {
        on: Some(on),
        ..Default::default()
    };
    // Taking away holds, and not only until the next start
    assert!(p.takes.set_access(&me, None, on(false)).await.is_err());
    assert!(!p.status().on && !Ssh::new(&p.dirs[1]).status(&me).on);

    // Tried again, it is not "done" while it is not saved
    let block = || {
        p.takes
            .set_device(&me, None, "n1", engine, SshAction::Block)
    };
    let e = block().unwrap_err().to_string();
    assert!(e.contains("off after a restart"), "{e}");
    assert!(block().is_err() && blocked(&p.status().devices[0]));
    std::fs::remove_dir(&tmp).unwrap();
    block().unwrap();
    assert!(blocked(&Ssh::new(&p.dirs[1]).status(&me).devices[0]));
}

/// Who was here last is only a note: a disk that is full, or hangs, costs
/// neither what is allowed nor the way to end a terminal
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_note_that_cannot_be_written_changes_nothing() {
    if no_sshd() {
        return;
    }
    let p = Arc::new(Pair::new("note"));
    let me = p.me(2);
    p.turn_on().await;
    p.allow(SshAction::Allow);
    let tmp = p.dirs[1].join("ssh.json.tmp");
    std::fs::create_dir(&tmp).unwrap();
    for _ in 0..3 {
        let ready = p.answer().await.unwrap();
        let (ok, ..) = text(p.ssh(&ready, "true").await).await;
        assert!(ok);
        p.until("over", |s| s.sessions.is_empty()).await;
    }
    // Written on another thread
    tokio::time::sleep(Duration::from_millis(300)).await;
    let after = Ssh::new(&p.dirs[1]).status(&me);
    assert!(after.on && after.devices[0].state == SshKnown::Allowed);
    std::fs::remove_dir(&tmp).unwrap();

    let ready = p.answer().await.unwrap();
    let mark = p.dirs[1].join("mark");
    let q = p.clone();
    let (held, holds) = std::sync::mpsc::channel();
    let (free, freed) = std::sync::mpsc::channel::<()>();
    let hangs = std::thread::spawn(move || {
        let _saving = q.takes.changing.lock().unwrap();
        held.send(()).unwrap();
        let _ = freed.recv();
    });
    holds.recv().unwrap();
    let run = format!("echo $$ > '{}'; exec sleep 70", mark.display());
    let _ssh = p.ssh(&ready, &run).await;
    let pid = pid_in(&mark).await;
    p.takes.end_session(p.status().sessions[0].id);
    assert!(gone(pid).await, "it still runs");
    drop(free);
    hangs.join().unwrap();
}

/// Named because it can do less, say
#[test]
fn another_account_is_not_silently_ones_own() {
    let mine = login::account(&None, None);
    let Ok(mine) = mine else {
        return; // Root
    };
    let named = |name| login::account(&Some(mine.uid), Some(name));
    assert_eq!(named(&mine.name).unwrap().uid, mine.uid);
    let e = named("nobody").map(|a| a.name).unwrap_err().to_string();
    assert!(e.contains("only root"), "{e}");
}

/// The tunnel proves an address only: a program on the sending device, or a
/// server that gives the address to another device, has no key
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_address_alone_opens_nothing() {
    let p = Pair::new("address");
    p.takes
        .edit(&p.me(2), |n| {
            n.turn_on(store::Account {
                name: "me".into(),
                uid: 1,
                sid: None,
            });
            n.always_own(true);
        })
        .unwrap();
    let hears_nothing = async |line: Vec<u8>, from: u8| {
        let mut conn = p.connect(from).await;
        conn.write_all(&line).await.unwrap();
        let mut said = Vec::new();
        let _ = conn.read_to_end(&mut said).await;
        assert!(said.is_empty(), "{}", String::from_utf8_lossy(&said));
        assert!(p.status().requests.is_empty() && p.status().sessions.is_empty());
    };
    hears_nothing(b"SSH-2.0-OpenSSH_10.0\r\n".to_vec(), 1).await;
    let ask = Ask {
        nonce: wire::random(),
        key: wire::random(),
        commit: None,
    };
    let secret = p.a.engine.secret_with(&p.me(2), wire::LABEL).unwrap();
    let seal = |secret, from| Seal {
        secret,
        from,
        to: p.me(2),
        nonce: None,
    };
    let guessed = [0; 32];
    hears_nothing(seal(&guessed, p.me(1)).line(&ask).unwrap(), 1).await;
    // The right device at the wrong address, and one nobody knows
    hears_nothing(seal(&secret, p.me(1)).line(&ask).unwrap(), 3).await;
    hears_nothing(seal(&secret, wire::random()).line(&ask).unwrap(), 1).await;

    // While the question is up, the server gives its address to another key
    p.takes.edit(&p.me(2), |n| n.always_own(false)).unwrap();
    let (opening, _steps) = p.ask().await;
    p.until("asked", |s| s.requests.len() == 1).await;
    let other = Side::keyed(1, 9);
    let mut taken = other.node(1);
    (taken.own, taken.ssh) = (true, true);
    p.b.netmap(p.b.node(2), &[taken]);
    assert!(opening.await.unwrap().is_err());
    p.until("gone", |s| s.requests.is_empty()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_stays_with_its_device() {
    let p = Pair::new("name");
    let me = p.me(1);
    let peer = p.a.engine.find_ssh_peer("n2").unwrap();
    let remember = |n: &mut Net| n.note_opened(peer.key, &["n2".into()], "n2");
    p.asks.edit(&me, remember).unwrap();

    // Not in capitals, nor as what the other device calls itself, which is
    // what the apps show
    let other = Side::keyed(2, 9);
    let (typed, chosen) = ("n2".to_string(), other.node(2).node_key.to_base64());
    for (device, host, name) in [
        (&typed, "x", "n2"),
        (&typed, "x", "N2"),
        (&typed, "x", "n2 "),
        (&typed, "n2", "x"),
        (&chosen, "x", "n2"),
        (&chosen, "N2", "x"),
    ] {
        let mut node = other.node(2);
        (node.hostname, node.takes_ssh) = (host.into(), true);
        node.dns_name = format!("{name}.retail");
        p.a.netmap(p.a.node(1), &[node]);
        let (tell, _steps) = mpsc::channel(4);
        let req = SshOpen {
            device: device.clone(),
            new_device: false,
        };
        let opened = p.asks.open(&p.a.engine, &me, req, &tell).await;
        let e = opened.map(|_| ()).unwrap_err();
        let why = e.downcast_ref::<Refused>().map(|r| r.why);
        assert_eq!(why, Some(SshRefusal::OtherDevice), "{host} {name}: {e:#}");
        // By the name the user knows
        assert_eq!(e.to_string().to_lowercase(), "n2: otherdevice");
    }
}

/// `retail ssh` itself, from its command line to the other device's shell and
/// back. `RETAIL_CLI` is the program: cargo does not build it for this crate.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_command_line_opens_a_terminal() {
    let cli = std::env::var_os("RETAIL_CLI");
    let Some(cli) = cli.filter(|_| !no_sshd()) else {
        eprintln!("skipped: set RETAIL_CLI");
        return;
    };
    let p = Arc::new(Pair::new("cli"));
    p.turn_on().await;
    let token = p.dirs[0].join("token");
    std::fs::write(&token, "secret").unwrap();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = l.local_addr().unwrap();
    let over = crate::backend::Backend::over(
        p.dirs[0].clone(),
        p.a.engine.clone(),
        [1; 32],
        p.asks.clone(),
    );
    let app = crate::local_api::router(
        Arc::new(over.await),
        Arc::new("secret".into()),
        Arc::new("admin".into()),
        api,
    );
    tokio::spawn(async move { axum::serve(l, app).await });
    // The other device, whose address nothing leads to here
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    *p.asks.near.lock().unwrap() = Some(l.local_addr().unwrap());
    let there = p.clone();
    tokio::spawn(async move {
        while let Ok((conn, _)) = l.accept().await {
            let p = there.clone();
            tokio::spawn(async move {
                let caller = Arc::new(Callers::default()).enter(IpAddr::V4(addr(1)));
                let (from, stop) = ((conn, addr(1)), p.stop.subscribe());
                p.takes
                    .receive(&p.b.engine, p.me(2), from, caller.unwrap(), stop)
                    .await
            });
        }
    });
    let run = |program: &std::ffi::OsStr, args: &[&std::ffi::OsStr], input: &'static str| {
        let mut c = tokio::process::Command::new(program);
        c.args(args)
            .env("RETAIL_API", api.to_string())
            .env("RETAIL_API_TOKEN_FILE", &token)
            .env("TMPDIR", &p.dirs[0])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        async move {
            let mut child = c.spawn().unwrap();
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(input.as_bytes()).await.unwrap();
            drop(stdin);
            text(child).await
        }
    };
    fn words(w: &[&'static str]) -> Vec<&'static std::ffi::OsStr> {
        w.iter().copied().map(std::ffi::OsStr::new).collect()
    }

    // Asked once, and allowed while it waits
    let args = words(&["ssh", "n2", "cat; exit 7"]);
    let first = tokio::spawn(run(&cli, &args, "through and back"));
    p.until("asked", |s| s.requests.len() == 1).await;
    p.allow(SshAction::Allow);
    let (ok, out, err) = first.await.unwrap();
    assert!(!ok && out == "through and back", "{out} {err}");
    assert!(
        err.contains("Waiting for someone to allow this on n2"),
        "{err}"
    );

    // More than fits any buffer on the way, unharmed
    let args = words(&["ssh", "n2", "head -c 30000000 /dev/zero | tr '\\0' x"]);
    let (ok, out, err) = run(&cli, &args, "").await;
    assert!(ok && out.len() == 30_000_000, "{} {err}", out.len());

    // With a terminal, as `script` gives it one
    let mut args = words(&["-q", "/dev/null"]);
    args.push(&cli);
    args.extend(words(&["ssh", "-t", "n2", "tty; echo $TERM; locale"]));
    let (ok, out, err) = run("script".as_ref(), &args, "").await;
    assert!(ok && out.contains("/dev/tty"), "{out} {err}");
    println!("{out}");

    // Cut off, it says so at once
    let mark = p.dirs[0].join("said");
    let said = format!("echo in; touch '{}'; sleep 67", mark.display());
    let args = ["ssh".as_ref(), "n2".as_ref(), said.as_ref()];
    let cut = tokio::spawn(run(&cli, &args, ""));
    p.until("open", |s| s.sessions.len() == 1).await;
    p.until("said", |_| mark.exists()).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    let since = Instant::now();
    p.takes.end_session(p.status().sessions[0].id);
    let (ok, out, err) = cut.await.unwrap();
    assert!(!ok && out == "in\n", "{out} {err}");
    assert!(
        since.elapsed() < Duration::from_secs(5),
        "{:?}",
        since.elapsed()
    );

    // Told to stop, it takes `ssh` and the files along
    let mut c = tokio::process::Command::new(&cli);
    c.args(["ssh", "n2", "sleep 68"])
        .env("RETAIL_API", api.to_string())
        .env("RETAIL_API_TOKEN_FILE", &token)
        .env("TMPDIR", &p.dirs[0])
        .stdin(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = c.spawn().unwrap();
    p.until("open", |s| s.sessions.len() == 1).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    // SAFETY: a process of this test
    unsafe { libc::kill(child.id().unwrap() as i32, libc::SIGTERM) };
    assert_eq!(child.wait().await.unwrap().code(), Some(128 + 15));
    p.until("closed", |s| s.sessions.is_empty()).await;

    // Unless it was not to hear of it: with `nohup`, say
    let mut c = tokio::process::Command::new("/bin/sh");
    c.args(["-c", "trap '' HUP; exec \"$0\" \"$@\""])
        .arg(&cli)
        .args(["ssh", "n2", "echo in; sleep 1; echo done"])
        .env("RETAIL_API", api.to_string())
        .env("RETAIL_API_TOKEN_FILE", &token)
        .env("TMPDIR", &p.dirs[0])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = c.spawn().unwrap();
    p.until("open", |s| s.sessions.len() == 1).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    // SAFETY: a process of this test
    unsafe { libc::kill(child.id().unwrap() as i32, libc::SIGHUP) };
    let (ok, out, err) = text(child).await;
    assert!(ok && out == "in\ndone\n", "{out} {err}");

    // Refused in words, and nothing of it is left
    p.allow(SshAction::Block);
    let (ok, _, err) = run(&cli, &words(&["ssh", "n2"]), "").await;
    assert!(!ok && err.contains("n2 did not allow it"), "{err}");
    let (ok, _, err) = run(&cli, &words(&["ssh", "nobody"]), "").await;
    assert!(!ok && !err.is_empty());
    let left: Vec<_> = std::fs::read_dir(&p.dirs[0])
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .filter(|n| n.to_string_lossy().starts_with("retail-ssh"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    p.until("closed", |s| s.sessions.is_empty()).await;
    for _ in 0..60 {
        if !p.asks.in_use() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!p.asks.in_use());
}
