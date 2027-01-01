//! One connection to a peer: translates between the wire and the swarm.

pub mod handshake;
mod reader;
#[cfg(test)]
mod tests;
mod writer;

use std::sync::Arc;
use std::{fmt, io};

use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio_util::sync::CancellationToken;

use crate::core::Stream;
use crate::geometry::Geometry;
use crate::message::Message;
use crate::swarm::event::{Event, SessionId, ToPeer};
use handshake::Handshaken;

/// What every session of a torrent needs.
#[derive(Clone)]
pub struct SessionContext {
    pub geometry: Arc<Geometry>,
    /// See [`NetworkConfig`](crate::NetworkConfig::read_buffer_size)
    pub read_buffer_size: usize,
}

/// Why a session ended.
#[derive(Debug)]
pub enum SessionEnd {
    /// The peer closed the connection, maybe halfway through a message
    PeerClosed,
    /// The peer sent a message that can't be about our torrent
    Invalid(Message),
    /// The connection broke, or the peer sent something that is not a message. Over
    /// TCP, a peer that hangs up before it read all we sent can end up here too.
    Io(io::Error),
    /// The client hung up, or stopped listening to the session
    ClientGone,
}

/// For the log
impl fmt::Display for SessionEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PeerClosed => write!(f, "the peer closed the connection"),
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

/// Exchanges messages with the peer until something ends the session, such as `hang_up`.
///
/// Every message from the peer goes to `events`, and every message from `to_peer` goes to
/// the peer. The swarm hears how many of those are written.
///
/// If the swarm has not heard of all that was written, this returns only when there is
/// room for that in `events`, or when nobody listens to them any more.
pub async fn run<S: Stream>(
    id: SessionId,
    peer: Handshaken<S>,
    to_peer: UnboundedReceiver<ToPeer>,
    hang_up: CancellationToken,
    events: mpsc::Sender<Event>,
    context: SessionContext,
) -> SessionEnd {
    let (reading, writing) = tokio::io::split(peer.into_stream());
    // Messages that were written, and that the swarm has not heard of yet
    let mut unreported = 0;
    // Both loops are always polled, so one goes on while the other waits: two clients that
    // wait for each other to read would wait forever.
    let end = tokio::select! {
        // The writer comes first, so that the swarm's last messages still go out if the
        // peer has room for them. The reader comes last. A peer that sends a lot can keep
        // it busy for the task's whole turn, and all that we send would have to wait.
        biased;
        never = writer::run(
            id,
            writing,
            to_peer,
            &events,
            &mut unreported,
            &context.geometry,
        ) => never,
        () = hang_up.cancelled() => SessionEnd::ClientGone,
        // The reader would notice only at the peer's next message
        () = events.closed() => SessionEnd::ClientGone,
        end = reader::run(id, reading, &events, &context) => end,
    };
    // The connection is closed by now. A peer may hang up as soon as it has all it wants,
    // before the swarm heard of that.
    if unreported > 0 {
        // Without a client there is nobody to tell
        let _ = events.send(Event::Sent(id, unreported)).await;
    }
    end
}
