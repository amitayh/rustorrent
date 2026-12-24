//! What to download from whom, and whom to serve. No I/O happens here.

mod availability;
pub mod event;
pub mod order;
mod peer;
mod piece_states;
pub mod settings;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashSet};
use std::iter;
use std::net::SocketAddr;
use std::sync::Arc;

use rand::rngs::StdRng;
use tokio::time::Instant;
use tokio_util::bytes::Bytes;

use crate::geometry::{BlockId, Geometry, Inserted, PieceIndex, PieceSet};
use availability::Availability;
use event::{Command, Event, FromPeer, SessionId, ToPeer};
use peer::{InFlight, Interest, Peer, Supply};
use piece_states::{Coverage, Delivery, PieceStates};
use settings::SwarmSettings;

/// Turns what happens into what to do about it.
///
/// It knows every session and every piece, and does nothing by itself: the
/// caller reports each [`Event`] and carries out the [`Command`]s, in order.
pub struct Swarm {
    geometry: Arc<Geometry>,
    settings: SwarmSettings,
    states: PieceStates,
    /// The sum of what all `peers` have
    availability: Availability,
    /// The sessions that have not ended
    peers: BTreeMap<SessionId, Peer>,
    /// Addresses with a dial that has neither connected nor failed yet
    dialing: HashSet<SocketAddr>,
}

/// Who may have new work after an event. Every event has to answer this, so that
/// no peer is left idle while there is a block it could send us.
enum Refill {
    Nobody,
    Peers(Vec<SessionId>),
    Everyone,
}

/// Which blocks to ask a peer for.
#[derive(Clone, Copy)]
enum Wanted {
    /// The ones that nobody was asked for
    Unrequested,
    /// The ones that others were asked for, in end game
    Copies,
}

impl Swarm {
    /// `have` are the pieces that are already on disk.
    // `_rng` and `_now` are for choking and stalls, which are not handled yet
    pub fn new(
        geometry: Arc<Geometry>,
        settings: SwarmSettings,
        have: PieceSet,
        _rng: StdRng,
        _now: Instant,
    ) -> Self {
        let max_storing = settings.max_storing(&geometry);
        Self {
            states: PieceStates::new(
                Arc::clone(&geometry),
                have,
                settings.piece_order,
                max_storing,
            ),
            availability: Availability::new(&geometry),
            peers: BTreeMap::new(),
            dialing: HashSet::new(),
            geometry,
            settings,
        }
    }

    pub fn handle(&mut self, now: Instant, event: Event) -> Vec<Command> {
        let mut commands = Vec::new();
        let refill = match event {
            Event::PeerFound(addr) => self.found(addr, &mut commands),
            Event::DialFailed(addr) => {
                self.dialing.remove(&addr);
                Refill::Nobody
            }
            Event::Connected(id, addr) => self.connected(id, addr, &mut commands),
            Event::Disconnected(id) => self.disconnected(id),
            Event::Received(id, message) => self.received(now, id, message, &mut commands),
            Event::Uploaded { to: _, bytes: _ } | Event::Tick => Refill::Nobody,
            Event::PieceStored(piece) => self.stored(piece, &mut commands),
            Event::PieceCorrupt(piece) => {
                self.states.corrupt(piece);
                Refill::Everyone
            }
        };
        self.refill(now, refill, &mut commands);
        commands
    }

    fn found(&mut self, addr: SocketAddr, commands: &mut Vec<Command>) -> Refill {
        let connected = self.peers.values().any(|peer| peer.addr == addr);
        if !connected && self.dialing.insert(addr) {
            commands.push(Command::Dial(addr));
        }
        Refill::Nobody
    }

    fn connected(
        &mut self,
        id: SessionId,
        addr: SocketAddr,
        commands: &mut Vec<Command>,
    ) -> Refill {
        self.dialing.remove(&addr);
        self.peers
            .insert(id, Peer::new(addr, self.geometry.no_pieces()));
        let have = self.states.have();
        if have.iter().next().is_some() {
            commands.push(Command::Send(id, ToPeer::Bitfield(have.clone())));
        }
        Refill::Nobody
    }

    fn disconnected(&mut self, id: SessionId) -> Refill {
        let Some(peer) = self.peers.remove(&id) else {
            return Refill::Nobody;
        };
        self.availability.remove(&peer.has);
        self.states.release(id);
        Refill::Everyone
    }

    fn received(
        &mut self,
        now: Instant,
        id: SessionId,
        message: FromPeer,
        commands: &mut Vec<Command>,
    ) -> Refill {
        // What a session sent before it ended can arrive after that
        let Some(peer) = self.peers.get_mut(&id) else {
            return Refill::Nobody;
        };
        match message {
            FromPeer::Choke => match peer.supply {
                Supply::ChokesUs => Refill::Nobody,
                Supply::Serves { in_flight: _ } => {
                    peer.supply = Supply::ChokesUs;
                    self.states.release(id);
                    Refill::Everyone
                }
            },
            FromPeer::Unchoke => match peer.supply {
                Supply::ChokesUs => {
                    let in_flight = InFlight::Nothing;
                    peer.supply = Supply::Serves { in_flight };
                    Refill::Peers(vec![id])
                }
                Supply::Serves { in_flight: _ } => Refill::Nobody,
            },
            FromPeer::Interested | FromPeer::NotInterested => Refill::Nobody,
            FromPeer::Have(piece) => self.announced(id, iter::once(piece), commands),
            FromPeer::Bitfield(pieces) => self.announced(id, pieces.iter(), commands),
            FromPeer::Block { block, data } => self.delivered(now, id, block, data, commands),
        }
    }

    /// `id` has `pieces`, and may have told us about some of them before.
    fn announced(
        &mut self,
        id: SessionId,
        pieces: impl Iterator<Item = PieceIndex>,
        commands: &mut Vec<Command>,
    ) -> Refill {
        let peer = connected_peer(&mut self.peers, id);
        for piece in pieces {
            match peer.has.insert(piece) {
                Inserted::AlreadyIn => {}
                Inserted::New => {
                    self.availability.add_piece(piece);
                    if !self.states.have().contains(piece) {
                        let message = peer.set_our_interest(Interest::Interested);
                        commands.extend(message.map(|message| Command::Send(id, message)));
                    }
                }
            }
        }
        Refill::Peers(vec![id])
    }

    fn delivered(
        &mut self,
        now: Instant,
        from: SessionId,
        block: BlockId,
        data: Bytes,
        commands: &mut Vec<Command>,
    ) -> Refill {
        let (others, store) = match self.states.deliver(from, block, data) {
            // Such as a copy that crossed our cancel
            Delivery::Unexpected => return Refill::Nobody,
            Delivery::Accepted { others } => (others, None),
            Delivery::Completed { others, data } => {
                let piece = block.piece();
                (others, Some(Command::Store { piece, data }))
            }
        };
        self.in_flight(from).delivered(now);
        for other in &others {
            self.in_flight(*other).cancelled();
            commands.push(Command::Send(*other, ToPeer::Cancel(block)));
        }
        commands.extend(store);
        Refill::Peers(iter::once(from).chain(others).collect())
    }

    /// We have `piece` now.
    fn stored(&mut self, piece: PieceIndex, commands: &mut Vec<Command>) -> Refill {
        self.states.stored(piece);
        let have = self.states.have();
        for (id, peer) in &mut self.peers {
            commands.push(Command::Send(*id, ToPeer::Have(piece)));
            // Only its owners can have run out of pieces we need
            if peer.has.contains(piece) && peer.has.difference(have).next().is_none() {
                let message = peer.set_our_interest(Interest::NotInterested);
                commands.extend(message.map(|message| Command::Send(*id, message)));
            }
        }
        Refill::Everyone
    }

    /// Asks the peers in `refill` for as many blocks as they have free slots.
    fn refill(&mut self, now: Instant, refill: Refill, commands: &mut Vec<Command>) {
        let mut ids = match refill {
            Refill::Nobody => return,
            Refill::Peers(ids) => ids,
            Refill::Everyone => self.everyone(),
        };
        let mut requested = 0;
        for id in &ids {
            requested += self.request(now, *id, Wanted::Unrequested, commands);
        }
        match self.states.coverage() {
            Coverage::Partial => {}
            Coverage::AllRequested => {
                // The last unrequested block was one of these, so end game starts
                // now, also for peers that nothing happens to
                if requested > 0 {
                    ids = self.everyone();
                }
                for id in ids {
                    self.request(now, id, Wanted::Copies, commands);
                }
            }
        }
    }

    /// Asks one peer for as many `wanted` blocks as it has free slots. Returns
    /// how many that were.
    fn request(
        &mut self,
        now: Instant,
        id: SessionId,
        wanted: Wanted,
        commands: &mut Vec<Command>,
    ) -> usize {
        let peer = connected_peer(&mut self.peers, id);
        let in_flight = match &mut peer.supply {
            Supply::ChokesUs => return 0,
            Supply::Serves { in_flight } => in_flight,
        };
        let max_requests = self.settings.requests_per_peer.get();
        let free_slots = max_requests.saturating_sub(in_flight.count());
        let blocks: Vec<BlockId> = match wanted {
            Wanted::Unrequested => {
                iter::from_fn(|| self.states.request_new(id, &peer.has, &self.availability))
                    .take(free_slots)
                    .collect()
            }
            Wanted::Copies => {
                let max_requesters = self.settings.end_game_requesters;
                self.states
                    .request_copies(id, &peer.has, max_requesters, free_slots)
            }
        };
        let requested = blocks.len();
        in_flight.requested(requested, now);
        for block in blocks {
            commands.push(Command::Send(id, ToPeer::Request(block)));
        }
        requested
    }

    fn everyone(&self) -> Vec<SessionId> {
        self.peers.keys().copied().collect()
    }

    /// The requests in flight at a peer that `PieceStates` has a request for.
    fn in_flight(&mut self, id: SessionId) -> &mut InFlight {
        match &mut connected_peer(&mut self.peers, id).supply {
            Supply::ChokesUs => panic!("a peer that chokes us was asked for a block"),
            Supply::Serves { in_flight } => in_flight,
        }
    }
}

/// For a session that we know has not ended. One that an event names may have.
fn connected_peer(peers: &mut BTreeMap<SessionId, Peer>, id: SessionId) -> &mut Peer {
    peers
        .get_mut(&id)
        .expect("a session is forgotten once it ends")
}
