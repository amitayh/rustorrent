use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::time::Duration;

use log::Level;
use tokio::time::Instant;

use crate::geometry::PieceSet;
use crate::swarm::config::SwarmConfig;
use crate::swarm::event::{Command, SessionId, ToPeer};
use crate::swarm::outbox::Outbox;
use crate::swarm::rate_limit::RateLimit;
use crate::swarm::stats::RateMeter;
use crate::swarm::uploads::Uploads;

/// What we know about the peer of one session.
pub struct Peer {
    pub addr: SocketAddr,
    pub link: Link,
    /// When its last message arrived, or when it connected
    pub heard_at: Instant,
    pub outbox: Outbox,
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
    pub uploads: Uploads,
    /// Of the block data we sent it
    pub upload: RateMeter,
    /// The limit on what we read for it
    pub upload_limit: RateLimit,
    /// Which of all the reads was the last one for it. 0 if there was none.
    pub last_read: u64,
    /// For the log. The peer could fill it by asking for a block again and again.
    pub failed_read_level: Level,
}

/// Whether the session goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    Open,
    /// We hung up, and the session is about to end. The blocks that the peer had sent
    /// before that still count.
    HungUp,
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
    pub fn new(now: Instant, addr: SocketAddr, has: PieceSet, config: &SwarmConfig) -> Self {
        Self {
            addr,
            link: Link::Open,
            heard_at: now,
            outbox: Outbox::new(now),
            has,
            our_interest: Interest::NotInterested,
            supply: Supply::ChokesUs,
            download: RateMeter::new(config.rate_window),
            download_limit: RateLimit::new(config.downloading.rates.per_peer),
            their_interest: Interest::NotInterested,
            service: Service::WeChoke,
            uploads: Uploads::new(),
            upload: RateMeter::new(config.rate_window),
            upload_limit: RateLimit::new(config.uploading.rates.per_peer),
            last_read: 0,
            failed_read_level: Level::Warn,
        }
    }

    /// Nothing goes to a peer that we hung up on.
    pub fn send(&self, id: SessionId, message: ToPeer, commands: &mut Vec<Command>) {
        match self.link {
            Link::Open => commands.push(Command::Send(id, message)),
            Link::HungUp => {}
        }
    }

    /// Sends the blocks whose turn it is.
    pub fn send_blocks(&mut self, id: SessionId, commands: &mut Vec<Command>) {
        while let Some((range, data)) = self.uploads.next_block() {
            self.send(id, ToPeer::Block { range, data }, commands);
        }
    }

    pub fn service(&self) -> Service {
        self.service
    }

    /// Tells the peer if this is a change.
    pub fn set_our_interest(
        &mut self,
        id: SessionId,
        interest: Interest,
        commands: &mut Vec<Command>,
    ) {
        if self.our_interest == interest {
            return;
        }
        self.our_interest = interest;
        let message = match interest {
            Interest::NotInterested => ToPeer::NotInterested,
            Interest::Interested => ToPeer::Interested,
        };
        self.send(id, message, commands);
    }

    /// Tells the peer if this is a change. When we choke it, what it asked for is dropped.
    pub fn set_service(&mut self, id: SessionId, service: Service, commands: &mut Vec<Command>) {
        if self.service == service {
            return;
        }
        self.service = service;
        let message = match service {
            Service::WeChoke => {
                self.uploads.clear();
                ToPeer::Choke
            }
            Service::WeServe => ToPeer::Unchoke,
        };
        self.send(id, message, commands);
    }

    /// From here on, nothing is sent to the peer, and nothing is read for it.
    pub fn hang_up(&mut self) {
        self.link = Link::HungUp;
        self.service = Service::WeChoke;
        self.uploads.clear();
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
