use tokio::time::Instant;

use crate::swarm::config::SwarmConfig;
use crate::swarm::customer::{Customer, Service};
use crate::swarm::event::{Command, SessionId, ToPeer};
use crate::swarm::outbox::Outbox;
use crate::swarm::rate_limit::RateLimit;
use crate::swarm::stats::RateMeter;

/// What we know about the peer of one session.
pub struct Peer {
    pub link: Link,
    /// When its last message arrived, or when it connected
    pub heard_at: Instant,
    pub outbox: Outbox,
    /// What we last told it
    our_interest: Interest,
    pub supply: Supply,
    /// Of the blocks it sent us, if we had asked for them
    pub download_rate: RateMeter,
    /// The limit on what we ask it for
    pub download_limit: RateLimit,
    pub customer: Customer,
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
    Serves { pace: Pace },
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

impl Peer {
    /// A peer that just connected.
    pub fn new(now: Instant, config: &SwarmConfig) -> Self {
        Self {
            link: Link::Open,
            heard_at: now,
            outbox: Outbox::new(now),
            our_interest: Interest::NotInterested,
            supply: Supply::ChokesUs,
            download_rate: RateMeter::new(config.rate_window),
            download_limit: RateLimit::new(config.downloading.rates.per_peer),
            customer: Customer::new(config),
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
        while let Some((range, data)) = self.customer.uploads.next_block() {
            self.send(id, ToPeer::Block { range, data }, commands);
        }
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
        if self.customer.service() == service {
            return;
        }
        let message = match service {
            Service::WeChoke => {
                self.customer.choke();
                ToPeer::Choke
            }
            Service::WeServe => {
                self.customer.serve();
                ToPeer::Unchoke
            }
        };
        self.send(id, message, commands);
    }

    /// From here on, nothing is sent to the peer, and nothing is read for it.
    pub fn hang_up(&mut self) {
        self.link = Link::HungUp;
        self.customer.choke();
    }
}
