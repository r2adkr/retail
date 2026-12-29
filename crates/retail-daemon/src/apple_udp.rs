//! Sending many datagrams with one system call on macOS, through `sendmsg_x`.
//!
//! It is not a public API, so it is looked up at run time, and `works` tries
//! it (and quinn-udp's `recvmsg_x`) on loopback before the tunnel relies on
//! it. quinn-udp could send too, but ignores how many datagrams went out.

use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use quinn_udp::{RecvMeta, UdpSocketState};

/// Datagrams per call
pub const BATCH: usize = 32;

/// `struct msghdr_x` of xnu's bsd/sys/socket_private.h
#[repr(C)]
#[derive(Clone, Copy)]
struct MsghdrX {
    name: *const libc::c_void,
    namelen: libc::socklen_t,
    iov: *mut libc::iovec,
    iovlen: libc::c_int,
    control: *mut libc::c_void,
    controllen: libc::socklen_t,
    flags: libc::c_int,
    datalen: usize,
}

/// Control data that asks for priority: the queue for video in the system and
/// on its Wi-Fi card, and the same for routers on the way that look at it
#[repr(C)]
struct Marks {
    class: (libc::cmsghdr, libc::c_int),
    field: (libc::cmsghdr, libc::c_int),
}

const _: () = assert!(size_of::<Marks>() == 32);

impl Marks {
    fn new(v6: bool) -> Self {
        // sys/socket_private.h
        const SO_TRAFFIC_CLASS: libc::c_int = 0x1086;
        const SO_TC_VI: libc::c_int = 700;
        /// DSCP CS5, which Wi-Fi sends as video
        const CS5: libc::c_int = 0xa0;
        let one = |level, kind, value| {
            let head = libc::cmsghdr {
                cmsg_len: 16,
                cmsg_level: level,
                cmsg_type: kind,
            };
            (head, value)
        };
        Marks {
            class: one(libc::SOL_SOCKET, SO_TRAFFIC_CLASS, SO_TC_VI),
            field: if v6 {
                one(libc::IPPROTO_IPV6, libc::IPV6_TCLASS, CS5)
            } else {
                one(libc::IPPROTO_IP, libc::IP_TOS, CS5)
            },
        }
    }
}

type SendmsgX = unsafe extern "C" fn(RawFd, *const MsghdrX, libc::c_uint, libc::c_int) -> isize;

fn sendmsg_x() -> Option<SendmsgX> {
    static FOUND: OnceLock<Option<SendmsgX>> = OnceLock::new();
    *FOUND.get_or_init(|| {
        // SAFETY: a NUL-terminated name; a symbol that exists has this signature
        unsafe {
            let f = libc::dlsym(libc::RTLD_DEFAULT, c"sendmsg_x".as_ptr());
            (!f.is_null()).then(|| std::mem::transmute::<*mut libc::c_void, SendmsgX>(f))
        }
    })
}

/// Sends `data` as datagrams of `seg` bytes (the last may be shorter), up to
/// `BATCH` of them, ahead of other traffic if `first`. Returns how many went
/// out, at least one.
pub fn send(fd: RawFd, to: SocketAddr, data: &[u8], seg: usize, first: bool) -> io::Result<usize> {
    let send = sendmsg_x().ok_or(io::ErrorKind::Unsupported)?;
    let marks = first.then(|| Marks::new(to.is_ipv6()));
    let to = socket2::SockAddr::from(to);
    // SAFETY: both are plain C structs for which all zeros is valid
    let (mut iov, mut hdr) = unsafe {
        (
            std::mem::zeroed::<[libc::iovec; BATCH]>(),
            std::mem::zeroed::<[MsghdrX; BATCH]>(),
        )
    };
    let mut n = 0;
    for part in data.chunks(seg.max(1)).take(BATCH) {
        iov[n] = libc::iovec {
            iov_base: part.as_ptr().cast_mut().cast(),
            iov_len: part.len(),
        };
        hdr[n].name = to.as_ptr().cast();
        hdr[n].namelen = to.len();
        hdr[n].iov = &raw mut iov[n];
        hdr[n].iovlen = 1;
        hdr[n].datalen = part.len();
        if let Some(m) = &marks {
            hdr[n].control = std::ptr::from_ref(m).cast_mut().cast();
            hdr[n].controllen = size_of::<Marks>() as libc::socklen_t;
        }
        n += 1;
    }
    loop {
        // SAFETY: `n` headers, each pointing at an address, an iovec, data
        // and marks that outlive the call, which only reads them
        let sent = unsafe { send(fd, hdr.as_ptr(), n as libc::c_uint, 0) };
        match sent {
            1.. => return Ok((sent as usize).min(n)),
            0 => return Err(io::ErrorKind::WriteZero.into()),
            _ => {}
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// Whether batches arrive whole on this macOS, tried once
pub fn works(dual_stack: bool) -> bool {
    static WORKS: OnceLock<bool> = OnceLock::new();
    *WORKS.get_or_init(|| match try_all(dual_stack, false) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("sending UDP one datagram at a time: batches do not work here: {e}");
            false
        }
    })
}

/// Whether they do when some go first, tried once
pub fn marks_work(dual_stack: bool) -> bool {
    static WORKS: OnceLock<bool> = OnceLock::new();
    *WORKS.get_or_init(|| {
        works(dual_stack)
            && try_all(dual_stack, true)
                .inspect_err(|e| tracing::warn!("streams do not go first on Wi-Fi: {e}"))
                .is_ok()
    })
}

fn try_all(dual_stack: bool, first: bool) -> io::Result<()> {
    let targets: &[IpAddr] = if dual_stack {
        &[
            IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped()),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ]
    } else {
        &[IpAddr::V4(Ipv4Addr::LOCALHOST)]
    };
    targets.iter().try_for_each(|to| round(*to, first))
}

/// One batch over loopback, checked for content, order and source
fn round(to: IpAddr, first: bool) -> io::Result<()> {
    const SEG: usize = 1300;
    const LEN: usize = 4 * SEG + 77;
    let socket = || -> io::Result<UdpSocket> {
        use socket2::{Domain, Protocol, Socket, Type};
        let domain = if to.is_ipv6() {
            Domain::IPV6
        } else {
            Domain::IPV4
        };
        let s = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
        if to.is_ipv6() {
            s.set_only_v6(false)?;
        }
        s.bind(&SocketAddr::new(to, 0).into())?;
        s.set_nonblocking(true)?;
        Ok(s.into())
    };
    let (tx, rx) = (socket()?, socket()?);
    let state = UdpSocketState::new((&rx).into())?;
    // SAFETY: what this function finds out before anything depends on it
    unsafe { state.set_apple_fast_path() };
    let data: Vec<u8> = (0..LEN).map(|i| (i * 31 % 251) as u8).collect();
    let mut rest = &data[..];
    while !rest.is_empty() {
        let n = send(tx.as_raw_fd(), rx.local_addr()?, rest, SEG, first)?;
        rest = &rest[(n * SEG).min(rest.len())..];
    }
    let from = tx.local_addr()?;
    let (mut got, start) = (Vec::with_capacity(LEN), Instant::now());
    let mut bufs = vec![vec![0u8; 1536]; 8];
    let mut meta = [RecvMeta::default(); 8];
    while got.len() < LEN {
        let r = {
            let mut iov: Vec<IoSliceMut<'_>> =
                bufs.iter_mut().map(|b| IoSliceMut::new(b)).collect();
            state.recv((&rx).into(), &mut iov, &mut meta)
        };
        match r {
            Ok(n) => {
                for (m, b) in meta.iter().zip(&bufs).take(n) {
                    if m.addr.port() != from.port()
                        || m.addr.ip().to_canonical() != to.to_canonical()
                    {
                        return Err(io::Error::other(format!("wrong source {}", m.addr)));
                    }
                    got.extend_from_slice(&b[..m.len.min(b.len())]);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if start.elapsed() > Duration::from_millis(300) {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => return Err(e),
        }
    }
    if got == data {
        Ok(())
    } else {
        Err(io::Error::other("the data arrived changed"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batches_arrive_whole() {
        for to in [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped()),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ] {
            for first in [false, true] {
                round(to, first).unwrap_or_else(|e| panic!("{to}: {e}"));
            }
        }
        assert!(works(true) && marks_work(true));
    }

    #[test]
    fn a_long_batch_is_sent_in_parts() {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let data = vec![7u8; 100 * (BATCH + 3)];
        let n = send(tx.as_raw_fd(), rx.local_addr().unwrap(), &data, 100, false).unwrap();
        assert_eq!(n, BATCH);
    }

    /// The mark is on the datagram as it arrives, on those that go first only
    #[test]
    fn marks_arrive() {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let on: libc::c_int = 1;
        // SAFETY: a plain option of an open socket, as large as said
        let e = unsafe {
            libc::setsockopt(
                rx.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_RECVTOS,
                (&raw const on).cast(),
                4,
            )
        };
        assert_eq!(e, 0);
        let port = rx.local_addr().unwrap().port();
        for (from, to) in [
            ("127.0.0.1:0", IpAddr::V4(Ipv4Addr::LOCALHOST)),
            ("[::]:0", IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped())),
        ] {
            let s = socket2::Socket::new(
                socket2::Domain::for_address(SocketAddr::new(to, 0)),
                socket2::Type::DGRAM,
                None,
            )
            .unwrap();
            if to.is_ipv6() {
                s.set_only_v6(false).unwrap();
            }
            s.bind(&from.parse::<SocketAddr>().unwrap().into()).unwrap();
            for (first, tos) in [(false, 0), (true, 0xa0)] {
                let n = send(
                    s.as_raw_fd(),
                    SocketAddr::new(to, port),
                    &[1; 30],
                    10,
                    first,
                );
                assert_eq!(n.unwrap(), 3);
                for _ in 0..3 {
                    assert_eq!(tos_of_next(&rx), tos, "{to} {first}");
                }
            }
        }
    }

    fn tos_of_next(rx: &UdpSocket) -> u8 {
        let (mut data, mut control) = ([0u8; 64], [0u32; 16]);
        // SAFETY: the header points at buffers that outlive the call, and
        // what it filled in is read as cmsg(3) says
        unsafe {
            let mut iov = libc::iovec {
                iov_base: data.as_mut_ptr().cast(),
                iov_len: data.len(),
            };
            let mut h: libc::msghdr = std::mem::zeroed();
            h.msg_iov = &raw mut iov;
            h.msg_iovlen = 1;
            h.msg_control = control.as_mut_ptr().cast();
            h.msg_controllen = size_of_val(&control) as libc::socklen_t;
            assert_eq!(libc::recvmsg(rx.as_raw_fd(), &raw mut h, 0), 10);
            let c = libc::CMSG_FIRSTHDR(&raw const h);
            assert!(!c.is_null() && (*c).cmsg_type == libc::IP_RECVTOS);
            *libc::CMSG_DATA(c)
        }
    }
}
