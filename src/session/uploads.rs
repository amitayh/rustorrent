use std::collections::VecDeque;
use std::future::pending;
use std::io;
use std::num::NonZeroUsize;
use std::sync::Arc;

use tokio::sync::mpsc::error::SendError;
use tokio::sync::{OwnedSemaphorePermit, mpsc, watch};
use tokio::task::spawn_blocking;
use tokio_util::bytes::Bytes;
use tokio_util::task::AbortOnDropHandle;

use crate::core::RateLimit;
use crate::geometry::ByteRange;
use crate::session::SessionEnd;
use crate::storage::PieceStore;
use crate::swarm::event::{Event, SessionId};

/// What the peer asked us for, up to the moment that we start to send it.
pub enum Uploads {
    /// We ignore what the peer asks for
    WeChoke,
    /// Blocks go out in the order that the peer asked for them: first the ones in
    /// `reading`, then the ones in `waiting`
    WeServe {
        waiting: VecDeque<ByteRange>,
        reading: VecDeque<Reading>,
    },
}

/// A block that waits for the limits on the upload speed, is being read from disk, or
/// was read and is to be sent next.
pub struct Reading {
    range: ByteRange,
    /// Dropping this stops the wait, and a read that has not started yet. One that has
    /// goes on, and its data is dropped at the end. Until then it keeps its permit, so
    /// it still counts as one of the few reads that a session may have.
    data: AbortOnDropHandle<io::Result<(Bytes, OwnedSemaphorePermit)>>,
}

/// What the reader passes on to the writer.
#[derive(Debug)]
pub enum UploadRequest {
    Add(ByteRange),
    Cancel(ByteRange),
}

impl Uploads {
    /// We serve the peer, and it didn't ask for anything yet.
    pub fn serve() -> Self {
        Self::WeServe {
            waiting: VecDeque::new(),
            reading: VecDeque::new(),
        }
    }

    /// The peer asks for `range`. Ignored if it did so before and still waits for
    /// it, or if `max_requests` others are waiting.
    pub fn add(&mut self, range: ByteRange, max_requests: NonZeroUsize) {
        match self {
            Self::WeChoke => (),
            Self::WeServe { waiting, reading } => {
                if waiting.len() < max_requests.get()
                    && !waiting.contains(&range)
                    && reading.iter().all(|reading| reading.range != range)
                {
                    waiting.push_back(range);
                }
            }
        }
    }

    /// The peer doesn't want `range` any more.
    pub fn cancel(&mut self, range: ByteRange) {
        match self {
            Self::WeChoke => (),
            Self::WeServe { waiting, reading } => {
                waiting.retain(|waiting| *waiting != range);
                reading.retain(|reading| reading.range != range);
            }
        }
    }

    /// What to read next, if anything is waiting.
    pub fn next_to_read(&self) -> Option<ByteRange> {
        match self {
            Self::WeChoke => None,
            Self::WeServe { waiting, .. } => waiting.front().copied(),
        }
    }

    /// Starts to read what [`Self::next_to_read`] returns, as soon as `limit` lets it
    /// go. `permit` is given back when the data is no longer in memory, or was taken by
    /// [`Self::next_block`].
    pub fn start_read(
        &mut self,
        store: &Arc<PieceStore>,
        limit: &RateLimit,
        permit: OwnedSemaphorePermit,
    ) {
        match self {
            Self::WeChoke => (),
            Self::WeServe { waiting, reading } => {
                if let Some(range) = waiting.pop_front() {
                    let store = Arc::clone(store);
                    let limit = limit.clone();
                    let read = tokio::spawn(async move {
                        limit.wait_for(range.length()).await;
                        let read = spawn_blocking(move || Ok((store.read(range)?, permit)));
                        AbortOnDropHandle::new(read).await?
                    });
                    let data = AbortOnDropHandle::new(read);
                    reading.push_back(Reading { range, data });
                }
            }
        }
    }

    /// Takes the next block to send, when it is read. Never returns if none is being
    /// read. Dropping this before it returns loses nothing.
    pub async fn next_block(&mut self) -> (ByteRange, io::Result<Bytes>) {
        let reading = match self {
            Self::WeChoke => return pending().await,
            Self::WeServe { reading, .. } => reading,
        };
        let Some(next) = reading.front_mut() else {
            return pending().await;
        };
        let range = next.range;
        // The outer error is a panic
        let read = (&mut next.data).await.unwrap_or_else(|err| Err(err.into()));
        reading.pop_front();
        (range, read.map(|(data, _permit)| data))
    }
}

/// Tells the swarm how much block data was sent, as soon as there is any.
/// `unreported` is what it has not heard of yet, in bytes.
///
/// This is not up to the writer, because it may have to wait for room in `events`.
/// All that is sent meanwhile goes into one event.
pub async fn report(
    id: SessionId,
    unreported: &watch::Sender<usize>,
    events: &mpsc::Sender<Event>,
) -> SessionEnd {
    let mut changes = unreported.subscribe();
    loop {
        let any = changes.wait_for(|bytes| *bytes > 0).await;
        drop(any.expect("we have the sender too"));
        if report_once(id, unreported, events).await.is_err() {
            return SessionEnd::ClientGone;
        }
    }
}

/// Reports what is left when the session ends, if there is any. [`report`] may have
/// been waiting for room in `events` until then, and so does this.
pub async fn report_rest(
    id: SessionId,
    unreported: &watch::Sender<usize>,
    events: &mpsc::Sender<Event>,
) {
    if *unreported.borrow() > 0 {
        // Without a client there is nobody to tell
        let _ = report_once(id, unreported, events).await;
    }
}

/// Dropping this before it returns loses nothing.
async fn report_once(
    id: SessionId,
    unreported: &watch::Sender<usize>,
    events: &mpsc::Sender<Event>,
) -> Result<(), SendError<()>> {
    let permit = events.reserve().await?;
    let bytes = unreported.send_replace(0);
    permit.send(Event::Uploaded { to: id, bytes });
    Ok(())
}
