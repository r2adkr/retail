use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use socket2::{Domain, Protocol, Socket, Type};

fn socket(addr: SocketAddr, ty: Type, proto: Protocol) -> io::Result<Socket> {
    let sock = Socket::new(Domain::for_address(addr), ty, Some(proto))?;
    // Serve IPv4 on `[::]` too, which Windows unlike Linux defaults to IPv6 only
    if addr.is_ipv6() && addr.ip().is_unspecified() {
        sock.set_only_v6(false)?;
    }
    sock.set_nonblocking(true)?;
    Ok(sock)
}

/// macOS and Windows let a socket on `[::]` share a port that a program holds for IPv4
/// (Tailscale, a web server), and that program then gets the IPv4 traffic.
/// An IPv4 bind of our own finds the holder.
fn ipv4_twin(addr: SocketAddr) -> Option<SocketAddr> {
    (cfg!(any(target_os = "macos", windows))
        && addr.is_ipv6()
        && addr.ip().is_unspecified()
        && addr.port() != 0)
        .then(|| SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, addr.port())))
}

pub fn bind_udp(addr: SocketAddr) -> io::Result<std::net::UdpSocket> {
    if let Some(v4) = ipv4_twin(addr) {
        drop(std::net::UdpSocket::bind(v4)?);
    }
    let sock = socket(addr, Type::DGRAM, Protocol::UDP)?;
    sock.bind(&addr.into())?;
    Ok(sock.into())
}

pub fn bind_tcp(addr: SocketAddr) -> io::Result<std::net::TcpListener> {
    if let Some(v4) = ipv4_twin(addr) {
        drop(std::net::TcpListener::bind(v4)?);
    }
    let sock = socket(addr, Type::STREAM, Protocol::TCP)?;
    // On Windows this would share the port with whoever has it; elsewhere it
    // only skips the wait after a restart
    if !cfg!(windows) {
        sock.set_reuse_address(true)?;
    }
    sock.bind(&addr.into())?;
    sock.listen(1024)?;
    Ok(sock.into())
}

/// Has the system ask whether the other end is still there once a connection
/// has been silent for `idle`. One that went away without a word (asleep, on
/// another network) otherwise keeps its connection and buffers here for good.
pub fn keepalive(sock: &tokio::net::TcpStream, idle: Duration) {
    let ka = socket2::TcpKeepalive::new()
        .with_time(idle)
        .with_interval(idle / 4);
    if let Err(e) = socket2::SockRef::from(sock).set_tcp_keepalive(&ka) {
        tracing::debug!("TCP keepalive: {e}");
    }
}

/// An address, or for IPv6 its /64: one subscriber has a whole /64 to pick
/// addresses from, so per-source limits count it once
pub(crate) fn same_network(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip.to_canonical() {
        std::net::IpAddr::V6(v6) => std::net::IpAddr::V6(std::net::Ipv6Addr::from(
            u128::from(v6) & !((1u128 << 64) - 1),
        )),
        v4 => v4,
    }
}

/// An address, or for IPv6 its /48: as much as one customer of a hosting
/// company or an office usually has, so 65536 of the above
pub(crate) fn same_site(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip.to_canonical() {
        std::net::IpAddr::V6(v6) => std::net::IpAddr::V6(std::net::Ipv6Addr::from(
            u128::from(v6) & !((1u128 << 80) - 1),
        )),
        v4 => v4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn keepalive_is_turned_on() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let s = tokio::net::TcpStream::connect(l.local_addr().unwrap())
            .await
            .unwrap();
        assert!(!socket2::SockRef::from(&s).keepalive().unwrap());
        keepalive(&s, Duration::from_secs(60));
        assert!(socket2::SockRef::from(&s).keepalive().unwrap());
    }

    /// A port held for IPv4 alone is taken, also where the system would let
    /// `[::]` share it
    #[test]
    fn a_port_held_for_ipv4_is_not_shared() {
        let any = |port| SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, port));
        let udp = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        let port = udp.local_addr().unwrap().port();
        assert!(bind_udp(any(port)).is_err());
        assert!(!crate::udp_port_free(port));
        drop(udp);
        assert!(bind_udp(any(port)).is_ok());

        let tcp = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let port = tcp.local_addr().unwrap().port();
        assert!(bind_tcp(any(port)).is_err());
        drop(tcp);
        assert!(bind_tcp(any(port)).is_ok());
    }
}
