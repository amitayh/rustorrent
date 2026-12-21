mod handler;
mod watchdog;

use std::net::SocketAddr;

use tokio::time::Instant;

use crate::message::Message;
use crate::peer::stats::PeerTraffic;
use crate::peer::transport::BoxedStream;

pub use handler::*;

/// Events that can occur in the peer system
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

impl std::fmt::Debug for Event {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::KeepAliveTicked => write!(f, "KeepAliveTicked"),
            Self::ChokeTicked => write!(f, "ChokeTicked"),
            Self::StatsTicked => write!(f, "StatsTicked"),
            Self::WatchdogTicked(instant) => {
                f.debug_tuple("WatchdogTicked").field(instant).finish()
            }
            Self::MessageReceived(addr, msg) => f
                .debug_tuple("MessageReceived")
                .field(addr)
                .field(msg)
                .finish(),
            Self::StatsUpdated(addr, stats) => f
                .debug_tuple("StatsUpdated")
                .field(addr)
                .field(stats)
                .finish(),
            Self::PieceCompleted(piece) => f.debug_tuple("PieceCompleted").field(piece).finish(),
            Self::PieceVerificationFailed(piece) => f
                .debug_tuple("PieceVerificationFailed")
                .field(piece)
                .finish(),
            Self::StorageFailed(piece, err) => f
                .debug_tuple("StorageFailed")
                .field(piece)
                .field(err)
                .finish(),
            Self::ConnectionRequested(addr) => {
                f.debug_tuple("ConnectionRequested").field(addr).finish()
            }
            Self::ConnectionAccepted(addr, _) => {
                write!(f, "ConnectionAccepted({:?}, <stream>)", addr)
            }
            Self::Disconnected(addr) => f.debug_tuple("Disconnected").field(addr).finish(),
            Self::ShutdownRequested => write!(f, "ShutdownRequested"),
        }
    }
}
