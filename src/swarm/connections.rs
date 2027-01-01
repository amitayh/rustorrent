//! What the swarm does about the connections to peers: whom to dial and whom to let in,
//! and when to hang up.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use log::info;
use tokio::time::Instant;

use super::event::{Command, SessionId, SessionIds, ToPeer};
use super::outbox::Silence;
use super::peer::{Link, Peer};
use super::{Refill, Swarm, connected_peer};

/// The connections that are not ready yet. Makes every [`SessionId`].
pub struct Connections {
    ids: SessionIds,
    connecting: BTreeMap<SessionId, Connecting>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Connecting {
    pub addr: SocketAddr,
    pub origin: Origin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// We dialed the peer
    Dialed,
    /// The peer dialed us
    Accepted,
}

impl Connections {
    pub fn new() -> Self {
        Self {
            ids: SessionIds::default(),
            connecting: BTreeMap::new(),
        }
    }

    pub fn begin(&mut self, addr: SocketAddr, origin: Origin) -> SessionId {
        let id = self.ids.next_id();
        self.connecting.insert(id, Connecting { addr, origin });
        id
    }

    /// It is ready, or has failed.
    pub fn end(&mut self, id: SessionId) -> Option<Connecting> {
        self.connecting.remove(&id)
    }

    pub fn ids(&self) -> impl Iterator<Item = SessionId> {
        self.connecting.keys().copied()
    }

    pub fn len(&self) -> usize {
        self.connecting.len()
    }

    pub fn dialing(&self) -> usize {
        let connecting = self.connecting.values();
        let dialed = connecting.filter(|connecting| connecting.origin == Origin::Dialed);
        dialed.count()
    }
}

impl Swarm {
    pub(super) fn found(
        &mut self,
        now: Instant,
        addrs: &[SocketAddr],
        commands: &mut Vec<Command>,
    ) {
        let mut is_news = false;
        for &addr in addrs {
            // Only to save time: a tracker can name far more peers than we remember
            if self.addresses.is_full() {
                break;
            }
            is_news |= !self.is_connected(addr) && self.addresses.insert(now, addr);
        }
        if is_news {
            self.dial(now, commands);
        }
    }

    /// A peer dialed us from `addr`.
    pub(super) fn incoming(&mut self, now: Instant, addr: SocketAddr, commands: &mut Vec<Command>) {
        // Nothing comes after `Finish`
        if self.shutdown.is_finished() {
            return;
        }
        // An address that got due since the last tick goes first
        self.dial(now, commands);
        let answer = if self.free_places() == 0 {
            Command::Refuse(addr)
        } else {
            Command::Accept {
                id: self.connections.begin(addr, Origin::Accepted),
                addr,
                timeout: self.config.connecting.connect_timeout,
            }
        };
        commands.push(answer);
    }

    pub(super) fn connected(&mut self, now: Instant, id: SessionId, commands: &mut Vec<Command>) {
        let Some(Connecting { addr, origin: _ }) = self.connections.end(id) else {
            return;
        };
        self.addresses.connected(now, addr);
        let mut peer = Peer::new(now, addr, self.geometry.no_pieces(), &self.config);
        if !self.shutdown.is_running() {
            // We hung up while it was not ready
            peer.hang_up();
        }
        let have = self.states.have();
        if !have.is_empty() {
            peer.send(id, ToPeer::Bitfield(have.clone()), commands);
        }
        self.peers.insert(id, peer);
    }

    pub(super) fn connect_failed(
        &mut self,
        now: Instant,
        id: SessionId,
        commands: &mut Vec<Command>,
    ) {
        let Some(Connecting { addr, origin }) = self.connections.end(id) else {
            return;
        };
        match origin {
            Origin::Dialed => self.lost(now, addr),
            // We may still reach the peer when we dial it
            Origin::Accepted => {}
        }
        self.dial(now, commands);
    }

    /// Ends the session of a peer that `reason` is about. It stays in `peers` until then.
    pub(super) fn hang_up(&mut self, id: SessionId, reason: &str, commands: &mut Vec<Command>) {
        let peer = connected_peer(&mut self.peers, id);
        match peer.link {
            Link::Open => {}
            Link::HungUp => return,
        }
        info!("{id:?} {reason}, hanging up");
        peer.hang_up();
        commands.push(Command::HangUp(id));
    }

    /// Ends every connection, ready or not. They all stay until they have ended.
    pub(super) fn hang_up_on_all(&mut self, commands: &mut Vec<Command>) {
        commands.extend(self.connections.ids().map(Command::HangUp));
        for (id, peer) in &mut self.peers {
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
    pub(super) fn told(&mut self, now: Instant, commands: &mut Vec<Command>) {
        // A peer may hear of every piece
        let max_waiting = self.config.connecting.max_unsent_messages.get();
        let max_waiting = max_waiting.saturating_add(self.geometry.total_pieces());
        let mut too_much = Vec::new();
        for command in commands.iter() {
            match command {
                Command::Send(id, message) => {
                    let outbox = &mut connected_peer(&mut self.peers, *id).outbox;
                    outbox.told(now, message);
                    if outbox.waiting() > max_waiting {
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

    pub(super) fn disconnected(
        &mut self,
        now: Instant,
        id: SessionId,
        commands: &mut Vec<Command>,
    ) -> Refill {
        // First, because it needs the limit of the peer
        self.release(now, id);
        let Some(peer) = self.peers.remove(&id) else {
            return Refill::Nobody;
        };
        self.availability.remove(&peer.has);
        self.lost(now, peer.addr);
        self.dial(now, commands);
        Refill::Everyone
    }

    /// A dial to `addr` failed, or a session with it ended.
    fn lost(&mut self, now: Instant, addr: SocketAddr) {
        // There can be another session, if the peer dialed us too
        if !self.is_connected(addr) {
            self.addresses.lost(now, addr);
        }
    }

    fn is_connected(&self, addr: SocketAddr) -> bool {
        self.peers.values().any(|peer| peer.addr == addr)
    }

    /// How many more connections may start now.
    fn free_places(&self) -> usize {
        if !self.shutdown.is_running() {
            return 0;
        }
        let taken = self.connections.len() + self.peers.len();
        let max_connections = self.config.connecting.max_connections.get();
        max_connections.saturating_sub(taken)
    }

    /// Dials the addresses that are due, as far as there is room for more peers.
    pub(super) fn dial(&mut self, now: Instant, commands: &mut Vec<Command>) {
        let peers = self.peers.len() + self.connections.dialing();
        let max_dials = self.config.connecting.max_peers.get().saturating_sub(peers);
        let max_dials = max_dials.min(self.free_places());
        // Only to save time: `Addresses::dial` goes over all of them
        if max_dials == 0 {
            return;
        }
        for addr in self.addresses.dial(now, max_dials) {
            commands.push(Command::Dial {
                id: self.connections.begin(addr, Origin::Dialed),
                addr,
                timeout: self.config.connecting.connect_timeout,
            });
        }
    }

    /// Hangs up on the peers that are gone or don't read, and keeps the other connections
    /// alive.
    pub(super) fn check_connections(
        &mut self,
        now: Instant,
        last_tick: Instant,
        commands: &mut Vec<Command>,
    ) {
        let idle_timeout = self.config.connecting.idle_timeout;
        let keep_alive_interval = self.config.connecting.keep_alive_interval;
        // Their time has to be up at the last tick already. If the whole process was
        // paused, no session had a chance to run since then.
        let is_over = |since: Instant| last_tick - since >= idle_timeout;
        let mut gone = Vec::new();
        for (id, peer) in &self.peers {
            if is_over(peer.heard_at) {
                gone.push((*id, "was silent for too long"));
            } else {
                match peer.outbox.silence() {
                    Silence::Stuck { since } if is_over(since) => {
                        gone.push((*id, "doesn't read what we send"));
                    }
                    Silence::Idle { since } if now - since >= keep_alive_interval => {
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

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    fn addr() -> SocketAddr {
        (Ipv4Addr::new(10, 0, 0, 1), 6881).into()
    }

    #[test]
    fn no_two_connections_have_the_same_id() {
        let mut connections = Connections::new();
        let a = connections.begin(addr(), Origin::Dialed);
        let b = connections.begin(addr(), Origin::Accepted);
        connections.end(a);
        connections.end(b);
        let c = connections.begin(addr(), Origin::Dialed);
        assert!(a != b && b != c && a != c);
    }

    #[test]
    fn remembers_each_one_until_its_end() {
        let mut connections = Connections::new();
        for origin in [Origin::Dialed, Origin::Accepted] {
            let id = connections.begin(addr(), origin);
            let addr = addr();
            assert_eq!(connections.end(id), Some(Connecting { addr, origin }));
            assert_eq!(connections.end(id), None);
        }
    }

    #[test]
    fn counts_all_and_the_dials_among_them() {
        let mut connections = Connections::new();
        let dialed = connections.begin(addr(), Origin::Dialed);
        connections.begin(addr(), Origin::Dialed);
        let accepted = connections.begin(addr(), Origin::Accepted);
        assert_eq!((connections.len(), connections.dialing()), (3, 2));
        connections.end(accepted);
        assert_eq!((connections.len(), connections.dialing()), (2, 2));
        connections.end(dialed);
        assert_eq!((connections.len(), connections.dialing()), (1, 1));
    }
}
