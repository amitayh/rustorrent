use std::net::SocketAddr;
use std::num::NonZeroUsize;

use tokio::time::Instant;

use crate::geometry::PieceSet;
use crate::swarm::event::ToPeer;

/// What we know about the peer of one session.
pub struct Peer {
    pub addr: SocketAddr,
    /// The pieces it has told us about
    pub has: PieceSet,
    /// What we last told it
    our_interest: Interest,
    pub supply: Supply,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interest {
    NotInterested,
    Interested,
}

/// What a peer gives us.
pub enum Supply {
    /// Nothing: it ignores our requests, and has dropped the ones it had
    ChokesUs,
    /// The blocks we ask for
    Serves { in_flight: InFlight },
}

/// The requests a peer has not answered yet. `PieceStates` knows for which
/// blocks they are, and this has to agree with it on how many.
#[derive(Debug, Clone, Copy)]
pub enum InFlight {
    Nothing,
    Blocks {
        count: NonZeroUsize,
        /// Its last delivery, or our first request if that was later
        since: Instant,
    },
}

impl Peer {
    /// A peer that just connected. `has` is empty: it tells us later.
    pub fn new(addr: SocketAddr, has: PieceSet) -> Self {
        Self {
            addr,
            has,
            our_interest: Interest::NotInterested,
            supply: Supply::ChokesUs,
        }
    }

    /// Returns the message that tells the peer, if this is a change.
    pub fn set_our_interest(&mut self, interest: Interest) -> Option<ToPeer> {
        if self.our_interest == interest {
            return None;
        }
        self.our_interest = interest;
        Some(match interest {
            Interest::NotInterested => ToPeer::NotInterested,
            Interest::Interested => ToPeer::Interested,
        })
    }
}

impl InFlight {
    pub fn count(self) -> usize {
        match self {
            Self::Nothing => 0,
            Self::Blocks { count, since: _ } => count.get(),
        }
    }

    /// We asked the peer for `blocks` more.
    pub fn requested(&mut self, blocks: usize, now: Instant) {
        let since = match *self {
            Self::Nothing => now,
            Self::Blocks { count: _, since } => since,
        };
        *self = Self::new(self.count() + blocks, since);
    }

    /// The peer sent one of the blocks.
    ///
    /// # Panics
    /// If it was not asked for any.
    pub fn delivered(&mut self, now: Instant) {
        match *self {
            Self::Nothing => panic!("a block arrived from a peer with nothing in flight"),
            Self::Blocks { count, since: _ } => *self = Self::new(count.get() - 1, now),
        }
    }

    /// We no longer want one of the blocks. That says nothing about the peer's
    /// speed, so `since` stays.
    ///
    /// # Panics
    /// If it was not asked for any.
    pub fn cancelled(&mut self) {
        match *self {
            Self::Nothing => panic!("a request was cancelled at a peer with nothing in flight"),
            Self::Blocks { count, since } => *self = Self::new(count.get() - 1, since),
        }
    }

    fn new(count: usize, since: Instant) -> Self {
        match NonZeroUsize::new(count) {
            None => Self::Nothing,
            Some(count) => Self::Blocks { count, since },
        }
    }
}
