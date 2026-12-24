use std::future::pending;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use log::{Level, debug, log};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::{Receiver, UnboundedReceiver};
use tokio::sync::{Semaphore, watch};
use tokio::task::yield_now;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_util::bytes::{Bytes, BytesMut};
use tokio_util::codec::Encoder;

use crate::geometry::{ByteRange, Geometry};
use crate::message::{Message, MessageCodec};
use crate::session::uploads::{UploadRequest, Uploads};
use crate::session::{SessionContext, SessionEnd};
use crate::swarm::event::{SessionId, ToPeer};

/// The most bytes from the swarm that may wait to be sent to a peer, besides a `Have`
/// for every piece. A peer that reads never gets near this, unless `requests_per_peer`
/// is in the tens of thousands.
const MAX_WAITING_BYTES: usize = 1024 * 1024;

/// The bytes that a `Have` takes on the wire
const HAVE_SIZE: usize = 9;

/// Sends what the swarm and the peer ask for, and keep-alives when that is nothing.
///
/// Keeps taking messages while the peer reads none. So it notices when the client
/// drops the other end of `to_peer`, and what waits is all in one place, where it
/// has a limit: a peer that chokes and unchokes us makes the swarm send it the same
/// requests again and again.
///
/// Adds the block data that it sent to `unreported`, in bytes.
pub async fn run<W>(
    id: SessionId,
    stream: W,
    mut to_peer: UnboundedReceiver<ToPeer>,
    upload_requests: Receiver<UploadRequest>,
    unreported: &watch::Sender<usize>,
    context: &SessionContext,
) -> SessionEnd
where
    W: AsyncWrite + Unpin,
{
    let outbox = Outbox::new(stream, &context.geometry);
    let sent = send_all(
        id,
        outbox,
        &mut to_peer,
        upload_requests,
        unreported,
        context,
    )
    .await;
    match sent {
        Ok(end) => end,
        Err(err) => {
            debug!("{id:?} failed to write: {err}");
            leave_to_reader(err, to_peer, context.settings.idle_timeout).await
        }
    }
}

/// Does the work of [`run`], until a write fails.
async fn send_all<W>(
    id: SessionId,
    mut outbox: Outbox<W>,
    to_peer: &mut UnboundedReceiver<ToPeer>,
    mut upload_requests: Receiver<UploadRequest>,
    unreported: &watch::Sender<usize>,
    context: &SessionContext,
) -> io::Result<SessionEnd>
where
    W: AsyncWrite + Unpin,
{
    let SessionContext {
        geometry,
        store,
        settings,
    } = context;
    let max_waiting_bytes = MAX_WAITING_BYTES + HAVE_SIZE * geometry.total_pieces();
    let mut messages = Vec::new();
    let mut uploads = Uploads::WeChoke;
    // The peer knows that we have these pieces
    let mut announced = geometry.no_pieces();
    let max_reads = settings.reads_ahead.get().min(Semaphore::MAX_PERMITS);
    let reads = Arc::new(Semaphore::new(max_reads));
    let mut failed_read_level = Level::Warn;
    loop {
        let deadline = match outbox.progress {
            Progress::Quiet { since } => since.checked_add(settings.keep_alive_interval),
            Progress::Sending { since } => since.checked_add(settings.idle_timeout),
        };
        tokio::select! {
            // Sending comes first, so that the swarm's last messages still go out
            // if the peer has room for them
            biased;
            sent = outbox.send() => {
                if let Some(range) = sent? {
                    unreported.send_modify(|bytes| *bytes += range.length());
                    // As long as the peer has room and blocks are ready, nothing here
                    // waits. The reader needs a turn too: the peer may have cancelled.
                    yield_now().await;
                }
            }
            // Takes all that are ready, so that they go out in one write
            count = to_peer.recv_many(&mut messages, usize::MAX) => {
                if count == 0 {
                    return Ok(SessionEnd::ClientGone);
                }
                for message in messages.drain(..) {
                    match &message {
                        ToPeer::Choke => uploads = Uploads::WeChoke,
                        ToPeer::Unchoke => {
                            if let Uploads::WeChoke = uploads {
                                // The peer sent these while we choked it
                                while upload_requests.try_recv().is_ok() {}
                                uploads = Uploads::serve();
                            }
                        }
                        ToPeer::Have(piece) => {
                            announced.insert(*piece);
                        }
                        ToPeer::Bitfield(pieces) => {
                            for piece in pieces.iter() {
                                announced.insert(piece);
                            }
                        }
                        ToPeer::Interested
                        | ToPeer::NotInterested
                        | ToPeer::Request(_)
                        | ToPeer::Cancel(_) => (),
                    }
                    let message = to_wire(message, geometry);
                    debug!("{id:?} > {message:?}");
                    outbox.push(message);
                }
                if outbox.waiting_bytes() > max_waiting_bytes {
                    return Ok(SessionEnd::NotReading);
                }
            }
            Some(request) = upload_requests.recv() => match request {
                UploadRequest::Add(range) => {
                    if announced.contains(range.piece()) && outbox.block() != Some(range) {
                        uploads.add(range, settings.max_upload_requests);
                    }
                }
                UploadRequest::Cancel(range) => uploads.cancel(range),
            },
            permit = Arc::clone(&reads).acquire_owned(), if uploads.next_to_read().is_some() => {
                uploads.start_read(store, permit.expect("nobody closes the semaphore"));
            }
            // One at a time, and only after looking at all of the above: what is in
            // the outbox can't be taken back when we choke the peer or it cancels
            (range, data) = uploads.next_block(),
                if matches!(outbox.progress, Progress::Quiet { .. }) => match data {
                Ok(data) => {
                    debug!("{id:?} > {range:?}");
                    outbox.push_block(range, data);
                }
                Err(err) => {
                    log!(failed_read_level, "{id:?} can't upload {range:?}: {err}");
                    // The peer could fill the log by asking again and again
                    failed_read_level = Level::Debug;
                }
            },
            () = reached(deadline) => match outbox.progress {
                Progress::Quiet { .. } => outbox.push(Message::KeepAlive),
                Progress::Sending { .. } => return Ok(SessionEnd::NotReading),
            }
        }
    }
}

/// Returns at `deadline`. Never returns if there is none, because it was too far away
/// for an [`Instant`], as with `Duration::MAX`.
async fn reached(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => pending().await,
    }
}

/// Waits for the reader to end the session, after a write failed with `err`.
///
/// Most likely the peer hung up. What it sent before that may still wait for
/// room in the client's queue, such as the last blocks of our download. The reader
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
    /// The block in `unwritten`, if there is one
    block: Option<UnwrittenBlock>,
    progress: Progress,
}

struct UnwrittenBlock {
    range: ByteRange,
    /// The block ends after this many bytes of [`Outbox::unwritten`]
    left: usize,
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
            block: None,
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

    /// Adds a block after the messages that are not sent yet. None of them may be a
    /// block.
    fn push_block(&mut self, range: ByteRange, data: Bytes) {
        self.push(Message::Block {
            piece: range.piece().into(),
            offset: range.offset(),
            data,
        });
        self.block = Some(UnwrittenBlock {
            range,
            left: self.unwritten.len(),
        });
    }

    /// The block that is not all sent yet, if there is one.
    fn block(&self) -> Option<ByteRange> {
        self.block.as_ref().map(|block| block.range)
    }

    /// How many bytes wait to be sent after the block, or in all if there is none.
    fn waiting_bytes(&self) -> usize {
        self.unwritten.len() - self.block.as_ref().map_or(0, |block| block.left)
    }

    /// Gets some more of the messages sent. Returns after each bit of progress,
    /// and never if everything is sent. Dropping this before it returns loses
    /// nothing.
    ///
    /// Returns the block if this sent the last of it.
    async fn send(&mut self) -> io::Result<Option<ByteRange>> {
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
            if let Some(block) = &mut self.block {
                block.left = block.left.saturating_sub(written);
                if block.left == 0 {
                    return Ok(self.block.take().map(|block| block.range));
                }
            }
        }
        Ok(None)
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
