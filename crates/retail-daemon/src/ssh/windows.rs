//! Windows' counterpart of `login.rs`. There is no SSH server to count on, so
//! retaild brings its own (`host.rs`). It runs in a process of its own as the
//! user who is signed in, with the rights their other programs have and never
//! those of the service. A job keeps everything started in it together, so
//! nothing of a terminal is left when that process ends.

use std::ffi::c_void;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, SocketAddrV4, TcpStream};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use retail_proto::Key;
use retail_proto::api::SshUnavailable;
use tokio::sync::{oneshot, watch};
use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, LocalFree,
    SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID,
    TCP_TABLE_OWNER_PID_CONNECTIONS,
};
use windows_sys::Win32::Networking::WinSock::AF_INET;
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{
    GetTokenInformation, LookupAccountSidW, PSID, TOKEN_QUERY, TOKEN_USER, TokenSessionId,
    TokenUser,
};
use windows_sys::Win32::System::Console::{
    COORD, ClosePseudoConsole, CreatePseudoConsole, GetStdHandle, HPCON, ResizePseudoConsole,
    STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleCP, SetConsoleOutputCP,
};
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::RemoteDesktop::{
    WTS_SESSION_INFOW, WTSEnumerateSessionsW, WTSFreeMemory, WTSQueryUserToken,
};
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
    CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList, OpenProcess, OpenProcessToken,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject,
};

use super::host::{Program, Task, Wanted, serve};
use super::store::Account;
use super::wire::OneKey;

/// retaild runs itself with this for a terminal
const HOST: &str = "ssh-host";
/// With this it only tries whether one would open
const CHECK: &str = "check";
const SYSTEM: &str = "S-1-5-18";
const UTF8: u32 = 65001;

fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

fn failed(what: &str) -> anyhow::Error {
    anyhow::Error::from(std::io::Error::last_os_error()).context(what.to_string())
}

/// A handle that a call has given to this process
///
/// # Safety
/// It is open, and nobody else closes it.
unsafe fn own(h: HANDLE) -> OwnedHandle {
    unsafe { OwnedHandle::from_raw_handle(h) }
}

// --- Whose terminals these are ---

/// The SID in words, `S-1-5-…`
///
/// # Safety
/// `sid` is valid.
unsafe fn words(sid: PSID) -> Option<String> {
    let mut text: *mut u16 = null_mut();
    unsafe {
        if ConvertSidToStringSidW(sid, &mut text) == 0 {
            return None;
        }
        let len = (0..).take_while(|i| *text.add(*i) != 0).count();
        let out = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        Some(out)
    }
}

/// The account's name, as Windows shows it
///
/// # Safety
/// `sid` is valid.
unsafe fn name(sid: PSID) -> Option<String> {
    let (mut name, mut domain) = ([0u16; 257], [0u16; 257]);
    let (mut n, mut d, mut kind) = (257u32, 257u32, 0);
    let ok = unsafe {
        LookupAccountSidW(
            null(),
            sid,
            name.as_mut_ptr(),
            &mut n,
            domain.as_mut_ptr(),
            &mut d,
            &mut kind,
        )
    };
    (ok != 0).then(|| String::from_utf16_lossy(&name[..n as usize]))
}

fn token_account(token: &OwnedHandle) -> Option<Account> {
    let mut buf = [0u64; 64];
    let mut len = 0;
    // SAFETY: the buffer is aligned, its real size is passed, and the SID in
    // it is valid while it is
    unsafe {
        let size = std::mem::size_of_val(&buf) as u32;
        let to = buf.as_mut_ptr().cast();
        if GetTokenInformation(token.as_raw_handle(), TokenUser, to, size, &mut len) == 0 {
            return None;
        }
        let sid = (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        Some(Account {
            name: name(sid)?,
            uid: 0,
            sid: Some(words(sid)?),
        })
    }
}

fn process_token(process: HANDLE) -> Option<OwnedHandle> {
    let mut token = null_mut();
    // SAFETY: the token is this process's own once the call has succeeded
    unsafe { (OpenProcessToken(process, TOKEN_QUERY, &mut token) != 0).then(|| own(token)) }
}

/// Whether this is the service. Otherwise (tests, or started by hand) it can
/// open terminals in one account only, the one it runs as.
fn service() -> bool {
    static IS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *IS.get_or_init(|| me().is_some_and(|a| a.sid.as_deref() == Some(SYSTEM)))
}

fn me() -> Option<Account> {
    // SAFETY: the pseudo handle is always valid
    token_account(&process_token(unsafe { GetCurrentProcess() })?)
}

/// Who is signed in there. Windows gives this to its services only.
fn session_token(session: u32) -> Option<OwnedHandle> {
    let mut token = null_mut();
    // SAFETY: as above
    unsafe { (WTSQueryUserToken(session, &mut token) != 0).then(|| own(token)) }
}

/// The token of `sid` where it is signed in: the one Windows starts that
/// user's programs with, without an administrator's rights for one who has to
/// confirm those
fn signed_in(sid: &str) -> Option<OwnedHandle> {
    let mut list: *mut WTS_SESSION_INFOW = null_mut();
    let mut count = 0;
    // SAFETY: the list comes from the call and is freed once read
    let sessions: Vec<u32> = unsafe {
        if WTSEnumerateSessionsW(null_mut(), 0, 1, &mut list, &mut count) == 0 || list.is_null() {
            return None;
        }
        let all = std::slice::from_raw_parts(list, count as usize);
        let ids = all.iter().map(|s| s.SessionId).collect();
        WTSFreeMemory(list.cast());
        ids
    };
    (sessions.into_iter().filter_map(session_token))
        .find(|t| token_account(t).is_some_and(|a| a.sid.as_deref() == Some(sid)))
}

/// Who calls the local API
#[derive(Debug, Clone, PartialEq)]
pub struct Who {
    /// Signed in where the program that calls runs
    pub account: Account,
    /// It proved that an administrator has agreed, which Windows asks for on
    /// this computer's own screen
    pub admin: bool,
}

/// The process at the other end of a connection to the local API
fn caller_pid(peer: SocketAddrV4, api: SocketAddrV4) -> Option<u32> {
    let mut size = 0u32;
    let mut buf: Vec<u64> = Vec::new();
    for _ in 0..4 {
        // SAFETY: the buffer is aligned and its real size is passed
        let e = unsafe {
            GetExtendedTcpTable(
                if buf.is_empty() {
                    null_mut()
                } else {
                    buf.as_mut_ptr().cast()
                },
                &mut size,
                0,
                AF_INET as u32,
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            )
        };
        match e {
            0 if !buf.is_empty() => {
                // SAFETY: filled in, with as many rows as it says
                let rows: &[MIB_TCPROW_OWNER_PID] = unsafe {
                    let t = buf.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>();
                    let first = (&raw const (*t).table).cast();
                    std::slice::from_raw_parts(first, (*t).dwNumEntries as usize)
                };
                let is = |a: SocketAddrV4, ip: u32, port: u32| {
                    ip == u32::from_ne_bytes(a.ip().octets())
                        && u16::from_be((port & 0xFFFF) as u16) == a.port()
                };
                return (rows.iter())
                    .find(|r| {
                        is(peer, r.dwLocalAddr, r.dwLocalPort)
                            && is(api, r.dwRemoteAddr, r.dwRemotePort)
                    })
                    .map(|r| r.dwOwningPid);
            }
            0 | ERROR_INSUFFICIENT_BUFFER => {
                // Room for a few more that appear until the next call
                size += 4096;
                buf = vec![0; size as usize / 8 + 1];
                size = (buf.len() * 8) as u32;
            }
            _ => return None,
        }
    }
    None
}

/// `admin`: the request carried the token only administrators can read
pub fn who(peer: SocketAddr, api: SocketAddr, admin: bool) -> Option<Who> {
    let (SocketAddr::V4(peer), SocketAddr::V4(api)) = (peer, api) else {
        return None;
    };
    let pid = caller_pid(peer, api)?;
    // SAFETY: the handle is this process's own once the call has succeeded
    let token = unsafe {
        let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if p.is_null() {
            return None;
        }
        process_token(own(p).as_raw_handle())?
    };
    let runs_as = token_account(&token)?;
    if !service() {
        return Some(Who {
            account: runs_as,
            admin,
        });
    }
    let (mut session, mut len) = (0u32, 0);
    // SAFETY: a u32 is what is asked for
    let ok = unsafe {
        let to = (&raw mut session).cast();
        GetTokenInformation(token.as_raw_handle(), TokenSessionId, to, 4, &mut len)
    };
    // Nobody is signed in where services run, or who comes in through one
    let account = token_account(&session_token(session).filter(|_| ok != 0)?)?;
    // An administrator may have confirmed it with an account of their own, for
    // someone who is none
    (admin || account.sid == runs_as.sid).then_some(Who { account, admin })
}

pub fn unavailable() -> Option<SshUnavailable> {
    None
}

/// The account terminals open in: that of whoever asks for it
pub fn account(caller: &Option<Who>, named: Option<&str>) -> Result<Account> {
    let caller = caller
        .as_ref()
        .context("only someone signed in to this computer can do this, on this computer")?;
    let account = caller.account.clone();
    ensure!(
        named.is_none_or(|n| n.eq_ignore_ascii_case(&account.name)),
        "on Windows terminals open in the account of whoever turns this on"
    );
    ensure!(
        account.sid.as_deref() != Some(SYSTEM),
        "terminals never open as the system"
    );
    Ok(account)
}

pub fn dir(state_dir: &Path) -> PathBuf {
    state_dir.join("ssh")
}

/// Nothing to do: a terminal ends with the pipe to the retaild it came from
pub async fn clean_up(_: &Path) {}

// --- In the service ---

/// What one connection needs
pub struct Login {
    account: Account,
    key: OneKey,
    client: Key,
    pub host: Key,
}

pub struct Running {
    process: Arc<OwnedHandle>,
    over: watch::Receiver<bool>,
}

impl Login {
    pub fn new(_: &Path, _: &str, account: &Account, client: &Key) -> Result<Self> {
        let key = OneKey::new()?;
        Ok(Login {
            account: account.clone(),
            host: key.public,
            key,
            client: *client,
        })
    }

    /// Whether a terminal would open, to say so when it is turned on rather
    /// than when someone connects
    pub fn check(_: &Path, account: &Account) -> Result<()> {
        let child = start(account, &[HOST, CHECK])?;
        drop(child.input);
        // SAFETY: the handle is open
        let ended = unsafe { WaitForSingleObject(child.process.as_raw_handle(), 10_000) };
        if ended != WAIT_OBJECT_0 {
            end(&child.process);
        }
        // What it says fits into the pipe, and is read once nobody can add to it
        let mut said = String::new();
        let _ = (&child.errors).take(4096).read_to_string(&mut said);
        ensure!(
            ended == WAIT_OBJECT_0 && exit_code(&child.process) == 0,
            "terminals do not open on this computer: {}",
            said.trim()
        );
        Ok(())
    }

    /// Hands the connection over
    pub fn start(self, conn: &TcpStream) -> Result<Running> {
        conn.set_nonblocking(false)?;
        let mut child = start(&self.account, &[HOST])?;
        let process = Arc::new(child.process);
        let (tell, over) = watch::channel(false);
        // From here on, whatever goes wrong ends it
        let running = Running {
            process: process.clone(),
            over,
        };
        let task = Task {
            seed: self.key.seed(),
            client: self.client,
            user: self.account.login().to_string(),
        };
        let mut line = serde_json::to_vec(&task)?;
        line.push(b'\n');
        child.input.write_all(&line)?;
        let (mut from, mut to) = (conn.try_clone()?, conn.try_clone()?);
        let thread = |name: &str| std::thread::Builder::new().name(name.into());
        thread("ssh-in").spawn(move || carry(&mut from, &mut child.input))?;
        thread("ssh-out").spawn(move || {
            carry(&mut child.output, &mut to);
            let _ = to.shutdown(std::net::Shutdown::Both);
        })?;
        thread("ssh-log").spawn(move || {
            let lines = BufReader::new(child.errors.take(64 * 1024)).lines();
            for line in lines.map_while(|l| l.ok()) {
                tracing::debug!("{HOST}: {}", line.escape_debug());
            }
        })?;
        thread("ssh-wait").spawn(move || {
            // SAFETY: the handle is open for as long as this has it
            unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) };
            tell.send_replace(true);
        })?;
        Ok(running)
    }
}

fn carry(from: &mut impl Read, to: &mut impl Write) {
    let mut buf = vec![0; 32 * 1024];
    while let Ok(n @ 1..) = from.read(&mut buf) {
        if to.write_all(&buf[..n]).is_err() {
            return;
        }
    }
}

fn end(process: &OwnedHandle) {
    // SAFETY: the handle is open; one that has ended already is left alone
    unsafe { TerminateProcess(process.as_raw_handle(), 1) };
}

fn exit_code(process: &OwnedHandle) -> u32 {
    let mut code = 1;
    // SAFETY: the handle is open
    unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) };
    code
}

impl Running {
    pub fn forget_files(&self) {}

    /// When the terminal is closed at either end
    pub async fn ended(&mut self) {
        let _ = self.over.wait_for(|o| *o).await;
    }

    /// It ended by itself, and what was started in it with it
    pub fn hang_up(self) {}

    pub async fn end(mut self, conn: &TcpStream) {
        end(&self.process);
        let _ = conn.shutdown(std::net::Shutdown::Both);
        let _ = tokio::time::timeout(Duration::from_secs(2), self.ended()).await;
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        end(&self.process);
    }
}

struct Child {
    process: OwnedHandle,
    input: File,
    output: File,
    errors: File,
}

fn retaild() -> std::io::Result<PathBuf> {
    let me = std::env::current_exe()?;
    if !cfg!(test) {
        return Ok(me);
    }
    // The tests run in a program of their own, one folder below
    let above = me.parent().and_then(Path::parent);
    Ok(above.unwrap_or(&me).join("retaild.exe"))
}

/// Runs retaild itself as `account`
fn start(account: &Account, args: &[&str]) -> Result<Child> {
    let sid = account.sid.as_deref().context("no account")?;
    let token = if service() {
        let token = signed_in(sid);
        Some(token.with_context(|| format!("{} is not signed in", account.name))?)
    } else {
        ensure!(
            me().and_then(|a| a.sid).as_deref() == Some(sid),
            "only the service opens terminals in another account"
        );
        None
    };
    let exe = retaild()?;
    let mut line = wide(format!("\"{}\" {}", exe.display(), args.join(" ")));
    let (in_, input) = std::io::pipe()?;
    let (output, out) = std::io::pipe()?;
    let (errors, err) = std::io::pipe()?;
    let theirs = [
        OwnedHandle::from(in_),
        OwnedHandle::from(out),
        OwnedHandle::from(err),
    ];
    let mut give = theirs.each_ref().map(|h| h.as_raw_handle());
    for h in give {
        // SAFETY: the handle is open
        let ok = unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };
        ensure!(ok != 0, failed("sharing a pipe"));
    }
    // Only these. Others may be open to inherit just now, for programs of the
    // service, and are not the user's.
    let mut attributes = Attributes::new(
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
        give.as_mut_ptr().cast(),
        std::mem::size_of_val(&give),
    )?;
    let mut info = attributes.startup();
    info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    [
        info.StartupInfo.hStdInput,
        info.StartupInfo.hStdOutput,
        info.StartupInfo.hStdError,
    ] = give;
    let mut desktop = wide("winsta0\\default");
    if token.is_some() {
        info.StartupInfo.lpDesktop = desktop.as_mut_ptr();
    }
    let environment = token.as_ref().map(Environment::of).transpose()?;
    let env = environment.as_ref().map_or(null(), |e| e.0.cast_const());
    let folder = wide(system_dir());
    let program = wide(&exe);
    let flags = CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT;
    // Task Scheduler puts the service into a job of its own, which a program
    // in the user's session may not be able to join
    for flags in [flags | CREATE_BREAKAWAY_FROM_JOB, flags] {
        // SAFETY: an all-zero PROCESS_INFORMATION is valid
        let mut started: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: every pointer outlives the call, and the texts end in 0
        let ok = unsafe {
            match &token {
                Some(t) => CreateProcessAsUserW(
                    t.as_raw_handle(),
                    program.as_ptr(),
                    line.as_mut_ptr(),
                    null(),
                    null(),
                    1,
                    flags,
                    env,
                    folder.as_ptr(),
                    &info.StartupInfo,
                    &mut started,
                ),
                None => CreateProcessW(
                    program.as_ptr(),
                    line.as_mut_ptr(),
                    null(),
                    null(),
                    1,
                    flags,
                    env,
                    folder.as_ptr(),
                    &info.StartupInfo,
                    &mut started,
                ),
            }
        };
        if ok != 0 {
            // SAFETY: both are this process's own now
            let process = unsafe {
                drop(own(started.hThread));
                own(started.hProcess)
            };
            return Ok(Child {
                process,
                input: OwnedHandle::from(input).into(),
                output: OwnedHandle::from(output).into(),
                errors: OwnedHandle::from(errors).into(),
            });
        }
    }
    Err(failed("starting the terminal's own process"))
}

/// The user's environment variables, and none of the service's
struct Environment(*mut c_void);

impl Environment {
    fn of(token: &OwnedHandle) -> Result<Self> {
        let mut block = null_mut();
        // SAFETY: the token is open
        let ok = unsafe { CreateEnvironmentBlock(&mut block, token.as_raw_handle(), 0) };
        ensure!(ok != 0, failed("the user's environment"));
        Ok(Environment(block))
    }
}

impl Drop for Environment {
    fn drop(&mut self) {
        // SAFETY: from `CreateEnvironmentBlock`
        unsafe { DestroyEnvironmentBlock(self.0) };
    }
}

/// One attribute for a process that is to be started. What it points to has to
/// outlive it.
struct Attributes(Vec<u64>);

impl Attributes {
    fn new(what: usize, value: *mut c_void, size: usize) -> Result<Self> {
        let mut len = 0;
        // SAFETY: the first call only says how much room it takes, and the
        // second gets that
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut len);
            let mut list = vec![0u64; len / 8 + 1];
            let to = list.as_mut_ptr().cast();
            if InitializeProcThreadAttributeList(to, 1, 0, &mut len) == 0 {
                bail!(failed("preparing a process"));
            }
            let mut list = Attributes(list);
            let to = list.0.as_mut_ptr().cast();
            if UpdateProcThreadAttribute(to, 0, what, value, size, null_mut(), null()) == 0 {
                bail!(failed("preparing a process"));
            }
            Ok(list)
        }
    }

    fn startup(&mut self) -> STARTUPINFOEXW {
        // SAFETY: all zero is valid
        let mut info: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        info.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        info.lpAttributeList = self.0.as_mut_ptr().cast();
        info
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: it was initialized
        unsafe { DeleteProcThreadAttributeList(self.0.as_mut_ptr().cast()) };
    }
}

// --- In the terminal's own process ---

/// Set if this process was started for a terminal: how that went
pub fn host() -> Option<Result<()>> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some(HOST) {
        return None;
    }
    Some(match args.next().as_deref() {
        Some(CHECK) => check(),
        _ => run(),
    })
}

/// Everything started from here on ends with this process, whichever way that
/// ends
fn together() -> Result<()> {
    // SAFETY: the pointers are to what the calls ask for, with its size
    unsafe {
        let job = CreateJobObjectW(null(), null());
        ensure!(!job.is_null(), failed("a job"));
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            std::mem::size_of_val(&limits) as u32,
        );
        ensure!(ok != 0, failed("a job's limits"));
        // Its only handle stays open until this process ends
        ensure!(
            AssignProcessToJobObject(job, GetCurrentProcess()) != 0,
            failed("joining the job")
        );
    }
    Ok(())
}

fn check() -> Result<()> {
    together()?;
    let shown = program(Wanted {
        size: Some((80, 24)),
        command: Some("exit 0".into()),
    })?;
    let rt = tokio::runtime::Builder::new_current_thread().build()?;
    let code = rt.block_on(shown.ended);
    ensure!(code == 0, "the command prompt ended with {code}");
    std::process::exit(0)
}

fn run() -> Result<()> {
    together()?;
    // SAFETY: the pipes from `start`, which nobody else here uses
    let (input, output) = unsafe {
        // What is started here gets pipes of its own
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            SetHandleInformation(GetStdHandle(which), HANDLE_FLAG_INHERIT, 0);
        }
        // Commands share this process's console, which has no window, and take
        // their characters from it
        SetConsoleCP(UTF8);
        SetConsoleOutputCP(UTF8);
        (
            File::from_raw_handle(GetStdHandle(STD_INPUT_HANDLE)),
            File::from_raw_handle(GetStdHandle(STD_OUTPUT_HANDLE)),
        )
    };
    let task: Task = serde_json::from_str(&first_line(&input)?)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let served = rt.block_on(async {
        let stream = tokio::io::join(asynchronous(input), asynchronous(output));
        serve(task, stream, Arc::new(program)).await
    });
    if let Err(e) = &served {
        eprintln!("{e:#}");
    }
    // Not waiting for what still reads the pipe
    std::process::exit(served.is_err().into())
}

/// Nothing after it is taken: that is the device's
fn first_line(mut from: &File) -> Result<String> {
    let mut line = Vec::new();
    let mut b = [0];
    loop {
        from.read_exact(&mut b)?;
        if b[0] == b'\n' {
            return Ok(String::from_utf8(line)?);
        }
        ensure!(line.len() < 4096, "too long");
        line.push(b[0]);
    }
}

fn asynchronous(file: File) -> tokio::fs::File {
    let mut file = tokio::fs::File::from_std(file);
    file.set_max_buf_size(32 * 1024);
    file
}

fn system_dir() -> PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    PathBuf::from(root).join("System32")
}

fn home() -> PathBuf {
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
    home.filter(|h| h.is_dir()).unwrap_or_else(system_dir)
}

/// What `cmd` is to run, taken as it is: it drops the first and the last quote
fn command_args(command: &str) -> String {
    format!("/d /s /c \"{command}\"")
}

fn program(wanted: Wanted) -> Result<Program> {
    let cmd = system_dir().join("cmd.exe");
    match (wanted.size, wanted.command) {
        (Some(size), Some(command)) => in_terminal(&cmd, &command_args(&command), size),
        (Some(size), None) => {
            let shell = system_dir().join("WindowsPowerShell\\v1.0\\powershell.exe");
            match shell.is_file() {
                true => in_terminal(&shell, "-NoLogo", size),
                false => in_terminal(&cmd, "", size),
            }
        }
        (None, Some(command)) => with_pipes(&cmd, &command_args(&command)),
        // What it is to do comes as its input
        (None, None) => with_pipes(&cmd, "/d /q"),
    }
}

fn with_pipes(program: &Path, args: &str) -> Result<Program> {
    let mut child = std::process::Command::new(program)
        .raw_arg(args)
        .current_dir(home())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let file = |h: OwnedHandle| asynchronous(File::from(h));
    let input = child.stdin.take().context("its input")?;
    let output = child.stdout.take().context("its output")?;
    let errors = child.stderr.take().context("its errors")?;
    Ok(Program {
        input: Box::new(file(input.into())),
        output: Box::new(file(output.into())),
        errors: Some(Box::new(file(errors.into()))),
        resize: Box::new(|_, _| {}),
        ended: when_ended(child.into(), || {})?,
    })
}

/// The program's exit code. `then` is done after that.
fn when_ended(
    process: OwnedHandle,
    then: impl FnOnce() + Send + 'static,
) -> Result<std::pin::Pin<Box<dyn Future<Output = u32> + Send>>> {
    let (tell, code) = oneshot::channel();
    std::thread::Builder::new().spawn(move || {
        // SAFETY: the handle is open
        unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) };
        let _ = tell.send(exit_code(&process));
        then();
    })?;
    Ok(Box::pin(async move { code.await.unwrap_or(1) }))
}

/// A console with no window, whose screen comes as text (ConPTY)
struct Screen(Mutex<Option<HPCON>>);

impl Screen {
    fn resize(&self, cols: u16, rows: u16) {
        if let Some(c) = *self.0.lock().unwrap() {
            // SAFETY: not closed yet
            unsafe { ResizePseudoConsole(c, coord(cols, rows)) };
        }
    }

    fn close(&self) {
        let c = self.0.lock().unwrap().take();
        if let Some(c) = c {
            // SAFETY: closed only once
            unsafe { ClosePseudoConsole(c) };
        }
    }
}

fn coord(cols: u16, rows: u16) -> COORD {
    COORD {
        X: cols as i16,
        Y: rows as i16,
    }
}

fn in_terminal(program: &Path, args: &str, (cols, rows): (u16, u16)) -> Result<Program> {
    let (keys, input) = std::io::pipe()?;
    let (output, screen) = std::io::pipe()?;
    let (keys, screen) = (OwnedHandle::from(keys), OwnedHandle::from(screen));
    let mut console: HPCON = 0;
    // SAFETY: the pipes are open; the console has copies of its own
    let e = unsafe {
        CreatePseudoConsole(
            coord(cols, rows),
            keys.as_raw_handle(),
            screen.as_raw_handle(),
            0,
            &mut console,
        )
    };
    ensure!(e >= 0, "no console: {:#010x}", e);
    drop((keys, screen));
    let screen = Arc::new(Screen(Mutex::new(Some(console))));
    let mut attributes = Attributes::new(
        PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
        console as *mut c_void,
        std::mem::size_of::<HPCON>(),
    )?;
    let mut info = attributes.startup();
    // Without this it would get the pipes this process has
    info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    info.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
    info.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
    info.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
    let mut line = wide(format!("\"{}\" {args}", program.display()));
    let (program, folder) = (wide(program), wide(home()));
    // SAFETY: an all-zero PROCESS_INFORMATION is valid
    let mut started: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer outlives the call, and the texts end in 0
    let ok = unsafe {
        CreateProcessW(
            program.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            0,
            EXTENDED_STARTUPINFO_PRESENT,
            null(),
            folder.as_ptr(),
            &info.StartupInfo,
            &mut started,
        )
    };
    if ok == 0 {
        let e = failed("starting the shell");
        screen.close();
        return Err(e);
    }
    // SAFETY: both are this process's own now
    let process = unsafe {
        drop(own(started.hThread));
        own(started.hProcess)
    };
    let last = screen.clone();
    Ok(Program {
        input: Box::new(asynchronous(OwnedHandle::from(input).into())),
        output: Box::new(asynchronous(OwnedHandle::from(output).into())),
        errors: None,
        resize: Box::new(move |cols, rows| screen.resize(cols, rows)),
        // Closing it writes what is left on the screen, and ends the output
        ended: when_ended(process, move || last.close())?,
    })
}

#[cfg(test)]
mod tests {
    use super::super::wire::{OneKey, public_line};
    use super::*;
    use std::net::TcpListener;
    use std::process::{Command, Output};
    use std::time::Instant;

    /// Cargo builds retaild for this only when told to: `cargo build -p
    /// retail-daemon`
    fn built() -> bool {
        let there = retaild().unwrap().is_file();
        assert!(there || std::env::var_os("CI").is_none(), "no retaild.exe");
        if !there {
            eprintln!("skipped: build retaild first");
        }
        there
    }

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn dir() -> Dir {
        let name = format!("retail-ssh-{:x}", rand::random::<u64>());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    /// Windows' own `ssh`, connected to a terminal in this account
    fn ssh(dir: &Path, args: &[&str]) -> (std::process::Child, Running) {
        let account = me().unwrap();
        let client = OneKey::new().unwrap();
        let login = Login::new(dir, "1", &account, &client.public).unwrap();
        std::fs::write(dir.join("key"), client.private().as_bytes()).unwrap();
        let known = format!("retail {}\n", public_line(&login.host));
        std::fs::write(dir.join("known"), known).unwrap();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port().to_string();
        let child = Command::new(system_dir().join("OpenSSH\\ssh.exe"))
            .current_dir(dir)
            .args(["-F", "none", "-i", "key", "-p", &port])
            .args(["-l", account.login()])
            .args([
                "-oIdentitiesOnly=yes",
                "-oPreferredAuthentications=publickey",
                "-oStrictHostKeyChecking=yes",
                "-oUserKnownHostsFile=known",
                "-oGlobalKnownHostsFile=none",
                "-oHostKeyAlias=retail",
            ])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (conn, _) = l.accept().unwrap();
        let running = login.start(&conn).unwrap();
        (child, running)
    }

    /// What it printed until it ended, which is not to take long
    fn result(child: std::process::Child) -> Output {
        let (tell, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || tell.send(child.wait_with_output()));
        let out = done.recv_timeout(Duration::from_secs(60));
        out.expect("ssh does not end").unwrap()
    }

    #[test]
    fn terminals_open_here() {
        if built() {
            Login::check(Path::new(""), &me().unwrap()).unwrap();
        }
    }

    #[test]
    fn a_command_runs_with_its_input_outputs_and_exit_code() {
        if !built() {
            return;
        }
        let dir = dir();
        // Quotes of its own, and more than ASCII
        let what = "findstr \"b\" & echo 한글& echo wrong 1>&2& exit 7";
        let (mut child, _running) = ssh(&dir.0, &["127.0.0.1", what]);
        let mut input = child.stdin.take().unwrap();
        input.write_all(b"abc\r\nxyz\r\n").unwrap();
        drop(input);
        let out = result(child);
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("abc") && !text.contains("xyz"), "{out:?}");
        assert!(text.contains("한글"), "{text}");
        let wrong = String::from_utf8_lossy(&out.stderr);
        assert!(wrong.contains("wrong"), "{wrong}");
        assert_eq!(out.status.code(), Some(7), "{out:?}");
    }

    #[test]
    fn a_shell_takes_what_is_typed() {
        if !built() {
            return;
        }
        let dir = dir();
        let (mut child, _running) = ssh(&dir.0, &["-tt", "127.0.0.1"]);
        let mut input = child.stdin.take().unwrap();
        input.write_all(b"\"=$(6*7)=\"\rexit 3\r").unwrap();
        let out = result(child);
        drop(input);
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("=42="), "{out:?}");
        assert_eq!(out.status.code(), Some(3), "{out:?}");
    }

    /// Cut off, nothing that was started in it goes on
    #[test]
    fn everything_ends_with_the_terminal() {
        if !built() {
            return;
        }
        let dir = dir();
        let pid = dir.0.join("pid");
        let file = pid.display();
        let what = format!(
            "powershell -NoProfile -Command \"$PID | Out-File -Encoding ascii '{file}'; Start-Sleep 120\""
        );
        let (mut child, running) = ssh(&dir.0, &["127.0.0.1", &what]);
        let since = Instant::now();
        let started: u32 = loop {
            let text = std::fs::read_to_string(&pid).unwrap_or_default();
            if text.ends_with('\n') {
                break text.trim().parse().unwrap();
            }
            assert!(since.elapsed() < Duration::from_secs(60), "never started");
            std::thread::sleep(Duration::from_millis(100));
        };
        let runs = || {
            let out = Command::new(system_dir().join("tasklist.exe"))
                .args(["/nh", "/fi", &format!("PID eq {started}")])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).contains(&started.to_string())
        };
        assert!(runs());
        drop(running);
        let since = Instant::now();
        while runs() {
            assert!(since.elapsed() < Duration::from_secs(10), "it goes on");
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn the_caller_is_known_by_its_connection() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = l.local_addr().unwrap();
        let from = TcpStream::connect(api).unwrap();
        let peer = from.local_addr().unwrap();
        let who = who(peer, api, false).unwrap();
        assert!(who.account == me().unwrap() && !who.admin);
        let nobody = SocketAddr::from(([127, 0, 0, 1], 1));
        assert!(super::who(nobody, api, true).is_none());
        assert!(account(&None, None).is_err());
        let other = Some("someone else");
        assert!(account(&Some(who), other).is_err());
    }
}
