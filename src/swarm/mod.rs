//! When to look for peers, what to download from whom, and whom to serve. No I/O
//! happens here.

mod addresses;
mod availability;
mod backoff;
mod choker;
pub mod config;
pub mod event;
pub mod order;
mod peer;
mod piece_states;
mod search_waits;
#[cfg(test)]
mod simulation;
pub mod stats;
#[cfg(test)]
mod tests;
mod tracker_group;

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::iter;
use std::net::SocketAddr;
use std::sync::Arc;

use log::{info, warn};
use rand::rngs::StdRng;
use tokio::time::Instant;
use tokio_util::bytes::Bytes;

use crate::core::{MaxRate, RateLimit, Rates};
use crate::geometry::{BlockId, Geometry, PieceIndex, PieceSet};
use crate::metainfo::Visibility;
use addresses::Addresses;
use availability::Availability;
use choker::Choker;
use config::SwarmConfig;
use event::{Command, Event, FromPeer, Progress, SessionId, ToPeer, TrackerId};
use peer::{InFlight, Interest, Pace, Peer, Service, Supply};
use piece_states::{Delivery, PieceStates};
use search_waits::SearchWaits;
use stats::{Phase, RateMeter, Stats, Traffic};
use tracker_group::TrackerGroup;

/// Turns what happens into what to do about it.
///
/// It knows every session and every piece, and does nothing by itself: the
/// caller reports each [`Event`] and carries out the [`Command`]s, in order.
pub struct Swarm {
    geometry: Arc<Geometry>,
    config: SwarmConfig,
    states: PieceStates,
    /// The limit on what we ask all peers for together. A download has no other brake:
    /// whatever we ask for, the peers send as fast as they can.
    ///
    /// Each peer has a sublimit of it, which has to agree with `states`: a request takes its
    /// size from there, and gives it back if we stop waiting for the block.
    download_limit: RateLimit,
    download_rate_per_peer: MaxRate,
    /// The sum of what all `peers` have
    availability: Availability,
    /// The sessions that have not ended
    peers: BTreeMap<SessionId, Peer>,
    /// Where peers were found. One that dialed us may have an address that is not here.
    addresses: Addresses,
    tracker_groups: Vec<TrackerGroup>,
    /// `None` if we don't search the DHT
    search_waits: Option<SearchWaits>,
    choker: Choker,
    rng: StdRng,
    /// When the last choking round was due, or when we started
    last_round: Instant,
    /// When we last measured the rates, or when we started
    last_tick: Instant,
    /// The bytes of block data from and to all peers, also those that left
    downloaded: u64,
    uploaded: u64,
}

/// Where the swarm may look for peers.
pub struct PeerSources {
    /// All groups are used at the same time, but only one tracker of each
    pub tracker_groups: Vec<Vec<TrackerId>>,
    /// A private torrent stays off the DHT
    pub visibility: Visibility,
}

/// Whose free request slots to fill after an event. Every event has to answer this,
/// so that no peer is left idle while there is a block it could send us.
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
    pub fn new(
        geometry: Arc<Geometry>,
        config: SwarmConfig,
        have: PieceSet,
        download_rates: Rates,
        sources: PeerSources,
        rng: StdRng,
        now: Instant,
    ) -> Self {
        let max_storing = config.max_storing(&geometry);
        let tracker_groups = sources.tracker_groups.into_iter();
        Self {
            states: PieceStates::new(Arc::clone(&geometry), have, config.piece_order, max_storing),
            download_limit: RateLimit::new(download_rates.total),
            download_rate_per_peer: download_rates.per_peer,
            availability: Availability::new(&geometry),
            peers: BTreeMap::new(),
            addresses: Addresses::new(
                config.first_redial,
                config.max_failed_dials,
                config.max_addresses,
            ),
            tracker_groups: tracker_groups
                .map(|trackers| TrackerGroup::new(trackers, &config.announcing))
                .collect(),
            search_waits: match sources.visibility {
                Visibility::Public => Some(SearchWaits::new(&config.searching)),
                Visibility::Private => {
                    info!("the torrent is private, so it stays off the DHT");
                    None
                }
            },
            choker: Choker::new(config.upload_slots, config.rounds_per_rotation),
            rng,
            last_round: now,
            last_tick: now,
            downloaded: 0,
            uploaded: 0,
            geometry,
            config,
        }
    }

    pub fn handle(&mut self, now: Instant, event: Event) -> Vec<Command> {
        let mut commands = Vec::new();
        let refill = match event {
            Event::Started => {
                self.announce(now, &mut commands);
                self.search(now, &mut commands);
                Refill::Nobody
            }
            Event::Announced { tracker, interval } => {
                if let Some(group) = self.announcing_to(tracker) {
                    group.answered(now, interval);
                }
                Refill::Nobody
            }
            Event::AnnounceFailed(tracker) => {
                if let Some(group) = self.announcing_to(tracker) {
                    group.failed(now);
                }
                // The next tracker may be due at once
                self.announce(now, &mut commands);
                Refill::Nobody
            }
            Event::SearchEnded => {
                if let Some(waits) = &mut self.search_waits {
                    waits.ended(now);
                }
                Refill::Nobody
            }
            Event::PeerFound(addr) => self.found(now, addr, &mut commands),
            Event::DialFailed(addr) => {
                self.lost(now, addr, &mut commands);
                Refill::Nobody
            }
            Event::Connected(id, addr) => self.connected(now, id, addr, &mut commands),
            Event::Disconnected(id) => self.disconnected(now, id, &mut commands),
            Event::Received(id, message) => self.received(now, id, message, &mut commands),
            Event::Uploaded { to, bytes } => self.sent(to, bytes),
            Event::PieceStored(piece) => self.stored(piece, &mut commands),
            Event::PieceCorrupt(piece) => {
                self.states.corrupt(piece);
                Refill::Everyone
            }
            Event::Tick => self.tick(now, &mut commands),
            Event::Stopping => {
                self.tracker_groups.clear();
                self.search_waits = None;
                self.addresses.clear();
                Refill::Nobody
            }
        };
        self.refill(now, refill, &mut commands);
        commands
    }

    /// How things are now, with the rates as of the last tick. This goes over every
    /// piece, so it is not for every event.
    pub fn stats(&self) -> Stats {
        Stats {
            connected_peers: self.peers.len(),
            download: Traffic {
                bytes: self.downloaded,
                rate: RateMeter::total(self.peers.values().map(|peer| &peer.download)),
            },
            upload: Traffic {
                bytes: self.uploaded,
                rate: RateMeter::total(self.peers.values().map(|peer| &peer.upload)),
            },
            ..Stats::new(&self.geometry, self.states.have())
        }
    }

    /// The same as in [`Self::stats`], but fast enough to ask after every piece.
    pub fn phase(&self) -> Phase {
        Phase::new(self.states.have().len(), self.geometry.total_pieces())
    }

    /// Announces to the trackers that are due.
    fn announce(&mut self, now: Instant, commands: &mut Vec<Command>) {
        let groups = self.tracker_groups.iter_mut();
        let due: Vec<_> = groups.filter_map(|group| group.announce(now)).collect();
        if due.is_empty() {
            return;
        }
        let progress = Progress::from(&self.stats());
        commands.extend(due.into_iter().map(|(tracker, event)| Command::Announce {
            tracker,
            event,
            progress,
        }));
    }

    /// The group that waits for `tracker` to answer. If the answer is late, none does.
    fn announcing_to(&mut self, tracker: TrackerId) -> Option<&mut TrackerGroup> {
        let mut groups = self.tracker_groups.iter_mut();
        groups.find(|group| group.is_announcing_to(tracker))
    }

    /// Searches the DHT if that is due. Has to be called at every tick, because the waits
    /// go by who is connected meanwhile.
    fn search(&mut self, now: Instant, commands: &mut Vec<Command>) {
        let (connected_peers, phase) = (self.peers.len(), self.phase());
        if let Some(waits) = &mut self.search_waits
            && waits.is_due(now, connected_peers, phase)
        {
            waits.begin(connected_peers);
            commands.push(Command::SearchDht);
        }
    }

    fn found(&mut self, now: Instant, addr: SocketAddr, commands: &mut Vec<Command>) -> Refill {
        if !self.is_connected(addr) && self.addresses.insert(now, addr) {
            self.dial(now, commands);
        }
        Refill::Nobody
    }

    fn connected(
        &mut self,
        now: Instant,
        id: SessionId,
        addr: SocketAddr,
        commands: &mut Vec<Command>,
    ) -> Refill {
        self.addresses.connected(now, addr);
        let peer = Peer::new(
            addr,
            self.geometry.no_pieces(),
            self.config.rate_window,
            self.download_limit.sublimit(self.download_rate_per_peer),
        );
        self.peers.insert(id, peer);
        let have = self.states.have();
        if !have.is_empty() {
            commands.push(Command::Send(id, ToPeer::Bitfield(have.clone())));
        }
        Refill::Nobody
    }

    fn disconnected(&mut self, now: Instant, id: SessionId, commands: &mut Vec<Command>) -> Refill {
        // First, because it needs the limit of the peer
        self.release(id);
        let Some(peer) = self.peers.remove(&id) else {
            return Refill::Nobody;
        };
        self.availability.remove(&peer.has);
        self.lost(now, peer.addr, commands);
        Refill::Everyone
    }

    /// A dial to `addr` failed, or a session with it ended.
    fn lost(&mut self, now: Instant, addr: SocketAddr, commands: &mut Vec<Command>) {
        // There can be another session, if the peer dialed us too
        if !self.is_connected(addr) {
            self.addresses.lost(now, addr);
        }
        self.dial(now, commands);
    }

    fn is_connected(&self, addr: SocketAddr) -> bool {
        self.peers.values().any(|peer| peer.addr == addr)
    }

    /// Dials the addresses that are due, as far as there is room for more peers.
    fn dial(&mut self, now: Instant, commands: &mut Vec<Command>) {
        let max_dials = self.config.max_peers.get().saturating_sub(self.peers.len());
        let addrs = self.addresses.dial(now, max_dials);
        commands.extend(addrs.into_iter().map(Command::Dial));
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
                Supply::Serves { .. } => {
                    peer.supply = Supply::ChokesUs;
                    self.release(id);
                    Refill::Everyone
                }
            },
            FromPeer::Unchoke => match peer.supply {
                Supply::ChokesUs => {
                    peer.supply = Supply::Serves {
                        pace: Pace::Full,
                        in_flight: InFlight::Nothing,
                    };
                    Refill::Peers(vec![id])
                }
                Supply::Serves { .. } => Refill::Nobody,
            },
            // Whether we serve it is up to the next choking round
            FromPeer::Interested => {
                peer.their_interest = Interest::Interested;
                Refill::Nobody
            }
            FromPeer::NotInterested => {
                peer.their_interest = Interest::NotInterested;
                Refill::Nobody
            }
            FromPeer::Have(piece) => self.peer_has(id, iter::once(piece), commands),
            FromPeer::Bitfield(pieces) => self.peer_has(id, pieces.iter(), commands),
            FromPeer::Block { block, data } => self.delivered(now, id, block, data, commands),
        }
    }

    /// `id` has `pieces`, and may have told us about some of them before.
    fn peer_has(
        &mut self,
        id: SessionId,
        pieces: impl Iterator<Item = PieceIndex>,
        commands: &mut Vec<Command>,
    ) -> Refill {
        let peer = connected_peer(&mut self.peers, id);
        for piece in pieces {
            if peer.has.insert(piece) {
                self.availability.add_piece(piece);
                if !self.states.have().contains(piece) {
                    let message = peer.set_our_interest(Interest::Interested);
                    commands.extend(message.map(|message| Command::Send(id, message)));
                }
            }
        }
        self.hang_up_on_seeders(&[id], commands);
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
        let bytes = data.len();
        let (others, store) = match self.states.deliver(from, block, data) {
            // Such as a copy that crossed our cancel. The peer did deliver, but its
            // clock and pace stay as they are: we can't tell this from data that
            // we never asked for.
            Delivery::Unexpected => {
                // If anything was taken for it, that was given back
                let size = self.geometry.wire_range(block).length;
                let peer = connected_peer(&mut self.peers, from);
                peer.download_limit.take(now, size);
                return Refill::Nobody;
            }
            Delivery::Accepted { others } => (others, None),
            Delivery::Completed { others, data } => {
                let piece = block.piece();
                (others, Some(Command::Store { piece, data }))
            }
        };
        self.downloaded += bytes as u64;
        connected_peer(&mut self.peers, from)
            .download
            .transferred(bytes);
        let (pace, in_flight) = self.serving(from);
        *pace = Pace::Full;
        in_flight.delivered(now);
        for other in &others {
            let (_, in_flight) = self.serving(*other);
            in_flight.cancelled();
            self.give_back(*other, block);
            commands.push(Command::Send(*other, ToPeer::Cancel(block)));
        }
        commands.extend(store);
        Refill::Peers(iter::once(from).chain(others).collect())
    }

    /// We have `piece` now.
    fn stored(&mut self, piece: PieceIndex, commands: &mut Vec<Command>) -> Refill {
        self.states.stored(piece);
        let have = self.states.have();
        commands.reserve(self.peers.len());
        for (id, peer) in &mut self.peers {
            commands.push(Command::Send(*id, ToPeer::Have(piece)));
            // Only its owners can have run out of pieces we need
            if peer.has.contains(piece) && peer.has.is_subset(have) {
                let message = peer.set_our_interest(Interest::NotInterested);
                commands.extend(message.map(|message| Command::Send(*id, message)));
            }
        }
        let ids: Vec<_> = self.peers.keys().copied().collect();
        self.hang_up_on_seeders(&ids, commands);
        Refill::Everyone
    }

    /// Once we have every piece, ends the sessions of those in `ids` that have them
    /// too: neither side needs the other, and someone who needs us can have the place.
    fn hang_up_on_seeders(&mut self, ids: &[SessionId], commands: &mut Vec<Command>) {
        match self.phase() {
            Phase::Leeching => return,
            Phase::Seeding => {}
        }
        for id in ids {
            let peer = connected_peer(&mut self.peers, *id);
            if peer.has.len() == self.geometry.total_pieces() {
                info!("{id:?} has every piece too, hanging up");
                // Or we would dial it again
                self.addresses.forget(peer.addr);
                commands.push(Command::HangUp(*id));
            }
        }
    }

    /// We sent block data to a peer.
    fn sent(&mut self, to: SessionId, bytes: usize) -> Refill {
        self.uploaded += bytes as u64;
        if let Some(peer) = self.peers.get_mut(&to) {
            peer.upload.transferred(bytes);
        }
        Refill::Nobody
    }

    /// Does what depends on the time.
    fn tick(&mut self, now: Instant, commands: &mut Vec<Command>) -> Refill {
        let elapsed = now - self.last_tick;
        self.last_tick = now;
        for peer in self.peers.values_mut() {
            peer.download.sample(elapsed);
            peer.upload.sample(elapsed);
        }

        let interval = self.config.choking_interval;
        if now - self.last_round >= interval {
            // Counted from when this round was due, so that late ticks don't add
            // up. But rounds that were missed altogether are not made up for.
            let due = self.last_round + interval;
            self.last_round = if now - due < interval { due } else { now };
            self.rechoke(commands);
        }

        self.announce(now, commands);
        self.search(now, commands);
        self.dial(now, commands);
        self.release_stalled(now, commands);
        // Even if nobody stalled: there may be room again under the limits
        Refill::Everyone
    }

    /// One choking round: chooses anew whom to serve.
    fn rechoke(&mut self, commands: &mut Vec<Command>) {
        let phase = self.phase();
        let interested = self
            .peers
            .iter()
            .filter(|(_, peer)| peer.their_interest == Interest::Interested)
            .map(|(id, peer)| {
                let meter = match phase {
                    Phase::Leeching => &peer.download,
                    // Nobody gives us anything now, so serve those that take the most
                    Phase::Seeding => &peer.upload,
                };
                (*id, meter.rate())
            })
            .collect();
        let served = self.choker.rechoke(interested, &mut self.rng);
        for (id, peer) in &mut self.peers {
            let service = if served.contains(id) {
                Service::WeServe
            } else {
                Service::WeChoke
            };
            let message = peer.set_service(service);
            commands.extend(message.map(|message| Command::Send(*id, message)));
        }
    }

    /// Takes back all requests of the peers that make us wait too long, so that
    /// others can have them.
    fn release_stalled(&mut self, now: Instant, commands: &mut Vec<Command>) {
        let mut stalled = Vec::new();
        for (id, peer) in &mut self.peers {
            let (pace, in_flight) = match &mut peer.supply {
                Supply::ChokesUs => continue,
                Supply::Serves { pace, in_flight } => (pace, in_flight),
            };
            let waiting = in_flight.waiting(now);
            if waiting.is_none_or(|time| time < self.config.stall_timeout) {
                continue;
            }
            warn!("{id:?} has stalled, taking back its requests");
            *pace = Pace::Probe { stalled: now };
            *in_flight = InFlight::Nothing;
            stalled.push(*id);
        }
        for id in stalled {
            let released = self.release(id).into_iter();
            commands.extend(released.map(|block| Command::Send(id, ToPeer::Cancel(block))));
        }
    }

    /// `from` will not deliver what it was asked for. Returns those blocks.
    fn release(&mut self, from: SessionId) -> Vec<BlockId> {
        let released = self.states.release(from);
        for block in &released {
            self.give_back(from, *block);
        }
        released
    }

    /// We no longer wait for `block` from `id`.
    fn give_back(&mut self, id: SessionId, block: BlockId) {
        let size = self.geometry.wire_range(block).length;
        let peer = connected_peer(&mut self.peers, id);
        peer.download_limit.give_back(size);
    }

    /// Asks the peers in `refill` for as many blocks as they have free slots, and as the
    /// limits allow.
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
        if self.states.all_requested() {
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

    /// Asks one peer for as many `wanted` blocks as it has free slots, and as the limits
    /// allow. Returns how many that were.
    fn request(
        &mut self,
        now: Instant,
        id: SessionId,
        wanted: Wanted,
        commands: &mut Vec<Command>,
    ) -> usize {
        let peer = connected_peer(&mut self.peers, id);
        let (pace, in_flight) = match &mut peer.supply {
            Supply::ChokesUs => return 0,
            Supply::Serves { pace, in_flight } => (pace, in_flight),
        };
        let max_requests = match pace {
            Pace::Full => self.config.requests_per_peer.get(),
            Pace::Probe { stalled: _ } => 1,
        };
        let free_slots = max_requests.saturating_sub(in_flight.count());
        if free_slots == 0 {
            return 0;
        }
        let blocks: &mut dyn Iterator<Item = BlockId> = match wanted {
            Wanted::Unrequested => {
                &mut iter::from_fn(|| self.states.request_new(id, &peer.has, &self.availability))
            }
            Wanted::Copies => {
                let max_requesters = self.config.end_game_requesters;
                &mut self.states.request_copies(id, &peer.has, max_requesters)
            }
        };
        let mut requested = 0;
        while requested < free_slots
            && peer.download_limit.has_room(now)
            && let Some(block) = blocks.next()
        {
            let size = self.geometry.wire_range(block).length;
            peer.download_limit.take(now, size);
            commands.push(Command::Send(id, ToPeer::Request(block)));
            requested += 1;
        }
        in_flight.requested(requested, now);
        requested
    }

    /// All peers that serve us, in the order in which they may choose blocks: the ones
    /// with the fewest requests first, and the fastest of those. Otherwise a few slow
    /// peers could get all that a limit allows. The stalled ones go last, in turn.
    fn everyone(&self) -> Vec<SessionId> {
        let mut ranked = Vec::with_capacity(self.peers.len());
        for (id, peer) in &self.peers {
            match peer.supply {
                Supply::ChokesUs => {}
                Supply::Serves { pace, in_flight } => {
                    let speed = peer.download.rate();
                    ranked.push((pace, in_flight.count(), Reverse(speed), *id));
                }
            }
        }
        ranked.sort_unstable();
        ranked.into_iter().map(|(_, _, _, id)| id).collect()
    }

    /// The pace of a peer that `PieceStates` has a request for, and its requests.
    fn serving(&mut self, id: SessionId) -> (&mut Pace, &mut InFlight) {
        match &mut connected_peer(&mut self.peers, id).supply {
            Supply::ChokesUs => panic!("a peer that chokes us was asked for a block"),
            Supply::Serves { pace, in_flight } => (pace, in_flight),
        }
    }
}

/// For a session that we know has not ended. One that an event names may have.
fn connected_peer(peers: &mut BTreeMap<SessionId, Peer>, id: SessionId) -> &mut Peer {
    peers
        .get_mut(&id)
        .expect("a session is forgotten once it ends")
}
