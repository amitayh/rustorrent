//! One connection to a peer: translates between the wire and the swarm.

pub mod config;
pub mod handshake;
mod reader;
#[cfg(test)]
mod tests;
mod uploads;
mod writer;

use std::sync::Arc;
use std::{fmt, io};

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio::sync::{Semaphore, watch};

use crate::core::{MaxRate, RateLimit};
use crate::geometry::Geometry;
use crate::message::Message;
use crate::storage::PieceStore;
use crate::swarm::event::{Event, SessionId, ToPeer};
use config::SessionConfig;
use handshake::Handshaken;

/// What every session of a torrent needs.
#[derive(Clone)]
pub struct SessionContext {
    pub geometry: Arc<Geometry>,
    pub store: Arc<PieceStore>,
    pub config: SessionConfig,
    /// The limit on the block data that all sessions send. Each of them has a sublimit of it.
    pub upload_limit: RateLimit,
    pub upload_rate_per_peer: MaxRate,
}

/// Why a session ended.
#[derive(Debug)]
pub enum SessionEnd {
    /// The peer closed the connection, maybe halfway through a message
    PeerClosed,
    /// The peer sent nothing for [`SessionConfig::idle_timeout`]
    Idle,
    /// The peer doesn't read what we send. Too much of it is waiting, or the peer
    /// took none of it for [`SessionConfig::idle_timeout`].
    NotReading,
    /// The peer sent a message that can't be about our torrent
    Invalid(Message),
    /// The connection broke, or the peer sent something that is not a message. Over
    /// TCP, a peer that hangs up before it read all we sent can end up here too.
    Io(io::Error),
    /// The client stopped listening to the session, or dropped its end of `to_peer`
    ClientGone,
}

/// For the log
impl fmt::Display for SessionEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PeerClosed => write!(f, "the peer closed the connection"),
            Self::Idle => write!(f, "the peer was silent for too long"),
            Self::NotReading => write!(f, "the peer doesn't read what we send"),
            Self::Invalid(message) => {
                write!(
                    f,
                    "the peer sent {message:?}, which can't be about the torrent"
                )
            }
            Self::Io(err) => write!(f, "{err}"),
            Self::ClientGone => write!(f, "we closed the connection"),
        }
    }
}

/// Exchanges messages with the peer until something ends the session.
///
/// Every message from the peer that means something to the swarm goes to `events`,
/// and every message from `to_peer` goes to the peer. Once the swarm unchokes the peer,
/// it can ask for blocks of the pieces that the swarm announced to it. The session
/// sends those by itself, and tells the swarm how much that was.
///
/// If the swarm has not heard of all that was sent, this returns only when there is room
/// for that in `events`, or when nobody listens to them any more.
pub async fn run<S>(
    id: SessionId,
    peer: Handshaken<S>,
    to_peer: UnboundedReceiver<ToPeer>,
    events: mpsc::Sender<Event>,
    context: SessionContext,
) -> SessionEnd
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let (reading, writing) = tokio::io::split(peer.into_stream());
    // A channel can't have more room than this
    let max_requests = context.config.max_upload_requests.get();
    let (upload_requests, to_writer) = mpsc::channel(max_requests.min(Semaphore::MAX_PERMITS));
    // Bytes of block data that were sent, and that the swarm has not heard of yet
    let unreported = watch::Sender::new(0);
    // All loops are always polled, so one goes on while another waits: two
    // clients that wait for each other to read would wait forever. The first to
    // end stops the others.
    let end = tokio::select! {
        // The reader comes last. A peer that sends a lot can keep it busy for the
        // task's whole turn, and all that we send would have to wait.
        biased;
        end = writer::run(id, writing, to_peer, to_writer, &unreported, &context) => end,
        end = uploads::report(id, &unreported, &events) => end,
        // The reader would notice only at the peer's next message
        () = events.closed() => SessionEnd::ClientGone,
        end = reader::run(id, reading, &upload_requests, &events, &context) => end,
    };
    // The connection is closed by now. A peer may hang up as soon as it has all it
    // wants, before the swarm heard of that.
    uploads::report_rest(id, &unreported, &events).await;
    end
}
