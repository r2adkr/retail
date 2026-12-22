//! On Android an app cannot make a TUN device or change routes: it asks the
//! system's `VpnService` for a device that already has its address, MTU and
//! routes, and gets a file descriptor. New routes (an exit node, a network
//! another device routes) mean asking again, and a new descriptor. So the
//! engine reads and writes through [`Tun`], which changes to the new one
//! without the connections noticing.
//!
//! The app side is `crates/retail-android`.

use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{IntoRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;

use retail_proto::route::Ipv4Net;
use tokio::sync::watch;
use tun_rs::AsyncDevice;

/// What the system is asked for
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wanted {
    pub ip: Ipv4Addr,
    pub mesh: Ipv4Net,
    pub mtu: u16,
    /// All internet traffic goes through the tunnel
    pub exit: bool,
    /// Networks other devices route
    pub routes: Vec<Ipv4Net>,
}

/// The app
pub trait App: Send + Sync {
    /// A TUN device, replacing the one before
    fn open(&self, wanted: &Wanted) -> io::Result<OwnedFd>;
    /// Keeps a socket's traffic out of the tunnel
    fn protect(&self, socket: RawFd) -> bool;
}

static APP: OnceLock<Box<dyn App>> = OnceLock::new();

pub fn set_app(app: Box<dyn App>) {
    let _ = APP.set(app);
}

fn app() -> io::Result<&'static dyn App> {
    APP.get()
        .map(|a| &**a)
        .ok_or_else(|| io::Error::other("the app is not ready"))
}

pub fn protect(socket: RawFd) -> io::Result<()> {
    if app()?.protect(socket) {
        Ok(())
    } else {
        Err(io::Error::other("the system refused to protect the socket"))
    }
}

type Device = watch::Sender<Arc<AsyncDevice>>;

/// The open tunnel and what it was opened with
static OPEN: Mutex<Option<(Weak<Device>, Wanted)>> = Mutex::new(None);

fn open_now() -> MutexGuard<'static, Option<(Weak<Device>, Wanted)>> {
    OPEN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How long a dead device may take to be replaced: the system stops the old
/// one before we have the new one
const REPLACED_WITHIN: Duration = Duration::from_secs(5);

pub struct Tun(Arc<Device>);

/// Inside the main runtime, whose reactor watches the descriptor
fn device(wanted: &Wanted) -> io::Result<Arc<AsyncDevice>> {
    let fd = app()?.open(wanted)?.into_raw_fd();
    // SAFETY: a TUN descriptor from VpnService (no packet info, no virtio
    // header) that is ours alone; the device closes it
    unsafe { AsyncDevice::from_fd(fd) }.map(Arc::new)
}

impl Tun {
    pub fn open(ip: Ipv4Addr, mesh: Ipv4Net, mtu: u16) -> io::Result<Tun> {
        let wanted = Wanted {
            ip,
            mesh,
            mtu,
            exit: false,
            routes: Vec::new(),
        };
        let mut open = open_now();
        let tun = Arc::new(watch::channel(device(&wanted)?).0);
        *open = Some((Arc::downgrade(&tun), wanted));
        Ok(Tun(tun))
    }

    pub async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        let mut current = self.0.subscribe();
        loop {
            let tun = current.borrow_and_update().clone();
            let failed = tokio::select! {
                r = tun.recv(buf) => match r {
                    Ok(n) if n > 0 => return Ok(n),
                    Ok(_) => io::ErrorKind::UnexpectedEof.into(),
                    Err(e) => e,
                },
                _ = current.changed() => continue,
            };
            drop(tun);
            if tokio::time::timeout(REPLACED_WITHIN, current.changed())
                .await
                .is_err()
            {
                return Err(failed);
            }
        }
    }

    /// Any error means "nothing now": `recv` finds out what it was
    pub fn try_recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        match self.0.borrow().try_recv(buf)? {
            0 => Err(io::ErrorKind::WouldBlock.into()),
            n => Ok(n),
        }
    }

    pub async fn send(&self, buf: &[u8]) -> io::Result<usize> {
        let tun = self.0.borrow().clone();
        tun.send(buf).await
    }
}

/// Asks the system again if `change` changed anything and the tunnel is open
fn change(change: impl FnOnce(&mut Wanted)) -> io::Result<()> {
    let mut open = open_now();
    let Some((tun, wanted)) = open.as_mut() else {
        return Ok(());
    };
    let Some(tun) = tun.upgrade() else {
        *open = None;
        return Ok(());
    };
    let mut next = wanted.clone();
    change(&mut next);
    if next != *wanted {
        tun.send_replace(device(&next)?);
        *wanted = next;
    }
    Ok(())
}

pub fn set_exit(on: bool) -> io::Result<()> {
    change(|w| w.exit = on)
}

pub fn set_routes(routes: &[Ipv4Net]) -> io::Result<()> {
    let mut routes = routes.to_vec();
    routes.sort_by_key(|r| (r.addr(), r.prefix_len()));
    change(|w| w.routes = routes)
}

/// The session ends: undoing its routes one by one asks for nothing new
pub fn closing() {
    *open_now() = None;
}
