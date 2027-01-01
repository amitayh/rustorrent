//! The sessions with peers: what the swarm sends them, and when it hangs up.

use std::collections::BTreeMap;
use std::time::Duration;

use log::info;
use tokio::time::Instant;

use super::config::ConnectConfig;
use super::event::{Command, SessionId, ToPeer};
use super::outbox::Silence;
use super::peer::{Link, Peer};

/// The sessions that have not ended.
pub struct Peers {
    sessions: BTreeMap<SessionId, Peer>,
    idle_timeout: Duration,
    keep_alive_interval: Duration,
    /// The most messages that may wait for one peer
    max_waiting: usize,
}

impl Peers {
    /// `total_pieces` counts, because a peer may hear of every piece.
    pub fn new(config: &ConnectConfig, total_pieces: usize) -> Self {
        let max_waiting = config.max_unsent_messages.get();
        Self {
            sessions: BTreeMap::new(),
            idle_timeout: config.idle_timeout,
            keep_alive_interval: config.keep_alive_interval,
            max_waiting: max_waiting.saturating_add(total_pieces),
        }
    }

    pub fn insert(&mut self, id: SessionId, peer: Peer) {
        self.sessions.insert(id, peer);
    }

    pub fn remove(&mut self, id: SessionId) -> Option<Peer> {
        self.sessions.remove(&id)
    }

    /// For a session that an event names. It may have ended.
    pub fn get_mut(&mut self, id: SessionId) -> Option<&mut Peer> {
        self.sessions.get_mut(&id)
    }

    /// For a session that we know has not ended.
    ///
    /// # Panics
    /// If it has.
    pub fn expect(&mut self, id: SessionId) -> &mut Peer {
        self.get_mut(id)
            .expect("a session is forgotten once it ends")
    }

    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    pub fn ids(&self) -> impl Iterator<Item = SessionId> {
        self.sessions.keys().copied()
    }

    pub fn iter(&self) -> impl Iterator<Item = (SessionId, &Peer)> {
        self.sessions.iter().map(|(id, peer)| (*id, peer))
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (SessionId, &mut Peer)> {
        self.sessions.iter_mut().map(|(id, peer)| (*id, peer))
    }

    /// Ends the session of a peer that `reason` is about. It stays here until then.
    pub fn hang_up(&mut self, id: SessionId, reason: &str, commands: &mut Vec<Command>) {
        let peer = self.expect(id);
        match peer.link {
            Link::Open => {}
            Link::HungUp => return,
        }
        info!("{id:?} {reason}, hanging up");
        peer.hang_up();
        commands.push(Command::HangUp(id));
    }

    /// Ends every session. They all stay until they have ended.
    pub fn hang_up_on_all(&mut self, commands: &mut Vec<Command>) {
        for (id, peer) in &mut self.sessions {
            match peer.link {
                Link::Open => {
                    peer.hang_up();
                    commands.push(Command::HangUp(*id));
                }
                Link::HungUp => {}
            }
        }
    }

    /// Remembers what is sent in `commands`, and hangs up on the peers for whom too much
    /// waits.
    pub fn told(&mut self, now: Instant, commands: &mut Vec<Command>) {
        let mut too_much = Vec::new();
        for command in commands.iter() {
            match command {
                Command::Send(id, message) => {
                    let outbox = &mut self.expect(*id).outbox;
                    outbox.told(now, message);
                    if outbox.waiting() > self.max_waiting {
                        too_much.push(*id);
                    }
                }
                Command::Announce(_)
                | Command::SearchDht
                | Command::Dial { .. }
                | Command::Accept { .. }
                | Command::Refuse(_)
                | Command::Read { .. }
                | Command::Store { .. }
                | Command::HangUp(_)
                | Command::StopDiscovery
                | Command::Publish(_)
                | Command::Finish(_) => {}
            }
        }
        for id in too_much {
            self.hang_up(id, "has too many messages waiting", commands);
        }
    }

    /// Hangs up on the peers that are gone or don't read, and keeps the other connections
    /// alive.
    pub fn check_timeouts(
        &mut self,
        now: Instant,
        last_tick: Instant,
        commands: &mut Vec<Command>,
    ) {
        // Their time has to be up at the last tick already. If the whole process was
        // paused, no session had a chance to run since then.
        let is_over = |since: Instant| last_tick - since >= self.idle_timeout;
        let mut gone = Vec::new();
        for (id, peer) in &self.sessions {
            if is_over(peer.heard_at) {
                gone.push((*id, "was silent for too long"));
            } else {
                match peer.outbox.silence() {
                    Silence::Stuck { since } if is_over(since) => {
                        gone.push((*id, "doesn't read what we send"));
                    }
                    Silence::Idle { since } if now - since >= self.keep_alive_interval => {
                        peer.send(*id, ToPeer::KeepAlive, commands);
                    }
                    Silence::Stuck { since: _ } | Silence::Idle { since: _ } => {}
                }
            }
        }
        for (id, reason) in gone {
            self.hang_up(id, reason, commands);
        }
    }
}
