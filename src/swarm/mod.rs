//! When to look for peers, what to download from whom, and whom to serve. No I/O
//! happens here.

mod addresses;
mod availability;
mod backoff;
mod choker;
pub mod config;
mod connections;
mod customer;
mod downloading;
pub mod event;
mod finding;
pub mod order;
mod outbox;
mod peer;
mod peers;
mod piece_states;
mod rate_limit;
mod search_waits;
mod shutdown;
#[cfg(test)]
mod simulation;
pub mod stats;
mod stores;
#[cfg(test)]
mod tests;
mod tracker_group;
mod uploading;
mod uploads;

use std::iter;
use std::mem;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use log::info;
use rand::rngs::StdRng;
use tokio::time::Instant;

use crate::geometry::{Geometry, PieceIndex, PieceSet};
use crate::metainfo::Visibility;
use config::SwarmConfig;
use connections::Connections;
use downloading::Downloading;
use event::{Announce, Command, Event, FromPeer, Progress, SessionId, ToPeer, TrackerId};
use finding::Finder;
use peer::{Interest, Peer};
use peers::Peers;
use shutdown::Shutdown;
use stats::{Phase, RateMeter, Stats, Traffic};
use tracker_group::DueAnnounce;
use uploading::Uploading;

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
    connections: Connections,
    peers: Peers,
    finder: Finder,
    downloading: Downloading,
    uploading: Uploading,
    /// When the last tick was, or when we started
    last_tick: Instant,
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
        Self {
            shutdown: Shutdown::Running,
            connections: Connections::new(config.connecting.clone()),
            peers: Peers::new(&config.connecting, geometry.total_pieces()),
            finder: Finder::new(sources, &config.announcing, &config.searching),
            downloading: Downloading::new(Arc::clone(&geometry), config.downloading.clone(), have),
            uploading: Uploading::new(config.uploading.clone(), rng, now),
            last_tick: now,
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
                self.finder.answered(now, tracker, interval, token);
                self.shutdown.answered(tracker);
                self.connections.found(now, &peers, &mut commands);
                Refill::Nobody
            }
            Event::AnnounceFailed(tracker) => {
                self.announce_failed(now, tracker, &mut commands);
                Refill::Nobody
            }
            Event::SearchEnded => {
                self.finder.search_ended(now);
                Refill::Nobody
            }
            Event::PeerFound(addr) => {
                self.connections.found(now, &[addr], &mut commands);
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
                // A session that is ready ends with `Disconnected`
                if self.connections.is_connecting(id) {
                    self.connections.ended(now, id, &mut commands);
                }
                Refill::Nobody
            }
            Event::Disconnected(id) => self.disconnected(now, id, &mut commands),
            Event::Received(id, message) => self.received(now, id, message, &mut commands),
            Event::Sent(id, messages) => self.uploading.sent(now, id, messages, &mut self.peers),
            Event::BlockRead { to, range, data } => {
                self.uploading
                    .block_read(to, range, data, &mut self.peers, &mut commands)
            }
            Event::ReadFailed { to, range, reason } => {
                self.uploading
                    .read_failed(to, range, &reason, &mut self.peers, &mut commands)
            }
            Event::PieceStored(piece) => self.stored(piece, &mut commands),
            Event::PieceCorrupt(piece) => {
                self.downloading.corrupt(piece);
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
        self.downloading.start_stores(&mut commands);
        // Whatever the event was: no block should wait for `WakeUp` when we are here now.
        // Both are asked every time: one that is left out would stay due
        let downloads_reopened = self.downloading.has_reopened(now);
        let uploads_reopened = self.uploading.has_reopened(now);
        let refill = if downloads_reopened || uploads_reopened {
            Refill::Everyone
        } else {
            refill
        };
        match refill {
            Refill::Nobody => {}
            Refill::Requests(ids) => {
                self.downloading
                    .request_from(now, ids, &mut self.peers, &mut commands)
            }
            Refill::Reads(id) => {
                self.uploading
                    .read_for(now, vec![id], &mut self.peers, &mut commands)
            }
            Refill::Everyone => {
                self.downloading
                    .request_from_all(now, &mut self.peers, &mut commands);
                let ids = self.peers.ids().collect();
                self.uploading
                    .read_for(now, ids, &mut self.peers, &mut commands);
            }
        }
        self.peers.told(now, &mut commands);
        self.go_on_stopping(&mut commands);
        commands
    }

    /// When [`Event::WakeUp`] has to come: at the next tick, or before that if a speed
    /// limit holds something back and has room sooner.
    pub fn next_wakeup(&self) -> Instant {
        let room_at = [self.downloading.room_at(), self.uploading.room_at()];
        room_at
            .into_iter()
            .flatten()
            .fold(self.next_tick(), Instant::min)
    }

    fn next_tick(&self) -> Instant {
        self.last_tick + self.config.tick_interval.get().min(MAX_TICK_INTERVAL)
    }

    /// How things are now, with the rates as of the last tick. This goes over every
    /// piece, so it is not for every event.
    fn stats(&self) -> Stats {
        Stats {
            connected_peers: self.peers.len(),
            download: Traffic {
                bytes: self.downloading.downloaded(),
                rate: RateMeter::total(self.peers.iter().map(|(_, peer)| &peer.download)),
            },
            upload: Traffic {
                bytes: self.uploading.uploaded(),
                rate: RateMeter::total(self.peers.iter().map(|(_, peer)| &peer.customer.rate)),
            },
            ..Stats::new(&self.geometry, self.downloading.have())
        }
    }

    /// Announces to the trackers that are due.
    fn announce(&mut self, now: Instant, commands: &mut Vec<Command>) {
        if !self.shutdown.is_running() {
            return;
        }
        let due = self.finder.announce(now);
        self.announce_to(due, self.config.announcing.timeout, commands);
    }

    /// Announces to each tracker in `due`.
    fn announce_to(&self, due: Vec<DueAnnounce>, timeout: Duration, commands: &mut Vec<Command>) {
        if due.is_empty() {
            return;
        }
        let progress = Progress::from(&self.stats());
        commands.extend(due.into_iter().map(|due| {
            let DueAnnounce {
                tracker,
                event,
                token,
            } = due;
            Command::Announce(Announce {
                tracker,
                event,
                progress,
                token,
                timeout,
            })
        }));
    }

    fn announce_failed(&mut self, now: Instant, tracker: TrackerId, commands: &mut Vec<Command>) {
        self.shutdown.answered(tracker);
        // Otherwise the group would say in the log when it tries again
        if self.shutdown.is_running() {
            self.finder.failed(now, tracker);
        }
        // The next tracker may be due at once
        self.announce(now, commands);
    }

    /// Searches the DHT if that is due. Has to be called at every tick, see
    /// [`Finder::search`].
    fn search(&mut self, now: Instant, commands: &mut Vec<Command>) {
        if !self.shutdown.is_running() {
            return;
        }
        let (connected_peers, phase) = (self.peers.len(), self.downloading.phase());
        self.finder.search(now, connected_peers, phase, commands);
    }

    /// A peer dialed us from `addr`.
    fn incoming(&mut self, now: Instant, addr: SocketAddr, commands: &mut Vec<Command>) {
        // Nothing comes after `Finish`
        if self.shutdown.is_finished() {
            return;
        }
        self.connections.incoming(now, addr, commands);
    }

    fn connected(&mut self, now: Instant, id: SessionId, commands: &mut Vec<Command>) {
        if !self.connections.is_connecting(id) {
            return;
        }
        self.connections.connected(now, id);
        let mut peer = Peer::new(now, &self.config);
        if !self.shutdown.is_running() {
            // We hung up while it was not ready
            peer.hang_up();
        }
        let have = self.downloading.have();
        if !have.is_empty() {
            peer.send(id, ToPeer::Bitfield(have.clone()), commands);
        }
        self.peers.insert(id, peer);
        self.downloading.connected(id);
    }

    fn disconnected(&mut self, now: Instant, id: SessionId, commands: &mut Vec<Command>) -> Refill {
        let Some(mut peer) = self.peers.remove(id) else {
            return Refill::Nobody;
        };
        self.downloading.disconnected(now, id, &mut peer);
        self.connections.ended(now, id, commands);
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
        let Some(peer) = self.peers.get_mut(id) else {
            return Refill::Nobody;
        };
        peer.heard_at = now;
        match message {
            FromPeer::Choke => self.downloading.choked(now, id, &mut self.peers),
            FromPeer::Unchoke => self.downloading.unchoked(id, &mut self.peers),
            // Whether we serve it is up to the next choking round
            FromPeer::Interested => {
                peer.customer.interest = Interest::Interested;
                Refill::Nobody
            }
            FromPeer::NotInterested => {
                peer.customer.interest = Interest::NotInterested;
                Refill::Nobody
            }
            FromPeer::Have(piece) => self.peer_has(id, iter::once(piece), commands),
            FromPeer::Bitfield(pieces) => self.peer_has(id, pieces.iter(), commands),
            FromPeer::Block { block, data } => {
                self.downloading
                    .delivered(now, id, block, data, &mut self.peers, commands)
            }
            FromPeer::Request(range) => {
                if self.downloading.have().contains(range.piece()) {
                    self.uploading.requested(id, range, &mut self.peers);
                }
                Refill::Reads(id)
            }
            FromPeer::Cancel(range) => {
                self.uploading
                    .cancelled(id, range, &mut self.peers, commands);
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
        self.downloading
            .peer_has(id, pieces, &mut self.peers, commands);
        self.hang_up_on_seeders(&[id], commands);
        Refill::Requests(vec![id])
    }

    /// We have `piece` now.
    fn stored(&mut self, piece: PieceIndex, commands: &mut Vec<Command>) -> Refill {
        self.downloading.stored(piece, &mut self.peers, commands);
        let ids: Vec<_> = self.peers.ids().collect();
        self.hang_up_on_seeders(&ids, commands);
        match self.downloading.phase() {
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
        match self.downloading.phase() {
            Phase::Leeching => return,
            Phase::Seeding => {}
        }
        for id in ids {
            if self.downloading.has_every_piece(*id) {
                // Or we would dial it again
                self.connections.forget(*id);
                self.peers.hang_up(*id, "has every piece too", commands);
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
        for (_, peer) in self.peers.iter_mut() {
            peer.download.sample(elapsed);
            peer.customer.rate.sample(elapsed);
        }
        commands.push(Command::Publish(self.stats()));
        self.peers.check_timeouts(now, last_tick, commands);

        let phase = self.downloading.phase();
        self.uploading
            .rechoke(now, phase, &mut self.peers, commands);

        self.announce(now, commands);
        self.search(now, commands);
        self.connections.dial(now, commands);
        self.downloading
            .release_stalled(now, &mut self.peers, commands);
        Refill::Everyone
    }
}
