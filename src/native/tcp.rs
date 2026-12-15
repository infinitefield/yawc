use std::{
    io,
    net::{IpAddr, SocketAddr},
};
use tokio::net::{lookup_host, TcpSocket, TcpStream, ToSocketAddrs};

/// Opens a TCP connection to `target`, from a socket bound to `local_address` when one is set.
///
/// Without a local address this is `TcpStream::connect`. With one, the target is resolved
/// and each IPv4 or IPv6 address matching the local address's kind is tried in turn from a
/// freshly bound socket; a socket bound to one kind cannot reach the other, so those are
/// skipped.
pub(super) async fn connect_tcp(
    local_address: Option<IpAddr>,
    target: impl ToSocketAddrs,
) -> io::Result<TcpStream> {
    let Some(local) = local_address else {
        return TcpStream::connect(target).await;
    };

    let mut error = io::Error::new(
        io::ErrorKind::AddrNotAvailable,
        "no address of the local address's kind",
    );
    for remote in lookup_host(target)
        .await?
        .filter(|remote| remote.is_ipv4() == local.is_ipv4())
    {
        let socket = if local.is_ipv4() {
            TcpSocket::new_v4()
        } else {
            TcpSocket::new_v6()
        }?;
        socket.bind(SocketAddr::new(local, 0))?;
        match socket.connect(remote).await {
            Ok(stream) => return Ok(stream),
            Err(err) => error = err,
        }
    }
    Err(error)
}
