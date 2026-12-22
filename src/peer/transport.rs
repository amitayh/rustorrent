use std::io;
use std::net::SocketAddr;
use tokio::io::{AsyncRead, AsyncWrite};

/// A bidirectional byte stream to a peer. Blanket impl: any AsyncRead+AsyncWrite
/// stream (TcpStream, DuplexStream, ...) is a PeerStream automatically.
pub trait PeerStream: AsyncRead + AsyncWrite + Unpin + Send + Sync + std::fmt::Debug {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Sync + std::fmt::Debug> PeerStream for T {}

pub type BoxedStream = Box<dyn PeerStream>;

/// Establishes outbound connections to peers.
/// Note: the connect timeout is applied by the connection task, together with
/// the handshake, so implementations only perform the raw dial.
pub trait PeerConnector: Send + Sync + 'static {
    fn connect(
        &self,
        addr: SocketAddr,
    ) -> impl std::future::Future<Output = io::Result<BoxedStream>> + Send;
}

/// Accepts inbound connections from peers. `&self` matches TcpListener::accept
/// and is usable inside tokio::select!.
pub trait PeerListener: Send + 'static {
    fn accept(
        &self,
    ) -> impl std::future::Future<Output = io::Result<(BoxedStream, SocketAddr)>> + Send;
}

pub struct TcpConnector;

impl PeerConnector for TcpConnector {
    fn connect(
        &self,
        addr: SocketAddr,
    ) -> impl std::future::Future<Output = io::Result<BoxedStream>> + Send {
        async move {
            let stream = tokio::net::TcpStream::connect(addr).await?;
            Ok(Box::new(stream) as BoxedStream)
        }
    }
}

pub struct TcpListenerAdapter(pub tokio::net::TcpListener);

impl PeerListener for TcpListenerAdapter {
    fn accept(
        &self,
    ) -> impl std::future::Future<Output = io::Result<(BoxedStream, SocketAddr)>> + Send {
        async move {
            let (stream, addr) = self.0.accept().await?;
            Ok((Box::new(stream) as BoxedStream, addr))
        }
    }
}
