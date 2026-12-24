use std::future::pending;
use std::io;
use std::time::Duration;

use log::debug;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_util::bytes::BytesMut;
use tokio_util::codec::Encoder;

use crate::geometry::Geometry;
use crate::message::{Message, MessageCodec};
use crate::session::{SessionContext, SessionEnd};
use crate::swarm::event::{SessionId, ToPeer};

/// The most bytes that may wait to be sent to a peer, besides a `Have` for every
/// piece. A peer that reads never gets near this.
const MAX_WAITING: usize = 1024 * 1024;

/// The bytes that a `Have` takes on the wire
const HAVE_SIZE: usize = 9;

/// Sends what the core asks for, and keep-alives when that is nothing.
///
/// Keeps taking messages while the peer reads none. So it notices when the core
/// drops the other end of `to_peer`, and what waits is all in one place, where it
/// has a limit: a peer that chokes and unchokes us makes the core send it the same
/// requests again and again.
pub async fn run<W>(
    id: SessionId,
    stream: W,
    mut to_peer: UnboundedReceiver<ToPeer>,
    context: &SessionContext,
) -> SessionEnd
where
    W: AsyncWrite + Unpin,
{
    let settings = &context.settings;
    let max_waiting = MAX_WAITING + HAVE_SIZE * context.geometry.total_pieces();
    let mut outbox = Outbox::new(stream, &context.geometry);
    let mut messages = Vec::new();
    loop {
        let deadline = match outbox.progress {
            Progress::Quiet { since } => since + settings.keep_alive_interval,
            Progress::Sending { since } => since + settings.idle_timeout,
        };
        tokio::select! {
            // Sending comes first, so that the core's last messages still go out
            // if the peer has room for them
            biased;
            sent = outbox.send() => {
                if let Err(err) = sent {
                    debug!("{id:?} failed to write: {err}");
                    return leave_to_reader(err, to_peer, settings.idle_timeout).await;
                }
            }
            // Takes all that are ready, so that they go out in one write
            count = to_peer.recv_many(&mut messages, usize::MAX) => {
                if count == 0 {
                    return SessionEnd::ClientGone;
                }
                for message in messages.drain(..) {
                    let message = to_wire(message, &context.geometry);
                    debug!("{id:?} > {message:?}");
                    outbox.push(message);
                }
                if outbox.unwritten.len() > max_waiting {
                    return SessionEnd::NotReading;
                }
            }
            () = sleep_until(deadline) => match outbox.progress {
                Progress::Quiet { .. } => outbox.push(Message::KeepAlive),
                Progress::Sending { .. } => return SessionEnd::NotReading,
            }
        }
    }
}

/// Waits for the reader to end the session, after a write failed with `err`.
///
/// Most likely the peer hung up. What it sent before that may still wait for
/// room in the core's queue, such as the last blocks of our download. The reader
/// ends the session after passing those on. If it finds nothing wrong with the
/// connection for as long as `limit`, `err` ends the session.
async fn leave_to_reader(
    err: io::Error,
    mut to_peer: UnboundedReceiver<ToPeer>,
    limit: Duration,
) -> SessionEnd {
    let client_gone = async { while to_peer.recv().await.is_some() {} };
    match timeout(limit, client_gone).await {
        Ok(()) => SessionEnd::ClientGone,
        Err(_) => SessionEnd::Io(err),
    }
}

/// Messages on their way to the peer.
struct Outbox<W> {
    stream: W,
    codec: MessageCodec,
    /// Encoded messages, without the part that is written already
    unwritten: BytesMut,
    progress: Progress,
}

enum Progress {
    /// Everything is sent, the last of it at this time. Or nothing was sent yet,
    /// and the session started then.
    Quiet { since: Instant },
    /// Something is not sent yet, and the peer has taken none of it since then
    Sending { since: Instant },
}

impl<W: AsyncWrite + Unpin> Outbox<W> {
    fn new(stream: W, geometry: &Geometry) -> Self {
        Self {
            stream,
            codec: MessageCodec::new(geometry.max_message_size()),
            unwritten: BytesMut::new(),
            progress: Progress::Quiet {
                since: Instant::now(),
            },
        }
    }

    /// Adds a message after the ones that are not sent yet.
    fn push(&mut self, message: Message) {
        self.codec
            .encode(message, &mut self.unwritten)
            .expect("encoding a message doesn't fail");
        match self.progress {
            Progress::Quiet { .. } => {
                self.progress = Progress::Sending {
                    since: Instant::now(),
                };
            }
            // The peer doesn't get more time because we have more to send
            Progress::Sending { .. } => (),
        }
    }

    /// Gets some more of the messages sent. Returns after each bit of progress,
    /// and never if everything is sent. Dropping this before it returns loses
    /// nothing.
    async fn send(&mut self) -> io::Result<()> {
        match self.progress {
            Progress::Quiet { .. } => return pending().await,
            Progress::Sending { .. } => (),
        }
        if self.unwritten.is_empty() {
            // Streams that wrap another may hold on to what they have until this
            self.stream.flush().await?;
            self.progress = Progress::Quiet {
                since: Instant::now(),
            };
        } else {
            let written = self.stream.write_buf(&mut self.unwritten).await?;
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            self.progress = Progress::Sending {
                since: Instant::now(),
            };
        }
        Ok(())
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
    }
}
