//! When to look for peers, what to download from whom, and whom to serve. No I/O
//! happens here.

mod addresses;
mod availability;
mod backoff;
mod choker;
pub mod config;
mod connections;
pub mod event;
mod finding;
pub mod order;
mod outbox;
mod peer;
mod piece_states;
mod rate_limit;
mod search_waits;
mod serving;
mod shutdown;
#[cfg(test)]
mod simulation;
pub mod stats;
mod stores;
#[cfg(test)]
mod tests;
mod tracker_group;
mod uploads;

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::iter;
use std::mem;
use std::sync::Arc;
use std::time::Duration;

use log::{info, warn};
use rand::rngs::StdRng;
use tokio::time::Instant;
use tokio_util::bytes::Bytes;

use crate::geometry::{BlockId, Geometry, PieceIndex, PieceSet};
use crate::metainfo::Visibility;
use addresses::Addresses;
use availability::Availability;
use choker::Choker;
use config::SwarmConfig;
use connections::Connections;
use event::{Command, Event, FromPeer, SessionId, ToPeer, TrackerId};
use peer::{InFlight, Interest, Link, Pace, Peer, Service, Supply};
use piece_states::{Delivery, PieceStates};
use rate_limit::RateLimit;
use search_waits::SearchWaits;
use shutdown::Shutdown;
use stats::{Phase, RateMeter, Stats, Traffic};
use stores::Stores;
use tracker_group::TrackerGroup;

/// 30 years, which is as good as never. The time of a tick has to fit in an [`Instant`].
const MAX_TICK_INTERVAL: Duration = Duration::from_hours(30 * 365 * 24);

/// Turns what happens into what to do about it.
///
/// It knows every session and every piece, and does nothing by itself: the
/// caller reports each [`Event`] and carries out the [`Command`]s, in order.
pub struct Swarm {
    geometry: Arc<Geometry>,
    config: SwarmConfig,
    shutdown: Shutdown,
    states: PieceStates,
    /// The complete pieces of `states`
    stores: Stores,
    /// The limit on what we ask all peers for together. A download has no other brake:
    /// whatever we ask for, the peers send as fast as they can.
    ///
    /// Each peer has a limit of its own too. Both have to agree with `states`: a request
    /// takes its size from them, and gives it back if we stop waiting for the block.
    download_limit: RateLimit,
    /// The limit on what we read for all peers together. Nothing is given back to it, or
    /// a peer could make the disk read any amount, by asking for blocks and cancelling.
    upload_limit: RateLimit,
    /// How many blocks were read for peers
    reads: u64,
    /// When a limit that holds something back has room again
    room_at: Option<Instant>,
    /// The sum of what all `peers` have
    availability: Availability,
    /// The connections that are not ready yet
    connections: Connections,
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
    /// When the last tick was, or when we started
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

/// For whom there may be more to do after an event. Every event has to answer this, so
/// that no peer is left idle while there is a block that it or we could send.
enum Refill {
    Nobody,
    /// These may have free request slots
    Requests(Vec<SessionId>),
    /// A block that this one asked for may be read now
    Reads(SessionId),
    /// Both, for all peers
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
        sources: PeerSources,
        rng: StdRng,
        now: Instant,
    ) -> Self {
        let max_storing = config.downloading.max_storing(&geometry);
        let tracker_groups = sources.tracker_groups.into_iter();
        Self {
            shutdown: Shutdown::new(),
            states: PieceStates::new(
                Arc::clone(&geometry),
                have,
                config.downloading.piece_order,
                max_storing,
            ),
            stores: Stores::new(config.downloading.max_concurrent_stores),
            download_limit: RateLimit::new(config.downloading.rates.total),
            upload_limit: RateLimit::new(config.uploading.rates.total),
            reads: 0,
            room_at: None,
            availability: Availability::new(&geometry),
            connections: Connections::new(),
            peers: BTreeMap::new(),
            addresses: Addresses::new(
                config.connecting.first_redial,
                config.connecting.max_failed_dials,
                config.connecting.max_addresses,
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
            choker: Choker::new(config.uploading.slots, config.uploading.rounds_per_rotation),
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
            Event::Announced {
                tracker,
                interval,
                token,
                peers,
            } => {
                if let Some(group) = self.announcing_to(tracker) {
                    group.answered(now, interval, token);
                }
                self.shutdown.answered(tracker);
                self.found(now, &peers, &mut commands);
                Refill::Nobody
            }
            Event::AnnounceFailed(tracker) => {
                self.announce_failed(now, tracker, &mut commands);
                Refill::Nobody
            }
            Event::SearchEnded => {
                if let Some(waits) = &mut self.search_waits {
                    waits.ended(now);
                }
                Refill::Nobody
            }
            Event::PeerFound(addr) => {
                self.found(now, &[addr], &mut commands);
                Refill::Nobody
            }
            Event::Incoming(addr) => {
                self.incoming(now, addr, &mut commands);
                Refill::Nobody
            }
            Event::Connected(id) => {
                self.connected(now, id, &mut commands);
                Refill::Nobody
            }
            Event::ConnectFailed(id) => {
                self.connect_failed(now, id, &mut commands);
                Refill::Nobody
            }
            Event::Disconnected(id) => self.disconnected(now, id, &mut commands),
            Event::Received(id, message) => self.received(now, id, message, &mut commands),
            Event::Sent(id, messages) => self.sent(now, id, messages),
            Event::BlockRead { to, range, data } => self.block_read(to, range, data, &mut commands),
            Event::ReadFailed { to, range, reason } => {
                self.read_failed(to, range, &reason, &mut commands)
            }
            Event::PieceStored(piece) => self.stored(piece, &mut commands),
            Event::PieceCorrupt(piece) => {
                self.stores.ended();
                self.states.corrupt(piece);
                Refill::Everyone
            }
            Event::StoreFailed(error) => {
                self.store_failed(error, &mut commands);
                Refill::Nobody
            }
            Event::WakeUp if now >= self.next_tick() => self.tick(now, &mut commands),
            // For a limit that has room: the check below is for every event
            Event::WakeUp => Refill::Nobody,
            Event::Stop => {
                self.stop(&mut commands);
                Refill::Nobody
            }
        };
        while let Some((piece, data)) = self.stores.start() {
            commands.push(Command::Store { piece, data });
        }
        // Whatever the event was: no block should wait for `WakeUp` when we are here now
        let refill = if self.room_at.is_some_and(|time| time <= now) {
            self.room_at = None;
            Refill::Everyone
        } else {
            refill
        };
        match refill {
            Refill::Nobody => {}
            Refill::Requests(ids) => self.request_from(now, ids, &mut commands),
            Refill::Reads(id) => self.read_for(now, vec![id], &mut commands),
            Refill::Everyone => {
                self.request_from(now, self.everyone(), &mut commands);
                self.read_for(now, self.peers.keys().copied().collect(), &mut commands);
            }
        }
        self.told(now, &mut commands);
        self.go_on_stopping(&mut commands);
        commands
    }

    /// When [`Event::WakeUp`] has to come: at the next tick, or before that if a speed
    /// limit holds something back and has room sooner.
    pub fn next_wakeup(&self) -> Instant {
        earliest(self.room_at, self.next_tick())
    }

    fn next_tick(&self) -> Instant {
        self.last_tick + self.config.tick_interval.min(MAX_TICK_INTERVAL)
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
        peer.heard_at = now;
        match message {
            FromPeer::Choke => match peer.supply {
                Supply::ChokesUs => Refill::Nobody,
                Supply::Serves { .. } => {
                    peer.supply = Supply::ChokesUs;
                    self.release(now, id);
                    Refill::Everyone
                }
            },
            FromPeer::Unchoke => match peer.supply {
                Supply::ChokesUs => {
                    peer.supply = Supply::Serves {
                        pace: Pace::Full,
                        in_flight: InFlight::Nothing,
                    };
                    Refill::Requests(vec![id])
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
            FromPeer::Request(range) => {
                match peer.service() {
                    Service::WeServe if self.states.have().contains(range.piece()) => {
                        peer.uploads.add(range, self.config.uploading.max_requests);
                    }
                    Service::WeServe | Service::WeChoke => {}
                }
                Refill::Reads(id)
            }
            FromPeer::Cancel(range) => {
                peer.uploads.cancel(range);
                peer.send_blocks(id, commands);
                Refill::Reads(id)
            }
            FromPeer::KeepAlive => Refill::Nobody,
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
                    peer.set_our_interest(id, Interest::Interested, commands);
                }
            }
        }
        self.hang_up_on_seeders(&[id], commands);
        Refill::Requests(vec![id])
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
        let others = match self.states.deliver(from, block, data) {
            // Such as a copy that crossed our cancel. The peer did deliver, but its
            // clock and pace stay as they are: we can't tell this from data that
            // we never asked for.
            Delivery::Unexpected => {
                // If anything was taken for it, that was given back
                let size = self.geometry.wire_range(block).length;
                let peer = connected_peer(&mut self.peers, from);
                rate_limit::take(
                    &mut self.download_limit,
                    &mut peer.download_limit,
                    now,
                    size,
                );
                return Refill::Nobody;
            }
            Delivery::Accepted { others } => others,
            Delivery::Completed { others, data } => {
                self.stores.add(block.piece(), data);
                others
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
            self.give_back(now, *other, block);
            let peer = connected_peer(&mut self.peers, *other);
            peer.send(*other, ToPeer::Cancel(block), commands);
        }
        Refill::Requests(iter::once(from).chain(others).collect())
    }

    /// We have `piece` now.
    fn stored(&mut self, piece: PieceIndex, commands: &mut Vec<Command>) -> Refill {
        self.stores.ended();
        self.states.stored(piece);
        let have = self.states.have();
        commands.reserve(self.peers.len());
        for (id, peer) in &mut self.peers {
            peer.send(*id, ToPeer::Have(piece), commands);
            // Only its owners can have run out of pieces we need
            if peer.has.contains(piece) && peer.has.is_subset(have) {
                peer.set_our_interest(*id, Interest::NotInterested, commands);
            }
        }
        let ids: Vec<_> = self.peers.keys().copied().collect();
        self.hang_up_on_seeders(&ids, commands);
        match self.phase() {
            Phase::Leeching => {}
            // This was the last piece, because there is nothing to store afterwards
            Phase::Seeding => {
                info!("the download is complete");
                commands.push(Command::Publish(self.stats()));
            }
        }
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
                // Or we would dial it again
                self.addresses.forget(peer.addr);
                self.hang_up(*id, "has every piece too", commands);
            }
        }
    }

    /// Does what waits for the next tick: rates, stats, hanging up on peers that are silent
    /// or don't read, keep-alives, choking rounds, announcing, searching, dialing again, and
    /// stalls.
    fn tick(&mut self, now: Instant, commands: &mut Vec<Command>) -> Refill {
        if self.shutdown.is_finished() {
            return Refill::Nobody;
        }
        let last_tick = mem::replace(&mut self.last_tick, now);
        let elapsed = now - last_tick;
        for peer in self.peers.values_mut() {
            peer.download.sample(elapsed);
            peer.upload.sample(elapsed);
        }
        commands.push(Command::Publish(self.stats()));
        self.check_connections(now, last_tick, commands);

        let interval = self.config.uploading.choking_interval;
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
        Refill::Everyone
    }

    /// One choking round: chooses anew whom to serve.
    fn rechoke(&mut self, commands: &mut Vec<Command>) {
        let phase = self.phase();
        let interested = self
            .peers
            .iter()
            .filter(|(_, peer)| peer.link == Link::Open)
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
            peer.set_service(*id, service, commands);
        }
    }

    /// Takes back all requests of the peers that make us wait too long, so that
    /// others can have them.
    fn release_stalled(&mut self, now: Instant, commands: &mut Vec<Command>) {
        let mut stalled = Vec::new();
        let open = self.peers.iter_mut();
        for (id, peer) in open.filter(|(_, peer)| peer.link == Link::Open) {
            let (pace, in_flight) = match &mut peer.supply {
                Supply::ChokesUs => continue,
                Supply::Serves { pace, in_flight } => (pace, in_flight),
            };
            let waiting = in_flight.waiting(now);
            if waiting.is_none_or(|time| time < self.config.downloading.stall_timeout) {
                continue;
            }
            warn!("{id:?} has stalled, taking back its requests");
            *pace = Pace::Probe { stalled: now };
            *in_flight = InFlight::Nothing;
            stalled.push(*id);
        }
        for id in stalled {
            let released = self.release(now, id).into_iter();
            commands.extend(released.map(|block| Command::Send(id, ToPeer::Cancel(block))));
        }
    }

    /// `from` will not deliver what it was asked for. Returns those blocks.
    fn release(&mut self, now: Instant, from: SessionId) -> Vec<BlockId> {
        let released = self.states.release(from);
        for block in &released {
            self.give_back(now, from, *block);
        }
        released
    }

    /// We no longer wait for `block` from `id`.
    fn give_back(&mut self, now: Instant, id: SessionId, block: BlockId) {
        let size = self.geometry.wire_range(block).length;
        let peer = connected_peer(&mut self.peers, id);
        rate_limit::give_back(&mut self.download_limit, &mut peer.download_limit, size);
        // What is held back may go now
        self.room_at = self.room_at.map(|_| now);
    }

    /// Asks the peers in `ids` for as many blocks as they have free slots, and as the
    /// limits allow.
    fn request_from(&mut self, now: Instant, mut ids: Vec<SessionId>, commands: &mut Vec<Command>) {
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
        let (pace, in_flight) = match (peer.link, &mut peer.supply) {
            (Link::HungUp, _) | (Link::Open, Supply::ChokesUs) => return 0,
            (Link::Open, Supply::Serves { pace, in_flight }) => (pace, in_flight),
        };
        let max_requests = match pace {
            Pace::Full => self.config.downloading.requests_per_peer.get(),
            Pace::Probe { stalled: _ } => 1,
        };
        let free_slots = max_requests.saturating_sub(in_flight.count());
        if free_slots == 0 {
            return 0;
        }
        // Only to save time: finding copies is costly. The loop below asks again, because
        // every request takes some of the room.
        if let Some(time) = rate_limit::room_at(&self.download_limit, &peer.download_limit, now) {
            self.room_at = Some(earliest(self.room_at, time));
            return 0;
        }
        let blocks: &mut dyn Iterator<Item = BlockId> = match wanted {
            Wanted::Unrequested => {
                &mut iter::from_fn(|| self.states.request_new(id, &peer.has, &self.availability))
            }
            Wanted::Copies => {
                let max_requesters = self.config.downloading.end_game_requesters;
                &mut self.states.request_copies(id, &peer.has, max_requesters)
            }
        };
        let mut requested = 0;
        while requested < free_slots {
            if let Some(time) = rate_limit::room_at(&self.download_limit, &peer.download_limit, now)
            {
                self.room_at = Some(earliest(self.room_at, time));
                break;
            }
            let Some(block) = blocks.next() else {
                break;
            };
            let size = self.geometry.wire_range(block).length;
            rate_limit::take(
                &mut self.download_limit,
                &mut peer.download_limit,
                now,
                size,
            );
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

fn earliest(room_at: Option<Instant>, time: Instant) -> Instant {
    room_at.map_or(time, |room_at| room_at.min(time))
}

/// For a session that we know has not ended. One that an event names may have.
fn connected_peer(peers: &mut BTreeMap<SessionId, Peer>, id: SessionId) -> &mut Peer {
    peers
        .get_mut(&id)
        .expect("a session is forgotten once it ends")
}
