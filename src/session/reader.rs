use log::debug;
use tokio::io::AsyncRead;
use tokio::sync::mpsc;
use tokio::task::coop::consume_budget;
use tokio::time::timeout;
use tokio_stream::StreamExt;
use tokio_util::codec::FramedRead;

use crate::geometry::Geometry;
use crate::message::{Message, MessageCodec, WireRange};
use crate::session::{SessionContext, SessionEnd};
use crate::swarm::event::{Event, FromPeer, SessionId};

/// Room for several blocks, so that one read takes many at once, rather than a
/// block in several reads
const READ_BUFFER_SIZE: usize = 256 * 1024;

/// Passes on what the peer sends, until it stops making sense or there is no more.
///
/// Waits while `events` is full. The peer then has to wait too.
pub async fn run<R>(
    id: SessionId,
    stream: R,
    events: &mpsc::Sender<Event>,
    context: &SessionContext,
) -> SessionEnd
where
    R: AsyncRead + Unpin,
{
    let geometry = &context.geometry;
    let codec = MessageCodec::new(geometry.max_message_size());
    let mut messages = FramedRead::with_capacity(stream, codec, READ_BUFFER_SIZE);
    loop {
        // The time starts when we are ready for the next message, so waiting for
        // `events` doesn't count
        let message = match timeout(context.settings.idle_timeout, messages.next()).await {
            Ok(Some(Ok(message))) => message,
            Ok(Some(Err(err))) => return SessionEnd::Io(err),
            Ok(None) => return SessionEnd::PeerClosed,
            Err(_) => return SessionEnd::Idle,
        };
        debug!("{id:?} < {message:?}");
        let message = match check(message, geometry) {
            Ok(Some(message)) => message,
            Ok(None) => {
                // Nothing else here gives other tasks a turn while the buffer has
                // more of these, and it has room for very many
                consume_budget().await;
                continue;
            }
            Err(message) => return SessionEnd::Invalid(message),
        };
        if events.send(Event::Received(id, message)).await.is_err() {
            return SessionEnd::ClientGone;
        }
    }
}

/// What `message` says about our torrent. `None` if there is nothing in it for
/// the core, and the message itself if it can't be about our torrent.
fn check(message: Message, geometry: &Geometry) -> Result<Option<FromPeer>, Message> {
    let checked = match message {
        Message::Choke => FromPeer::Choke,
        Message::Unchoke => FromPeer::Unchoke,
        Message::Interested => FromPeer::Interested,
        Message::NotInterested => FromPeer::NotInterested,
        Message::Have(index) => match geometry.piece(index) {
            Some(piece) => FromPeer::Have(piece),
            None => return Err(message),
        },
        Message::Bitfield(bits) => match geometry.piece_set(bits.clone()) {
            Some(pieces) => FromPeer::Bitfield(pieces),
            None => return Err(Message::Bitfield(bits)),
        },
        Message::Block {
            piece,
            offset,
            data,
        } => match geometry.block_at(WireRange::new(piece, offset, data.len())) {
            Some(block) => FromPeer::Block { block, data },
            None => {
                return Err(Message::Block {
                    piece,
                    offset,
                    data,
                });
            }
        },
        // We don't serve uploads yet
        Message::Request(_) | Message::Cancel(_) => return Ok(None),
        // Only shows that the peer is there, which it did by arriving
        Message::KeepAlive => return Ok(None),
        // The port of the peer's DHT node, which we have no use for
        Message::Port(_) => return Ok(None),
    };
    Ok(Some(checked))
}
