use log::debug;
use tokio::io::AsyncRead;
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tokio_util::codec::FramedRead;

use crate::geometry::Geometry;
use crate::message::{Message, MessageCodec, WireRange};
use crate::session::{SessionContext, SessionEnd};
use crate::swarm::event::{Event, FromPeer, SessionId};

/// Passes on what the peer sends, until it stops making sense or there is no more.
///
/// Waits while `events` is full, and then the peer has to wait too.
pub async fn run(
    id: SessionId,
    stream: impl AsyncRead + Unpin,
    events: &mpsc::Sender<Event>,
    context: &SessionContext,
) -> SessionEnd {
    let geometry = &context.geometry;
    let codec = MessageCodec::new(geometry.max_message_size());
    let mut messages = FramedRead::with_capacity(stream, codec, context.read_buffer_size);
    loop {
        let message = match messages.next().await {
            Some(Ok(message)) => message,
            Some(Err(err)) => return SessionEnd::Io(err),
            None => return SessionEnd::PeerClosed,
        };
        debug!("{id:?} < {message:?}");
        let message = match check(message, geometry) {
            Ok(message) => message,
            Err(message) => return SessionEnd::Invalid(message),
        };
        if events.send(Event::Received(id, message)).await.is_err() {
            return SessionEnd::ClientGone;
        }
    }
}

/// What `message` says about our torrent, or the message itself if it can't be
/// about our torrent.
fn check(message: Message, geometry: &Geometry) -> Result<FromPeer, Message> {
    Ok(match message {
        Message::KeepAlive => FromPeer::KeepAlive,
        Message::Choke => FromPeer::Choke,
        Message::Unchoke => FromPeer::Unchoke,
        Message::Interested => FromPeer::Interested,
        Message::NotInterested => FromPeer::NotInterested,
        Message::Have(index) => match geometry.piece(index as usize) {
            Some(piece) => FromPeer::Have(piece),
            None => return Err(message),
        },
        Message::Bitfield(bits) => {
            FromPeer::Bitfield(geometry.piece_set(bits).map_err(Message::Bitfield)?)
        }
        // The length of a whole message is a `u32`, so that of its data fits
        Message::Block {
            piece,
            offset,
            data,
        } => match geometry.block_at(WireRange::new(piece, offset, data.len() as u32)) {
            Some(block) => FromPeer::Block { block, data },
            None => {
                return Err(Message::Block {
                    piece,
                    offset,
                    data,
                });
            }
        },
        // One that we can't serve is no reason to hang up: the peer may still have
        // blocks for us
        Message::Request(range) => geometry
            .check_range(range)
            .map_or(FromPeer::KeepAlive, FromPeer::Request),
        Message::Cancel(range) => geometry
            .check_range(range)
            .map_or(FromPeer::KeepAlive, FromPeer::Cancel),
        // The port of the peer's DHT node, which we have no use for
        Message::Port(_) => FromPeer::KeepAlive,
    })
}
