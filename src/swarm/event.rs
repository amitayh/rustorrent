use std::net::SocketAddr;

use tokio_util::bytes::Bytes;

use crate::geometry::{BlockId, PieceIndex, PieceSet};
use crate::piece_data::PieceData;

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

/// What happened.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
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
    /// these: stalls, choking rounds, rates, dialing again, and requests to a peer
    /// that a limit left idle.
    Tick,
    /// The client stops. All sessions are about to end, and nobody is dialed any more.
    Stopping,
}

/// What to do about it.
#[derive(Debug, PartialEq, Eq)]
pub enum Command {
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
