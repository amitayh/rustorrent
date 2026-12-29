use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::time::Duration;

use tokio::time::Instant;

use crate::core::RateLimit;
use crate::geometry::PieceSet;
use crate::swarm::event::ToPeer;
use crate::swarm::stats::RateMeter;

/// What we know about the peer of one session.
pub struct Peer {
    pub addr: SocketAddr,
    /// The pieces it has told us about
    pub has: PieceSet,
    /// What we last told it
    our_interest: Interest,
    pub supply: Supply,
    /// Of the blocks it sent us, if we had asked for them
    pub download: RateMeter,
    /// The limit on what we ask it for
    pub download_limit: RateLimit,
    /// What it last told us
    pub their_interest: Interest,
    /// What we last told it
    service: Service,
    /// Of the block data we sent it
    pub upload: RateMeter,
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
    Serves { pace: Pace, in_flight: InFlight },
}

/// How much we ask of a peer that serves us. The lowest chooses its blocks first:
/// full pace, and then the least recently stalled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Pace {
    /// As many requests at a time as the config allows
    Full,
    /// One request at a time: it stalled, and has delivered nothing since
    Probe {
        /// Its latest stall. The peers that stalled before get their turn first,
        /// so one that is dead can't take every turn of one that has recovered.
        stalled: Instant,
    },
}

/// What we give a peer, whether or not it is interested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    /// Nothing: we ignore its upload requests
    WeChoke,
    /// The blocks it asks for
    WeServe,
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
    pub fn new(
        addr: SocketAddr,
        has: PieceSet,
        rate_window: Duration,
        download_limit: RateLimit,
    ) -> Self {
        Self {
            addr,
            has,
            our_interest: Interest::NotInterested,
            supply: Supply::ChokesUs,
            download: RateMeter::new(rate_window),
            download_limit,
            their_interest: Interest::NotInterested,
            service: Service::WeChoke,
            upload: RateMeter::new(rate_window),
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

    /// Returns the message that tells the peer, if this is a change.
    pub fn set_service(&mut self, service: Service) -> Option<ToPeer> {
        if self.service == service {
            return None;
        }
        self.service = service;
        Some(match service {
            Service::WeChoke => ToPeer::Choke,
            Service::WeServe => ToPeer::Unchoke,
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

    /// How long we have been waiting for a block. `None` if nothing is in flight.
    pub fn waiting(self, now: Instant) -> Option<Duration> {
        match self {
            Self::Nothing => None,
            Self::Blocks { count: _, since } => Some(now - since),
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
