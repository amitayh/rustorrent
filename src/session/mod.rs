//! One connection to a peer: translates between the wire and the swarm.

pub mod handshake;
mod reader;
pub mod settings;
#[cfg(test)]
mod tests;
mod writer;

use std::io;
use std::sync::Arc;

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc::{self, UnboundedReceiver};

use crate::geometry::Geometry;
use crate::message::Message;
use crate::storage::PieceStore;
use crate::swarm::event::{Event, SessionId, ToPeer};
use handshake::Handshaken;
use settings::SessionSettings;

/// What every session of a torrent needs.
#[derive(Clone)]
pub struct SessionContext {
    pub geometry: Arc<Geometry>,
    pub store: Arc<PieceStore>,
    pub settings: SessionSettings,
}

/// Why a session ended.
#[derive(Debug)]
pub enum SessionEnd {
    /// The peer closed the connection, maybe halfway through a message
    PeerClosed,
    /// The peer sent nothing for [`SessionSettings::idle_timeout`]
    Idle,
    /// The peer doesn't read what we send. Too much of it is waiting, or the peer
    /// took none of it for [`SessionSettings::idle_timeout`].
    NotReading,
    /// The peer sent a message that can't be about our torrent
    Invalid(Message),
    /// The connection broke, or the peer sent something that is not a message. Over
    /// TCP, a peer that hangs up before it read all we sent can end up here too.
    Io(io::Error),
    /// The client stopped listening to the session, or dropped its end of `to_peer`
    ClientGone,
}

/// Exchanges messages with the peer until something ends the session.
///
/// Every message from the peer that means something to the core goes to `events`,
/// and every message from `to_peer` goes to the peer.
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
    // Both loops are always polled, so one goes on while the other waits: two
    // clients that wait for each other to read would wait forever. The first to
    // end stops the others.
    tokio::select! {
        // The writer comes first. A peer that sends a lot can keep the reader busy
        // for the task's whole turn, and our messages would have to wait.
        biased;
        end = writer::run(id, writing, to_peer, &context) => end,
        end = reader::run(id, reading, &events, &context) => end,
        // The reader would notice only at the peer's next message
        () = events.closed() => SessionEnd::ClientGone,
    }
}
