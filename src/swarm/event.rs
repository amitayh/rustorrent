use std::error::Error;
use std::fmt;
use std::net::SocketAddr;
use std::time::Duration;

use tokio_util::bytes::Bytes;

use crate::geometry::{BlockId, ByteRange, PieceIndex, PieceSet};
use crate::piece_data::PieceData;
use crate::swarm::stats::Stats;

/// One connection to a peer, from the dial or the accept to its end. An id is never
/// reused, so a late event of a closed connection can't be taken for one of the next.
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

/// What a tracker calls us. We only store it, and hand it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackerToken(pub Vec<u8>);

/// An announce to make.
#[derive(Debug, PartialEq, Eq)]
pub struct Announce {
    pub tracker: TrackerId,
    pub event: Option<AnnounceEvent>,
    pub progress: Progress,
    pub token: Option<TrackerToken>,
    /// How long the tracker may take to answer
    pub timeout: Duration,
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

/// A piece could not be written to disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreError {
    pub piece: PieceIndex,
    pub reason: String,
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "failed to store piece {}: {}", self.piece, self.reason)
    }
}

impl Error for StoreError {}

/// What happened.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// The client is ready, and looks for peers from now on
    Started,
    /// A tracker answered a [`Command::Announce`], and asks us to wait for `interval`
    Announced {
        tracker: TrackerId,
        interval: Duration,
        /// `None` means that the one it gave us before is still good
        token: Option<TrackerToken>,
        /// The peers that it knows of
        peers: Vec<SocketAddr>,
    },
    /// A [`Command::Announce`] got no answer that makes sense
    AnnounceFailed(TrackerId),
    /// A [`Command::SearchDht`] is done, whether it found anything or failed
    SearchEnded,
    /// The DHT knows of a peer at this address
    PeerFound(SocketAddr),
    /// A peer dialed us from this address. Answered by [`Command::Accept`] or
    /// [`Command::Refuse`].
    Incoming(SocketAddr),
    /// A [`Command::Dial`] or a [`Command::Accept`] led to a session
    Connected(SessionId),
    /// A [`Command::Dial`] or a [`Command::Accept`] did not lead to a session
    ConnectFailed(SessionId),
    /// A session ended. Nothing about it that arrives later matters.
    Disconnected(SessionId),
    Received(SessionId, FromPeer),
    /// The session has written so many more of the messages from [`Command::Send`], each
    /// of them to its last byte
    Sent(SessionId, usize),
    /// A [`Command::Read`] is done
    BlockRead {
        to: SessionId,
        range: ByteRange,
        data: Bytes,
    },
    /// A [`Command::Read`] failed. `reason` is for the log.
    ReadFailed {
        to: SessionId,
        range: ByteRange,
        reason: String,
    },
    /// A piece from [`Command::Store`] was valid, and is on disk now
    PieceStored(PieceIndex),
    /// A piece from [`Command::Store`] did not match its hash
    PieceCorrupt(PieceIndex),
    /// A piece from [`Command::Store`] is not on disk. The client can't go on after this.
    StoreFailed(StoreError),
    /// The time that [`Swarm::next_wakeup`](super::Swarm::next_wakeup) returned has come.
    ///
    /// The events that are waiting already have to go first. Otherwise, if this is late, it
    /// blames peers whose messages came in time.
    WakeUp,
    /// The client has to end. [`Command::Finish`] says when it can.
    Stop,
}

/// What to do about it.
#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    /// Announce us to a tracker. Answered by [`Event::Announced`] or
    /// [`Event::AnnounceFailed`].
    Announce(Announce),
    /// Announce us on the DHT and look for peers there. Answered by
    /// [`Event::SearchEnded`]. The peers come as [`Event::PeerFound`].
    SearchDht,
    /// Connect to a peer and shake hands, all within `timeout`. Answered by
    /// [`Event::Connected`] or [`Event::ConnectFailed`].
    Dial {
        id: SessionId,
        addr: SocketAddr,
        timeout: Duration,
    },
    /// Shake hands with the peer that has just dialed us. The rest is as in [`Self::Dial`].
    Accept {
        id: SessionId,
        addr: SocketAddr,
        timeout: Duration,
    },
    /// Close the connection of the peer that has just dialed us from this address
    Refuse(SocketAddr),
    /// Send a message to a peer. [`Event::Sent`] says when it is written.
    Send(SessionId, ToPeer),
    /// Read a block that a peer asked for from disk. Answered by [`Event::BlockRead`] or
    /// [`Event::ReadFailed`].
    Read { to: SessionId, range: ByteRange },
    /// Verify a piece and write it to disk. Answered by [`Event::PieceStored`],
    /// [`Event::PieceCorrupt`] or [`Event::StoreFailed`].
    Store { piece: PieceIndex, data: PieceData },
    /// End a connection. [`Event::Disconnected`] follows, as after every session, or
    /// [`Event::ConnectFailed`] if there is no session yet.
    HangUp(SessionId),
    /// End the announces and the search in progress. Each still answers once, right away:
    /// with what it got, or as failed. There can be more announces after this.
    StopDiscovery,
    /// The numbers to show now. Comes at every tick, when the download is complete, and
    /// right before [`Self::Finish`].
    Publish(Stats),
    /// Nothing is left to do, and this is how it went. The last command.
    Finish(Result<(), StoreError>),
}

/// A message from a peer, checked against the torrent.
#[derive(Debug, PartialEq, Eq)]
pub enum FromPeer {
    Choke,
    Unchoke,
    Interested,
    NotInterested,
    Have(PieceIndex),
    Bitfield(PieceSet),
    Block {
        block: BlockId,
        data: Bytes,
    },
    Request(ByteRange),
    Cancel(ByteRange),
    /// Also stands for the messages that we have no use for. They show that the peer is
    /// there.
    KeepAlive,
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
    Block { range: ByteRange, data: Bytes },
    KeepAlive,
}
