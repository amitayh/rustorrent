use std::net::SocketAddr;
use std::time::Duration;

use tokio_util::bytes::Bytes;

use crate::geometry::{BlockId, PieceIndex, PieceSet};
use crate::piece_data::PieceData;
use crate::swarm::stats::Stats;

/// One connection to a peer. An id is never reused, so a late event of a closed
/// connection can't be taken for one of the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(u64);

/// Makes every [`SessionId`] of a client, each one once.
#[derive(Debug, Default)]
pub struct SessionIds {
    next: u64,
}

impl SessionIds {
    pub fn next_id(&mut self) -> SessionId {
        let id = SessionId(self.next);
        self.next += 1;
        id
    }
}

/// One of the torrent's trackers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TrackerId(u32);

/// Makes every [`TrackerId`], each one once.
#[derive(Debug, Default)]
pub struct TrackerIds {
    next: u32,
}

impl TrackerIds {
    pub fn next_id(&mut self) -> TrackerId {
        let id = TrackerId(self.next);
        self.next += 1;
        id
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnounceEvent {
    /// The first request to the tracker must include the event key with this value.
    Started,
    /// Must be sent to the tracker if the client is shutting down gracefully.
    Stopped,
}

/// What we tell trackers about how far we are, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub uploaded: u64,
    pub downloaded: u64,
    pub left: u64,
}

impl From<&Stats> for Progress {
    fn from(stats: &Stats) -> Self {
        Self {
            uploaded: stats.upload.bytes,
            downloaded: stats.download.bytes,
            left: stats.left,
        }
    }
}

/// What happened.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// The client is ready, and looks for peers from now on
    Started,
    /// A tracker answered a [`Command::Announce`], and asks us to wait for `interval`
    Announced {
        tracker: TrackerId,
        interval: Duration,
    },
    /// A [`Command::Announce`] got no answer that makes sense
    AnnounceFailed(TrackerId),
    /// A [`Command::SearchDht`] is done, whether it found anything or failed
    SearchEnded,
    /// A peer may be reachable at this address
    PeerFound(SocketAddr),
    /// A [`Command::Dial`] did not lead to a session
    DialFailed(SocketAddr),
    /// A session started, whichever side dialed
    Connected(SessionId, SocketAddr),
    /// A session ended. Nothing about it that arrives later matters.
    Disconnected(SessionId),
    Received(SessionId, FromPeer),
    /// `bytes` of block data were sent to a peer
    Uploaded {
        to: SessionId,
        bytes: usize,
    },
    /// A piece from [`Command::Store`] was valid, and is on disk now
    PieceStored(PieceIndex),
    /// A piece from [`Command::Store`] did not match its hash
    PieceCorrupt(PieceIndex),
    /// Some time passed. Whatever depends on the time waits for the next one of
    /// these: stalls, choking rounds, rates, announcing, searching and dialing again, and
    /// requests to a peer that a limit left idle.
    Tick,
    /// The client stops. All sessions are about to end, and there are no more dials,
    /// announces or searches.
    Stopping,
}

/// What to do about it.
#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    /// Announce us to a tracker. Answered by [`Event::Announced`] or
    /// [`Event::AnnounceFailed`]. The peers that it knows come as [`Event::PeerFound`].
    Announce {
        tracker: TrackerId,
        event: Option<AnnounceEvent>,
        progress: Progress,
    },
    /// Announce us on the DHT and look for peers there. Answered by
    /// [`Event::SearchEnded`]. The peers come as [`Event::PeerFound`].
    SearchDht,
    /// Connect to a peer. Answered by [`Event::Connected`] or [`Event::DialFailed`].
    Dial(SocketAddr),
    Send(SessionId, ToPeer),
    /// Verify a piece and write it to disk. Answered by [`Event::PieceStored`] or
    /// [`Event::PieceCorrupt`].
    Store {
        piece: PieceIndex,
        data: PieceData,
    },
    /// End a session. [`Event::Disconnected`] follows, as after every session.
    HangUp(SessionId),
}

/// A message from a peer, checked against the torrent. The session handles the
/// ones that are missing here itself, such as upload requests.
#[derive(Debug, PartialEq, Eq)]
pub enum FromPeer {
    Choke,
    Unchoke,
    Interested,
    NotInterested,
    Have(PieceIndex),
    Bitfield(PieceSet),
    Block { block: BlockId, data: Bytes },
}

/// A message to a peer.
#[derive(Debug, PartialEq, Eq)]
pub enum ToPeer {
    Choke,
    Unchoke,
    Interested,
    NotInterested,
    Have(PieceIndex),
    Bitfield(PieceSet),
    Request(BlockId),
    Cancel(BlockId),
}
