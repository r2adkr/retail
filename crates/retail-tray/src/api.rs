//! Talks to retaild's local API from a background thread, so the UI thread
//! never blocks on the network.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use retail_proto::api::{
    InviteRequest, InviteResponse, PrefsRequest, ServerSelect, ServerStartRequest, ServerStatus,
    SshAccess, StatusResponse, UpRequest,
};

use retail_client::local::{Failure, call, try_call};
use retail_client::server;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Popup,
    Settings,
}

pub enum Command {
    /// With an auth key or an invite code this (re-)registers
    Up {
        server: String,
        auth_key: Option<String>,
        hostname: Option<String>,
        invite: Option<String>,
        origin: Origin,
    },
    Down,
    Logout,
    /// Connect to a saved server instead of the current one
    Switch(String),
    /// Remove a saved server
    Forget(String),
    /// Look for a newer release now
    CheckUpdate,
    InstallUpdate,
    Refresh,
    Prefs {
        req: PrefsRequest,
        origin: Origin,
    },
    /// Wake a device that is off (hostname)
    Wake(String),
    /// Hosting a network on this device
    Server(ServerCommand),
}

pub enum ServerCommand {
    Refresh,
    Start,
    Stop,
    /// A new invite, or a new code for a named one
    CreateInvite(InviteRequest),
    /// The current code of a named invite: shown, or copied when `copy`
    Code {
        id: i64,
        copy: bool,
    },
    Revoke(i64),
    /// The installer of a named invite for `variant`, saved to `dir`
    Package {
        id: i64,
        variant: String,
        dir: PathBuf,
    },
    Remove(i64),
    /// Opens the web admin page with a one-time sign-in link
    OpenWeb,
    /// Turns the internet tunnel on or off
    Tunnel(bool),
}

pub enum ApiEvent {
    Status(Result<StatusResponse, String>),
    Action {
        origin: Origin,
        kind: ActionKind,
        result: Result<StatusResponse, Failure>,
    },
    /// How a server command went, and the server's status after it
    Server(Result<ServerStatus, String>),
    /// The server's status, looked at while its window is open
    Looked(Result<ServerStatus, String>),
    Invite(Result<InviteResponse, String>),
    /// A named invite's code, for showing or copying
    Code {
        id: i64,
        copy: bool,
        result: Result<String, String>,
    },
    /// Where an installer was saved
    Saved(Result<PathBuf, String>),
    /// A wake-up was sent to this device, or why not
    Woken {
        name: String,
        result: Result<(), String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionKind {
    Up,
    Down,
    Logout,
    Prefs,
    Switch,
    Forget,
    Update,
    /// Who may open terminals here
    Ssh,
}

/// Changes who may open terminals here. Not a command: turning it off waits
/// for nothing.
pub fn ssh_access(addr: SocketAddr, req: &SshAccess) -> ApiEvent {
    let body = serde_json::to_string(req).unwrap_or_default();
    // Turned on, the SSH server is tried first
    let wait = Duration::from_secs(20);
    ApiEvent::Action {
        origin: Origin::Settings,
        kind: ActionKind::Ssh,
        result: retail_client::access::post(addr, "/ssh/access", &body, wait).map_err(Into::into),
    }
}

/// Starts the poller. It refreshes every second while `fast` is set (a window
/// is open) and every five seconds otherwise, also polling the server status
/// while `dashboard` is set, and runs commands as they arrive. Those that may
/// take long, and that nothing after them waits for, get a thread of their
/// own: a request for a terminal is seen by polling.
pub fn spawn(
    addr: SocketAddr,
    fast: Arc<AtomicBool>,
    dashboard: Arc<AtomicBool>,
    on_event: impl Fn(ApiEvent) + Send + Clone + 'static,
) -> mpsc::Sender<Command> {
    let (tx, rx) = mpsc::channel::<Command>();
    crate::sysproxy::spawn(addr);
    std::thread::Builder::new()
        .name("retail-api".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            let mut server = None;
            // Commands about the hosted network that are not done yet. The
            // server answers nothing else meanwhile.
            let working = Arc::new(AtomicUsize::new(0));
            loop {
                let wait = if fast.load(Ordering::Relaxed) {
                    Duration::from_secs(1)
                } else {
                    Duration::from_secs(5)
                };
                let command = rx.recv_timeout(wait);
                let aside = |work: Box<dyn FnOnce() -> ApiEvent + Send>| {
                    let on_event = on_event.clone();
                    std::thread::spawn(move || on_event(work()));
                };
                let (origin, kind, result) = match command {
                    Ok(Command::Up {
                        server,
                        auth_key,
                        hostname,
                        invite,
                        origin,
                    }) => {
                        let body = serde_json::to_string(&UpRequest {
                            server,
                            auth_key,
                            hostname,
                            invite,
                        })
                        .unwrap_or_default();
                        // Registration contacts the control server, which may be slow
                        (
                            origin,
                            ActionKind::Up,
                            try_call(addr, "POST", "/up", Some(&body), Duration::from_secs(40)),
                        )
                    }
                    Ok(Command::Down) => (
                        Origin::Popup,
                        ActionKind::Down,
                        try_call(addr, "POST", "/down", None, Duration::from_secs(10)),
                    ),
                    Ok(Command::Prefs { req, origin }) => {
                        let body = serde_json::to_string(&req).unwrap_or_default();
                        // A new memory limit restarts the tunnel
                        (
                            origin,
                            ActionKind::Prefs,
                            try_call(addr, "POST", "/prefs", Some(&body), Duration::from_secs(20)),
                        )
                    }
                    Ok(Command::Logout) => (
                        Origin::Settings,
                        ActionKind::Logout,
                        try_call(addr, "POST", "/logout", None, Duration::from_secs(10)),
                    ),
                    Ok(Command::Switch(server)) => {
                        let body =
                            serde_json::to_string(&ServerSelect { server }).unwrap_or_default();
                        (
                            Origin::Settings,
                            ActionKind::Switch,
                            try_call(
                                addr,
                                "POST",
                                "/servers/switch",
                                Some(&body),
                                Duration::from_secs(20),
                            ),
                        )
                    }
                    Ok(Command::Forget(server)) => {
                        let body =
                            serde_json::to_string(&ServerSelect { server }).unwrap_or_default();
                        (
                            Origin::Settings,
                            ActionKind::Forget,
                            try_call(
                                addr,
                                "POST",
                                "/servers/forget",
                                Some(&body),
                                Duration::from_secs(10),
                            ),
                        )
                    }
                    Ok(Command::CheckUpdate) => {
                        aside(Box::new(move || {
                            let wait = Duration::from_secs(70);
                            ApiEvent::Action {
                                origin: Origin::Settings,
                                kind: ActionKind::Update,
                                result: try_call(addr, "POST", "/update/check", None, wait),
                            }
                        }));
                        continue;
                    }
                    Ok(Command::InstallUpdate) => (
                        Origin::Settings,
                        ActionKind::Update,
                        try_call(
                            addr,
                            "POST",
                            "/update/install",
                            None,
                            Duration::from_secs(10),
                        ),
                    ),
                    Ok(Command::Wake(name)) => {
                        let body = serde_json::to_string(&retail_proto::api::WakeRequest {
                            peer: name.clone(),
                        })
                        .unwrap_or_default();
                        let result = call::<retail_proto::api::WakeResponse>(
                            addr,
                            "POST",
                            "/wake",
                            Some(&body),
                            Duration::from_secs(10),
                        );
                        on_event(ApiEvent::Woken {
                            name,
                            result: result.map(|_| ()),
                        });
                        continue;
                    }
                    Ok(Command::Refresh) | Err(mpsc::RecvTimeoutError::Timeout) => {
                        on_event(ApiEvent::Status(call(
                            addr,
                            "GET",
                            "/status",
                            None,
                            Duration::from_secs(3),
                        )));
                        let idle = working.load(Ordering::Relaxed) == 0;
                        if idle && dashboard.load(Ordering::Relaxed) {
                            on_event(ApiEvent::Looked(call(
                                addr,
                                "GET",
                                "/server",
                                None,
                                Duration::from_secs(3),
                            )));
                        }
                        continue;
                    }
                    Ok(Command::Server(cmd)) => {
                        working.fetch_add(1, Ordering::Relaxed);
                        let _ = server
                            .get_or_insert_with(|| {
                                server_commands(addr, on_event.clone(), working.clone())
                            })
                            .send(cmd);
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                };
                let failed = result.is_err();
                on_event(ApiEvent::Action {
                    origin,
                    kind,
                    result,
                });
                if failed {
                    on_event(ApiEvent::Status(call(
                        addr,
                        "GET",
                        "/status",
                        None,
                        Duration::from_secs(3),
                    )));
                }
            }
        })
        .expect("spawning the API thread");
    tx
}

/// Runs the commands about a hosted network, one after another. Some take
/// long, and polling goes on meanwhile.
fn server_commands(
    addr: SocketAddr,
    on_event: impl Fn(ApiEvent) + Send + Clone + 'static,
    working: Arc<AtomicUsize>,
) -> mpsc::Sender<ServerCommand> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for cmd in rx {
            server_command(addr, cmd, on_event.clone());
            working.fetch_sub(1, Ordering::Relaxed);
        }
    });
    tx
}

fn server_command(
    addr: SocketAddr,
    cmd: ServerCommand,
    on_event: impl Fn(ApiEvent) + Send + 'static,
) {
    let t = Duration::from_secs(30);
    match cmd {
        ServerCommand::Refresh => on_event(ApiEvent::Looked(call(addr, "GET", "/server", None, t))),
        ServerCommand::Start => {
            let body = serde_json::to_string(&ServerStartRequest {
                join: true,
                ..Default::default()
            })
            .unwrap_or_default();
            on_event(ApiEvent::Server(call(
                addr,
                "POST",
                "/server/start",
                Some(&body),
                t,
            )));
        }
        ServerCommand::Stop => on_event(ApiEvent::Server(call(
            addr,
            "POST",
            "/server/stop",
            None,
            t,
        ))),
        ServerCommand::Tunnel(on) => {
            let body =
                serde_json::to_string(&retail_proto::api::TunnelRequest { on }).unwrap_or_default();
            on_event(ApiEvent::Server(call(
                addr,
                "POST",
                "/server/tunnel",
                Some(&body),
                t,
            )));
        }
        ServerCommand::Remove(id) => {
            on_event(ApiEvent::Server(call(
                addr,
                "POST",
                &format!("/server/nodes/{id}/delete"),
                None,
                t,
            )));
        }
        ServerCommand::OpenWeb => {
            let _ = server::open_web(addr);
            return;
        }
        ServerCommand::CreateInvite(req) => {
            let body = serde_json::to_string(&req).unwrap_or_default();
            on_event(ApiEvent::Invite(call(
                addr,
                "POST",
                "/server/invite",
                Some(&body),
                t,
            )));
            on_event(ApiEvent::Looked(call(addr, "GET", "/server", None, t)));
        }
        ServerCommand::Code { id, copy } => {
            let result = call::<InviteResponse>(
                addr,
                "POST",
                &format!("/server/invites/{id}/code"),
                Some("{}"),
                t,
            );
            on_event(ApiEvent::Code {
                id,
                copy,
                result: result.map(|r| r.code),
            });
            return;
        }
        ServerCommand::Revoke(id) => {
            let path = format!("/server/invites/{id}/revoke");
            let done = call::<serde_json::Value>(addr, "POST", &path, Some("{}"), t);
            on_event(ApiEvent::Server(
                done.and_then(|_| call(addr, "GET", "/server", None, t)),
            ));
        }
        ServerCommand::Package { id, variant, dir } => {
            std::thread::spawn(move || {
                on_event(ApiEvent::Saved(server::package(addr, id, &variant, &dir)))
            });
            return;
        }
    }
    let wait = Duration::from_secs(3);
    on_event(ApiEvent::Status(call(addr, "GET", "/status", None, wait)));
}
