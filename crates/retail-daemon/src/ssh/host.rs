//! The SSH server for one terminal, where the system has none of its own
//! (Windows). It runs as the account the terminal opens in, in a process of
//! its own that retaild starts for a connection it has let in already, with
//! that connection as its input and output. It knows one key, made for this
//! connection, and does one thing: a terminal, or one command. No forwarding,
//! no files, no password.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use retail_proto::Key;
use russh::keys::{Algorithm, PrivateKey, ssh_key};
use russh::server::{Auth, ChannelOpenHandle, Msg, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId, ChannelMsg, ChannelReadHalf, ChannelWriteHalf, MethodKind, Pty};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;

/// How long the device has to log in and say what it wants
const LOGIN_WITHIN: Duration = Duration::from_secs(30);
/// A program that has ended may have left others behind that hold its output.
/// Once nothing has come for this long, the rest is not waited for.
const QUIET: Duration = Duration::from_millis(500);
/// How long the device may take to leave once its program has ended
const LEAVE_WITHIN: Duration = Duration::from_secs(5);

/// What retaild tells it first, on a line of its own
#[derive(Serialize, Deserialize)]
pub struct Task {
    /// The server's own key for this connection
    pub seed: Key,
    /// The only key that is let in
    pub client: Key,
    pub user: String,
}

/// What the device wants to run
#[derive(Debug, Clone, PartialEq)]
pub struct Wanted {
    /// Columns and rows, if it wants a terminal and not just a program's
    /// input and output
    pub size: Option<(u16, u16)>,
    /// Without one, a shell
    pub command: Option<String>,
}

type Input = Box<dyn AsyncWrite + Send + Unpin>;
type Output = Box<dyn AsyncRead + Send + Unpin>;

/// A program that runs
pub struct Program {
    pub input: Input,
    pub output: Output,
    /// A terminal has only one output
    pub errors: Option<Output>,
    pub resize: Box<dyn Fn(u16, u16) + Send + Sync>,
    /// Its exit code. The outputs end some time after that.
    pub ended: Pin<Box<dyn Future<Output = u32> + Send>>,
}

type Start = Arc<dyn Fn(Wanted) -> Result<Program> + Send + Sync>;

struct Host {
    task: Task,
    start: Start,
    /// Opened, with nothing running in it yet
    channel: Option<Channel<Msg>>,
    /// There is one, once
    opened: bool,
    size: Option<(u16, u16)>,
    /// Something runs, or ran
    begun: watch::Sender<bool>,
    done: watch::Sender<bool>,
}

fn size(cols: u32, rows: u32) -> (u16, u16) {
    // Some send 0 for "not known", and Windows takes no more than an i16
    let fit = |n: u32, unknown| if n == 0 { unknown } else { n.min(1000) as u16 };
    (fit(cols, 80), fit(rows, 24))
}

impl Host {
    fn begin(&mut self, id: ChannelId, command: Option<String>, s: &mut Session) -> Result<()> {
        let Some(channel) = self.channel.take().filter(|c| c.id() == id) else {
            s.channel_failure(id)?;
            return Ok(());
        };
        self.begun.send_replace(true);
        let size = self.size;
        let (from, to) = channel.split();
        let done = self.done.clone();
        match (self.start)(Wanted { size, command }) {
            Ok(program) => {
                s.channel_success(id)?;
                tokio::spawn(async move {
                    carry(program, from, to).await;
                    done.send_replace(true);
                });
            }
            Err(e) => {
                s.channel_success(id)?;
                tokio::spawn(async move {
                    let why = format!("retail: the terminal did not start: {e:#}\r\n");
                    let _ = to.extended_data_bytes(1, why.into_bytes()).await;
                    let _ = to.exit_status(1).await;
                    let _ = to.close().await;
                    // Until then it is not all sent
                    drop(from);
                    done.send_replace(true);
                });
            }
        }
        Ok(())
    }
}

/// Everything it does not name is refused
impl russh::server::Handler for Host {
    type Error = anyhow::Error;

    async fn auth_publickey(&mut self, user: &str, key: VerifiedPublicKey<'_>) -> Result<Auth> {
        let known =
            (key.public_key.key_data().ed25519()).is_some_and(|k| k.0 == self.task.client.0);
        Ok(match known && user == self.task.user {
            true => Auth::Accept,
            false => Auth::reject(),
        })
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<()> {
        // Dropped, it is refused
        if !std::mem::replace(&mut self.opened, true) {
            self.channel = Some(channel);
            reply.accept().await;
        }
        Ok(())
    }

    async fn pty_request(
        &mut self,
        id: ChannelId,
        _term: &str,
        cols: u32,
        rows: u32,
        _: u32,
        _: u32,
        _modes: &[(Pty, u32)],
        s: &mut Session,
    ) -> Result<()> {
        if self.channel.is_none() {
            s.channel_failure(id)?;
            return Ok(());
        }
        self.size = Some(size(cols, rows));
        s.channel_success(id)?;
        Ok(())
    }

    async fn shell_request(&mut self, id: ChannelId, s: &mut Session) -> Result<()> {
        self.begin(id, None, s)
    }

    async fn exec_request(&mut self, id: ChannelId, data: &[u8], s: &mut Session) -> Result<()> {
        match String::from_utf8(data.to_vec()) {
            Ok(command) => self.begin(id, Some(command), s),
            Err(_) => Ok(s.channel_failure(id)?),
        }
    }

    async fn subsystem_request(&mut self, id: ChannelId, _: &str, s: &mut Session) -> Result<()> {
        Ok(s.channel_failure(id)?)
    }

    async fn env_request(
        &mut self,
        id: ChannelId,
        _: &str,
        _: &str,
        s: &mut Session,
    ) -> Result<()> {
        Ok(s.channel_failure(id)?)
    }

    async fn x11_request(
        &mut self,
        id: ChannelId,
        _: bool,
        _: &str,
        _: &str,
        _: u32,
        s: &mut Session,
    ) -> Result<()> {
        Ok(s.channel_failure(id)?)
    }
}

/// Between the device and the program, until both are done
async fn carry(p: Program, mut from: ChannelReadHalf, to: ChannelWriteHalf<Msg>) {
    let Program {
        input,
        output,
        errors,
        resize,
        ended,
    } = p;
    let over = watch::Sender::new(false);
    let typed = async {
        let mut input = Some(input);
        while let Some(m) = from.wait().await {
            match m {
                ChannelMsg::Data { data } => {
                    let Some(to) = &mut input else { continue };
                    if to.write_all(&data).await.is_err() || to.flush().await.is_err() {
                        input = None;
                    }
                }
                ChannelMsg::Eof => input = None,
                ChannelMsg::WindowChange {
                    col_width,
                    row_height,
                    ..
                } => {
                    let (cols, rows) = size(col_width, row_height);
                    resize(cols, rows);
                }
                ChannelMsg::Close => break,
                _ => {}
            }
        }
        // The device is gone
    };
    let shown = async {
        let out = copy(Some(output), to.make_writer(), over.subscribe());
        let err = copy(errors, to.make_writer_ext(Some(1)), over.subscribe());
        let code = async {
            let code = ended.await;
            over.send_replace(true);
            code
        };
        let (_, _, code) = tokio::join!(out, err, code);
        let _ = to.exit_status(code).await;
        let _ = to.eof().await;
        let _ = to.close().await;
    };
    tokio::select! {
        _ = typed => {}
        _ = shown => {}
    }
}

/// Until the output ends, or the program is `over` and nothing more comes
async fn copy(from: Option<Output>, to: impl AsyncWrite, mut over: watch::Receiver<bool>) {
    let Some(mut from) = from else { return };
    let mut to = std::pin::pin!(to);
    let mut buf = vec![0; 32 * 1024];
    loop {
        let quiet = async {
            let _ = over.wait_for(|o| *o).await;
            tokio::time::sleep(QUIET).await;
        };
        let n = tokio::select! {
            n = from.read(&mut buf) => n.unwrap_or(0),
            _ = quiet => 0,
        };
        if n == 0 || to.write_all(&buf[..n]).await.is_err() || to.flush().await.is_err() {
            return;
        }
    }
}

/// Serves one connection to its end
pub async fn serve(
    task: Task,
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    start: Start,
) -> Result<()> {
    let pair = ssh_key::private::Ed25519Keypair::from_seed(&task.seed.0);
    let mut config = russh::server::Config::default();
    config.keys = vec![PrivateKey::from(pair)];
    config.methods = [MethodKind::PublicKey].as_slice().into();
    config.preferred.key = vec![Algorithm::Ed25519].into();
    config.auth_rejection_time_initial = Some(Duration::ZERO);
    config.max_auth_attempts = 3;
    config.max_channels = 1;
    config.inactivity_timeout = None;
    config.keepalive_interval = Some(Duration::from_secs(15));
    config.keepalive_max = 3;
    let (begun, done) = (watch::Sender::new(false), watch::Sender::new(false));
    let (mut has_begun, mut is_done) = (begun.subscribe(), done.subscribe());
    let host = Host {
        task,
        start,
        channel: None,
        opened: false,
        size: None,
        begun,
        done,
    };
    let session = async {
        let running = russh::server::run_stream(Arc::new(config), stream, host).await?;
        running.await
    };
    let late = async {
        if tokio::time::timeout(LOGIN_WITHIN, has_begun.wait_for(|b| *b))
            .await
            .is_ok()
        {
            let _ = is_done.wait_for(|d| *d).await;
            tokio::time::sleep(LEAVE_WITHIN).await;
        }
    };
    tokio::select! {
        s = session => s.context("the connection"),
        _ = late => Ok(()),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::wire::{OneKey, public_line};
    use super::*;
    use std::process::Stdio;

    /// In place of Windows' own programs
    fn sh(wanted: Wanted) -> Result<Program> {
        let what = wanted
            .command
            .unwrap_or_else(|| format!("echo 'shell {:?}'", wanted.size));
        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", &what])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        Ok(Program {
            input: Box::new(child.stdin.take().unwrap()),
            output: Box::new(child.stdout.take().unwrap()),
            errors: Some(Box::new(child.stderr.take().unwrap())),
            resize: Box::new(|_, _| {}),
            ended: Box::pin(async move {
                let ended = child.wait().await;
                ended.ok().and_then(|s| s.code()).unwrap_or(255) as u32
            }),
        })
    }

    struct Dir(std::path::PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The system's `ssh` with this key and user
    async fn ssh(
        key: Option<&OneKey>,
        user: &str,
        args: &[&str],
        input: &[u8],
    ) -> Option<std::process::Output> {
        use std::os::unix::fs::OpenOptionsExt;
        let ssh = "/usr/bin/ssh";
        if !std::path::Path::new(ssh).is_file() {
            return None;
        }
        let (server, client) = (OneKey::new().unwrap(), OneKey::new().unwrap());
        let dir =
            Dir(std::env::temp_dir().join(format!("retail-host-{:x}", rand::random::<u64>())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let mut o = std::fs::OpenOptions::new();
        let mut f = (o.write(true).create_new(true).mode(0o600))
            .open(dir.0.join("key"))
            .unwrap();
        let text = key.unwrap_or(&client).private();
        std::io::Write::write_all(&mut f, text.as_bytes()).unwrap();
        let known = format!("retail {}\n", public_line(&server.public));
        std::fs::write(dir.0.join("known"), known).unwrap();

        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port().to_string();
        let task = Task {
            seed: server.seed(),
            client: client.public,
            user: "me".into(),
        };
        let served = tokio::spawn(async move {
            let (conn, _) = l.accept().await.unwrap();
            serve(task, conn, Arc::new(sh)).await
        });
        let mut c = tokio::process::Command::new(ssh);
        c.current_dir(&dir.0)
            .args(["-F", "none", "-i", "key", "-p", &port, "-l", user])
            .args([
                "-oIdentitiesOnly=yes",
                "-oIdentityAgent=none",
                "-oPreferredAuthentications=publickey",
                "-oStrictHostKeyChecking=yes",
                "-oUserKnownHostsFile=known",
                "-oGlobalKnownHostsFile=none",
                "-oHostKeyAlias=retail",
                "-oHostKeyAlgorithms=ssh-ed25519",
            ])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = c.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let input = input.to_vec();
        tokio::spawn(async move {
            let _ = stdin.write_all(&input).await;
        });
        let out = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output())
            .await
            .expect("ssh does not end")
            .unwrap();
        // And with it the server
        let _ = tokio::time::timeout(Duration::from_secs(10), served)
            .await
            .expect("the server does not end");
        Some(out)
    }

    #[tokio::test]
    async fn a_command_runs_with_its_input_outputs_and_exit_code() {
        let what = "cat; echo wrong >&2; exit 7";
        let Some(out) = ssh(None, "me", &["127.0.0.1", what], "한글\n".as_bytes()).await else {
            return;
        };
        assert_eq!(String::from_utf8_lossy(&out.stdout), "한글\n", "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("wrong\n"));
        assert_eq!(out.status.code(), Some(7));
    }

    #[tokio::test]
    async fn all_of_a_long_output_arrives() {
        let what = "head -c 20000000 /dev/zero";
        let Some(out) = ssh(None, "me", &["127.0.0.1", what], b"").await else {
            return;
        };
        assert_eq!(out.stdout.len(), 20_000_000);
        assert_eq!(out.status.code(), Some(0));
    }

    #[tokio::test]
    async fn a_shell_gets_the_size_of_the_window() {
        let Some(out) = ssh(None, "me", &["-tt", "127.0.0.1"], b"").await else {
            return;
        };
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("shell Some((80, 24))"), "{out:?}");
    }

    #[tokio::test]
    async fn what_a_program_leaves_behind_holds_nothing_up() {
        let start = std::time::Instant::now();
        let what = "sleep 15 & echo started";
        let Some(out) = ssh(None, "me", &["127.0.0.1", what], b"").await else {
            return;
        };
        assert_eq!(out.stdout, b"started\n");
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn another_key_or_user_is_not_let_in() {
        let other = OneKey::new().unwrap();
        for (key, user) in [(Some(&other), "me"), (None, "you")] {
            let Some(out) = ssh(key, user, &["127.0.0.1", "echo in"], b"").await else {
                return;
            };
            assert_eq!(out.status.code(), Some(255), "{out:?}");
            assert!(out.stdout.is_empty());
        }
    }

    #[tokio::test]
    async fn nothing_is_forwarded() {
        // To a port of this computer, through the server
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let to = format!("127.0.0.1:{}", l.local_addr().unwrap().port());
        let Some(out) = ssh(None, "me", &["-W", &to, "127.0.0.1"], b"").await else {
            return;
        };
        assert_ne!(out.status.code(), Some(0), "{out:?}");
        let came = tokio::time::timeout(Duration::from_millis(100), l.accept()).await;
        assert!(came.is_err(), "it was forwarded");
        // Nor files
        let out = ssh(None, "me", &["-s", "127.0.0.1", "sftp"], b"")
            .await
            .unwrap();
        assert_ne!(out.status.code(), Some(0), "{out:?}");
    }

    #[test]
    fn sizes_fit() {
        assert_eq!(size(0, 0), (80, 24));
        assert_eq!(size(u32::MAX, 50), (1000, 50));
    }
}
