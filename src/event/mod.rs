mod handler;
mod watchdog;

use std::net::SocketAddr;

use tokio::time::Instant;

use crate::message::Message;
use crate::peer::stats::PeerTraffic;
use crate::peer::transport::BoxedStream;

pub use handler::*;

/// Events that can occur in the peer system
#[derive(Debug)]
pub enum Event {
    /// Periodic tick to send keep-alive messages to peers
    KeepAliveTicked,
    /// Periodic tick to run the choking algorithm
    ChokeTicked,
    /// Periodic tick to collect peer statistics
    StatsTicked,
    /// Periodic tick to check for idle peers and stalled blocks, with current timestamp
    WatchdogTicked(Instant),
    /// Received a BitTorrent protocol message from a peer
    MessageReceived(SocketAddr, Message),
    /// Received updated statistics for a peer
    StatsUpdated(SocketAddr, PeerTraffic),
    /// A piece was successfully downloaded and verified
    PieceCompleted(usize),
    /// A downloaded piece failed hash verification
    PieceVerificationFailed(usize),
    /// A verified piece could not be written to disk
    StorageFailed(usize, std::io::Error),
    /// Initiate connection to a peer
    ConnectionRequested(SocketAddr),
    /// Accept an incoming connection from a peer
    ConnectionAccepted(SocketAddr, BoxedStream),
    /// A peer connection was terminated
    Disconnected(SocketAddr),
    /// Shut down the entire system
    ShutdownRequested,
}
