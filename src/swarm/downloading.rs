use std::cmp::Reverse;
use std::iter;
use std::sync::Arc;

use log::warn;
use tokio::time::Instant;
use tokio_util::bytes::Bytes;

use super::Refill;
use super::availability::Availability;
use super::config::DownloadConfig;
use super::event::{Command, SessionId, ToPeer};
use super::peer::{Interest, Link, Pace, Peer, Supply};
use super::peers::Peers;
use super::piece_states::{Delivery, PieceStates};
use super::rate_limit::SharedLimit;
use super::stats::Phase;
use super::stores::Stores;
use crate::geometry::{BlockId, Geometry, PieceIndex, PieceSet};

/// The pieces on their way from the peers to the disk: what to ask whom for, and what came
/// of it.
pub struct Downloading {
    geometry: Arc<Geometry>,
    config: DownloadConfig,
    states: PieceStates,
    /// The complete pieces of `states`
    stores: Stores,
    availability: Availability,
    /// The limit on what we ask all peers for together. A download has no other brake:
    /// whatever we ask for, the peers send as fast as they can.
    ///
    /// Each peer has a limit of its own too. Both have to agree with `states`: a request
    /// takes its size from them, and gives it back if we stop waiting for the block.
    limit: SharedLimit,
    /// The bytes of block data from all peers, also those that left
    downloaded: u64,
}

/// Which blocks to ask a peer for.
#[derive(Clone, Copy)]
enum Wanted {
    /// The ones that nobody was asked for
    Unrequested,
    /// The ones that others were asked for, in end game
    Copies,
}

impl Downloading {
    /// `have` are the pieces that are already on disk.
    pub fn new(geometry: Arc<Geometry>, config: DownloadConfig, have: PieceSet) -> Self {
        let max_storing = config.max_storing(&geometry);
        Self {
            states: PieceStates::new(Arc::clone(&geometry), have, config.piece_order, max_storing),
            stores: Stores::new(config.max_concurrent_stores),
            availability: Availability::new(Arc::clone(&geometry)),
            limit: SharedLimit::new(config.rates.total),
            downloaded: 0,
            geometry,
            config,
        }
    }

    pub fn have(&self) -> &PieceSet {
        self.states.have()
    }

    /// Fast enough to ask after every piece, unlike [`Stats::phase`]
    ///
    /// [`Stats::phase`]: super::stats::Stats::phase
    pub fn phase(&self) -> Phase {
        Phase::new(self.states.have().len(), self.geometry.total_pieces())
    }

    pub fn downloaded(&self) -> u64 {
        self.downloaded
    }

    /// As in [`SharedLimit`]
    pub fn room_at(&self) -> Option<Instant> {
        self.limit.room_at()
    }

    /// As in [`SharedLimit`]
    pub fn has_reopened(&mut self, now: Instant) -> bool {
        self.limit.has_reopened(now)
    }

    pub fn connected(&mut self, id: SessionId) {
        self.availability.add_peer(id);
    }

    pub fn disconnected(&mut self, now: Instant, id: SessionId, peer: &mut Peer) {
        self.release(now, id, peer);
        self.availability.remove_peer(id);
    }

    /// `id` has `pieces`, and may have told us about some of them before.
    pub fn peer_has(
        &mut self,
        id: SessionId,
        pieces: impl Iterator<Item = PieceIndex>,
        peers: &mut Peers,
        commands: &mut Vec<Command>,
    ) {
        let peer = peers.expect(id);
        for piece in pieces {
            if self.availability.insert(id, piece) && !self.states.have().contains(piece) {
                peer.set_our_interest(id, Interest::Interested, commands);
            }
        }
    }

    pub fn has_every_piece(&self, id: SessionId) -> bool {
        self.availability.pieces_of(id).len() == self.geometry.total_pieces()
    }

    pub fn choked(&mut self, now: Instant, id: SessionId, peers: &mut Peers) -> Refill {
        let peer = peers.expect(id);
        match peer.supply {
            Supply::ChokesUs => Refill::Nobody,
            Supply::Serves { .. } => {
                peer.supply = Supply::ChokesUs;
                self.release(now, id, peer);
                Refill::Everyone
            }
        }
    }

    pub fn unchoked(&mut self, id: SessionId, peers: &mut Peers) -> Refill {
        let peer = peers.expect(id);
        match peer.supply {
            Supply::ChokesUs => {
                peer.supply = Supply::Serves { pace: Pace::Full };
                Refill::Requests(vec![id])
            }
            Supply::Serves { .. } => Refill::Nobody,
        }
    }

    pub fn delivered(
        &mut self,
        now: Instant,
        from: SessionId,
        block: BlockId,
        data: Bytes,
        peers: &mut Peers,
        commands: &mut Vec<Command>,
    ) -> Refill {
        let bytes = data.len();
        let others = match self.states.deliver(now, from, block, data) {
            // Such as a copy that crossed our cancel. The peer did deliver, but its
            // clock and pace stay as they are: we can't tell this from data that
            // we never asked for.
            Delivery::Unexpected => {
                // If anything was taken for it, that was given back
                let size = self.geometry.block_size(block);
                let peer = peers.expect(from);
                self.limit.take(&mut peer.download_limit, now, size);
                return Refill::Nobody;
            }
            Delivery::Accepted { others } => others,
            Delivery::Completed { others, data } => {
                self.stores.add(block.piece(), data);
                others
            }
        };
        self.downloaded += bytes as u64;
        let peer = peers.expect(from);
        peer.download_rate.transferred(bytes);
        match &mut peer.supply {
            Supply::ChokesUs => panic!("a peer that chokes us was asked for a block"),
            Supply::Serves { pace } => *pace = Pace::Full,
        }
        for other in &others {
            let peer = peers.expect(*other);
            self.give_back(now, block, peer);
            peer.send(*other, ToPeer::Cancel(block), commands);
        }
        Refill::Requests(iter::once(from).chain(others).collect())
    }

    /// Sends the complete pieces to the disk, as far as it has room for them.
    pub fn start_stores(&mut self, commands: &mut Vec<Command>) {
        while let Some((piece, data)) = self.stores.start() {
            commands.push(Command::Store { piece, data });
        }
    }

    /// We have `piece` now, and tell everyone.
    pub fn stored(&mut self, piece: PieceIndex, peers: &mut Peers, commands: &mut Vec<Command>) {
        self.stores.ended();
        self.states.stored(piece);
        let have = self.states.have();
        commands.reserve(peers.len());
        for (id, peer) in peers.iter_mut() {
            peer.send(id, ToPeer::Have(piece), commands);
            // Only its owners can have run out of pieces we need
            let has = self.availability.pieces_of(id);
            if has.contains(piece) && has.is_subset(have) {
                peer.set_our_interest(id, Interest::NotInterested, commands);
            }
        }
    }

    pub fn corrupt(&mut self, piece: PieceIndex) {
        self.stores.ended();
        self.states.corrupt(piece);
    }

    pub fn store_failed(&mut self) {
        self.stores.ended();
    }

    /// Drops the pieces that wait for the disk, and all that come later.
    pub fn give_up_stores(&mut self) {
        self.stores.give_up();
    }

    /// Whether we still wait for a piece to be written
    pub fn is_storing(&self) -> bool {
        self.stores.is_busy()
    }

    /// Takes back all requests of the peers that make us wait too long, so that
    /// others can have them.
    pub fn release_stalled(
        &mut self,
        now: Instant,
        peers: &mut Peers,
        commands: &mut Vec<Command>,
    ) {
        let mut stalled = Vec::new();
        let open = peers.iter_mut();
        for (id, peer) in open.filter(|(_, peer)| peer.link == Link::Open) {
            let pace = match &mut peer.supply {
                Supply::ChokesUs => continue,
                Supply::Serves { pace } => pace,
            };
            let waiting = self.states.waiting_time(now, id);
            if waiting.is_none_or(|time| time < self.config.stall_timeout) {
                continue;
            }
            warn!("{id:?} has stalled, taking back its requests");
            *pace = Pace::Probe { stalled: now };
            stalled.push(id);
        }
        for id in stalled {
            let released = self.release(now, id, peers.expect(id)).into_iter();
            commands.extend(released.map(|block| Command::Send(id, ToPeer::Cancel(block))));
        }
    }

    /// Asks the peers in `ids` for as many blocks as they have free slots, and as the
    /// limits allow.
    pub fn request_from(
        &mut self,
        now: Instant,
        mut ids: Vec<SessionId>,
        peers: &mut Peers,
        commands: &mut Vec<Command>,
    ) {
        let mut requested = 0;
        for id in &ids {
            requested += self.request(now, *id, Wanted::Unrequested, peers, commands);
        }
        if self.states.all_requested() {
            // The last unrequested block was one of these, so end game starts
            // now, also for peers that nothing happens to
            if requested > 0 {
                ids = self.everyone(peers);
            }
            for id in ids {
                self.request(now, id, Wanted::Copies, peers, commands);
            }
        }
    }

    /// Like [`Self::request_from`], for every peer that serves us.
    pub fn request_from_all(
        &mut self,
        now: Instant,
        peers: &mut Peers,
        commands: &mut Vec<Command>,
    ) {
        let ids = self.everyone(peers);
        self.request_from(now, ids, peers, commands);
    }

    /// `from` will not deliver what it was asked for. Returns those blocks.
    fn release(&mut self, now: Instant, from: SessionId, peer: &mut Peer) -> Vec<BlockId> {
        let released = self.states.release(from);
        for block in &released {
            self.give_back(now, *block, peer);
        }
        released
    }

    /// We no longer wait for `block` from `peer`.
    fn give_back(&mut self, now: Instant, block: BlockId, peer: &mut Peer) {
        let size = self.geometry.block_size(block);
        self.limit.give_back(&mut peer.download_limit, now, size);
    }

    /// Asks one peer for as many `wanted` blocks as it has free slots, and as the limits
    /// allow. Returns how many that were.
    fn request(
        &mut self,
        now: Instant,
        id: SessionId,
        wanted: Wanted,
        peers: &mut Peers,
        commands: &mut Vec<Command>,
    ) -> usize {
        let peer = peers.expect(id);
        let pace = match (peer.link, &peer.supply) {
            (Link::HungUp, _) | (Link::Open, Supply::ChokesUs) => return 0,
            (Link::Open, Supply::Serves { pace }) => *pace,
        };
        let max_requests = match pace {
            Pace::Full => self.config.requests_per_peer.get(),
            Pace::Probe { stalled: _ } => 1,
        };
        let free_slots = max_requests.saturating_sub(self.states.in_flight(id));
        if free_slots == 0 {
            return 0;
        }
        // Only to save time: finding copies is costly. The loop below asks again, because
        // every request takes some of the room.
        if !self.limit.has_room(&peer.download_limit, now) {
            return 0;
        }
        let offered = self.availability.pieces_of(id);
        let blocks: &mut dyn Iterator<Item = BlockId> = match wanted {
            Wanted::Unrequested => &mut iter::from_fn(|| {
                self.states
                    .request_new(now, id, offered, &self.availability)
            }),
            Wanted::Copies => {
                let max_requesters = self.config.end_game_requesters;
                &mut self.states.request_copies(now, id, offered, max_requesters)
            }
        };
        let mut requested = 0;
        while requested < free_slots {
            if !self.limit.has_room(&peer.download_limit, now) {
                break;
            }
            let Some(block) = blocks.next() else {
                break;
            };
            let size = self.geometry.block_size(block);
            self.limit.take(&mut peer.download_limit, now, size);
            commands.push(Command::Send(id, ToPeer::Request(block)));
            requested += 1;
        }
        requested
    }

    /// All peers that serve us, in the order in which they may choose blocks: the ones
    /// with the fewest requests first, and the fastest of those. Otherwise a few slow
    /// peers could get all that a limit allows. The stalled ones go last, in turn.
    fn everyone(&self, peers: &Peers) -> Vec<SessionId> {
        let mut ranked = Vec::with_capacity(peers.len());
        for (id, peer) in peers.iter() {
            match peer.supply {
                Supply::ChokesUs => {}
                Supply::Serves { pace } => {
                    let speed = peer.download_rate.rate();
                    ranked.push((pace, self.states.in_flight(id), Reverse(speed), id));
                }
            }
        }
        ranked.sort_unstable();
        ranked.into_iter().map(|(_, _, _, id)| id).collect()
    }
}
