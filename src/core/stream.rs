use tokio::io::{AsyncRead, AsyncWrite};

/// A connection to a peer, such as a TCP connection. Everything that can be one is one.
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static {}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> Stream for S {}
