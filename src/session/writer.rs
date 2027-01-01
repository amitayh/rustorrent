use std::collections::VecDeque;
use std::future::pending;
use std::io;
use std::mem;

use log::debug;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio_util::bytes::BytesMut;
use tokio_util::codec::Encoder;

use crate::geometry::Geometry;
use crate::message::{Message, MessageCodec};
use crate::swarm::event::{Event, SessionId, ToPeer};

/// Sends every message from `to_peer`, and tells `events` how many are written.
/// `unreported` are the ones that are written and not told yet.
///
/// Never returns. When a write fails, most likely the peer hung up. What it sent before
/// that may still wait for room in `events`, such as the last blocks of our download. So
/// the end of the session is up to the reader.
pub async fn run(
    id: SessionId,
    stream: impl AsyncWrite + Unpin,
    to_peer: UnboundedReceiver<ToPeer>,
    events: &mpsc::Sender<Event>,
    unreported: &mut usize,
    geometry: &Geometry,
) -> ! {
    if let Err(err) = send_all(id, stream, to_peer, events, unreported, geometry).await {
        debug!("{id:?} failed to write: {err}");
    }
    pending().await
}

/// Does the work of [`run`], until a write fails.
async fn send_all(
    id: SessionId,
    mut stream: impl AsyncWrite + Unpin,
    mut to_peer: UnboundedReceiver<ToPeer>,
    events: &mpsc::Sender<Event>,
    unreported: &mut usize,
    geometry: &Geometry,
) -> io::Result<()> {
    let mut codec = MessageCodec::new(geometry.max_message_size());
    let mut messages = Vec::new();
    // Encoded messages, without the part that is written already
    let mut unwritten = BytesMut::new();
    // Since the session started
    let mut total_encoded = 0;
    let mut total_written = 0;
    // Where each message in `unwritten` ends, counted like the totals
    let mut ends = VecDeque::new();
    loop {
        tokio::select! {
            // Writing comes first, so that nothing else holds it up
            biased;
            written = stream.write_buf(&mut unwritten), if !unwritten.is_empty() => {
                match written? {
                    0 => return Err(io::ErrorKind::WriteZero.into()),
                    bytes => total_written += bytes as u64,
                }
                while ends.pop_front_if(|end| *end <= total_written).is_some() {
                    *unreported += 1;
                }
                if unwritten.is_empty() {
                    // Streams that wrap another may hold on to what they have until this
                    stream.flush().await?;
                }
            }
            // Takes all that are ready, so that they go out in one write
            1.. = to_peer.recv_many(&mut messages, usize::MAX) => {
                for message in messages.drain(..) {
                    let message = to_wire(message, geometry);
                    if message != Message::KeepAlive {
                        debug!("{id:?} > {message:?}");
                    }
                    total_encoded += message.wire_size() as u64;
                    ends.push_back(total_encoded);
                    codec.encode(message, &mut unwritten)?;
                }
            }
            Ok(permit) = events.reserve(), if *unreported > 0 => {
                permit.send(Event::Sent(id, mem::take(unreported)));
            }
            else => return Ok(()),
        }
    }
}

fn to_wire(message: ToPeer, geometry: &Geometry) -> Message {
    match message {
        ToPeer::Choke => Message::Choke,
        ToPeer::Unchoke => Message::Unchoke,
        ToPeer::Interested => Message::Interested,
        ToPeer::NotInterested => Message::NotInterested,
        ToPeer::Have(piece) => Message::Have(piece.into()),
        ToPeer::Bitfield(pieces) => Message::Bitfield(pieces.into()),
        ToPeer::Request(block) => Message::Request(geometry.wire_range(block)),
        ToPeer::Cancel(block) => Message::Cancel(geometry.wire_range(block)),
        ToPeer::Block { range, data } => Message::Block {
            piece: range.piece().into(),
            offset: range.offset(),
            data,
        },
        ToPeer::KeepAlive => Message::KeepAlive,
    }
}
