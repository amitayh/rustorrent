//! How we reach peers, and how they reach us.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

use log::info;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};

/// Makes connections to peers. The rest of the client only sees the byte streams.
///
/// Both ways are in one trait, because some transports use one socket for both.
pub trait Transport: Send + Sync + 'static {
    /// A peer connected, but may not be ready to talk yet.
    ///
    /// If [`Self::complete`] has something to do, make this a type of its own that is not
    /// a byte stream. Only then does the compiler notice when a transport that wraps this
    /// one forgets to call its `complete`.
    type Incoming: Send + 'static;

    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    /// Connects to the peer at `addr`, until both are ready to talk. The caller limits
    /// the time, and drops this when it is up.
    fn dial(&self, addr: SocketAddr) -> impl Future<Output = io::Result<Self::Stream>> + Send;

    /// Waits for the next peer that connects to us. Returns its address too.
    ///
    /// The caller waits for one after the other, with no time limit, and doesn't give
    /// up on one halfway. So this must not wait for anything that the peer has to say:
    /// a silent one would keep all the others out. [`Self::complete`] can wait for it.
    ///
    /// An error is about accepting as such. The caller pauses before it tries again.
    fn accept(&self) -> impl Future<Output = io::Result<(Self::Incoming, SocketAddr)>> + Send;

    /// Does what is left until a peer that connected to us is ready to talk, such as
    /// exchanging keys with it.
    ///
    /// The caller does this for many peers at the same time. It limits the time for
    /// each, and drops this when it is up. An error ends only this connection.
    fn complete(
        &self,
        incoming: Self::Incoming,
    ) -> impl Future<Output = io::Result<Self::Stream>> + Send;
}

pub struct Tcp {
    listener: TcpListener,
}

impl Tcp {
    /// Listens on `port` of all our addresses, IPv6 and IPv4, or only IPv4 on a machine
    /// without IPv6. If it is 0, on a port that is free: [`Self::port`] says which.
    pub async fn bind(port: u16) -> io::Result<Self> {
        let dual_stack = TcpListener::bind((Ipv6Addr::UNSPECIFIED, port)).await;
        let listener = or_ipv4(dual_stack, port).await?;
        Ok(Self { listener })
    }

    /// The port that peers can connect to.
    pub fn port(&self) -> io::Result<u16> {
        Ok(self.listener.local_addr()?.port())
    }
}

/// Listens on IPv4 if `dual_stack` failed, unless that was because `port` is taken. Then
/// IPv4 alone could still work, but peers that use IPv6 would reach someone else.
async fn or_ipv4(dual_stack: io::Result<TcpListener>, port: u16) -> io::Result<TcpListener> {
    match dual_stack {
        Err(err) if err.kind() != io::ErrorKind::AddrInUse => {
            info!("listening on IPv4 only, because IPv6 failed: {err}");
            TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await
        }
        result => result,
    }
}

impl Transport for Tcp {
    type Incoming = TcpStream;
    type Stream = TcpStream;

    async fn dial(&self, addr: SocketAddr) -> io::Result<TcpStream> {
        TcpStream::connect(addr).await
    }

    async fn accept(&self) -> io::Result<(TcpStream, SocketAddr)> {
        let (stream, addr) = self.listener.accept().await?;
        // An IPv4 peer shows up here as `::ffff:1.2.3.4`, but trackers and the DHT
        // call it `1.2.3.4`
        let ipv4 = match addr {
            SocketAddr::V4(_) => None,
            SocketAddr::V6(addr) => addr.ip().to_ipv4_mapped(),
        };
        let addr = ipv4.map_or(addr, |ip| (ip, addr.port()).into());
        Ok((stream, addr))
    }

    async fn complete(&self, incoming: TcpStream) -> io::Result<TcpStream> {
        Ok(incoming)
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    /// Each side has the same address for the side that dials.
    async fn connects_over(loopback: impl Into<SocketAddr>) {
        let ours = Tcp::bind(0).await.unwrap();
        let theirs = Tcp::bind(0).await.unwrap();

        let mut addr = loopback.into();
        addr.set_port(theirs.port().unwrap());
        let mut dialed = ours.dial(addr).await.unwrap();
        let (incoming, from) = theirs.accept().await.unwrap();
        let mut accepted = theirs.complete(incoming).await.unwrap();
        assert_eq!(from, dialed.local_addr().unwrap());

        dialed.write_all(b"ping").await.unwrap();
        let mut received = [0; 4];
        accepted.read_exact(&mut received).await.unwrap();
        assert_eq!(&received, b"ping");
    }

    #[tokio::test]
    async fn connects_over_ipv4() {
        connects_over((Ipv4Addr::LOCALHOST, 0)).await;
    }

    #[tokio::test]
    async fn connects_over_ipv6() {
        connects_over((Ipv6Addr::LOCALHOST, 0)).await;
    }

    #[tokio::test]
    async fn without_ipv6_it_listens_on_ipv4() {
        let no_ipv6 = Err(io::ErrorKind::Unsupported.into());
        let listener = or_ipv4(no_ipv6, 0).await.unwrap();
        assert!(listener.local_addr().unwrap().is_ipv4());
    }

    #[tokio::test]
    async fn a_port_that_is_taken_is_not_tried_again_on_ipv4() {
        let taken = Err(io::ErrorKind::AddrInUse.into());
        let err = or_ipv4(taken, 0).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
    }

    /// Such an address means nothing without its scope id. macOS has one on loopback,
    /// `fe80::1%lo0`, but Linux does not.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn connects_over_a_link_local_address() {
        let ip = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
        connects_over(std::net::SocketAddrV6::new(ip, 0, 0, 1)).await;
    }
}
