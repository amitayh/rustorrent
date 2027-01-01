//! Random downloads: simulated peers and a simulated disk around a [`Swarm`].
//!
//! The swarm is judged only by its commands, and by the [`Phase`] it says it is in.
//! [`Rules`] says what it may do and what it has to do, but not which blocks it
//! should choose. [`Customers`] says the same for what the peers ask of us, [`Places`] for
//! the connections, [`Disk`] for complete pieces, and [`Stopping`] for the end.

mod customers;
mod disk;
mod places;
mod stopping;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Display;
use std::iter;
use std::mem;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use rand::rngs::StdRng;
use rand::seq::{IndexedRandom, IteratorRandom};
use rand::{Rng, SeedableRng};
use tokio::time::Instant;
use tokio_util::bytes::Bytes;

use super::config::{
    AnnounceConfig, ConnectConfig, DownloadConfig, SearchConfig, SwarmConfig, UploadConfig,
};
use super::connections::Origin;
use super::event::{
    Announce, AnnounceEvent, Command, Event, FromPeer, SessionId, StoreError, ToPeer, TrackerId,
    TrackerIds, TrackerToken,
};
use super::order::PieceOrder;
use super::peer::Interest;
use super::stats::{Phase, Stats};
use super::{PeerSources, Swarm};
use crate::core::{MaxRate, NonZeroDuration, Rates, TransferRate};
use crate::fixtures::{at_most, non_zero_duration};
use crate::geometry::tests::geometry;
use crate::geometry::{BLOCK_SIZE, BlockId, ByteRange, Geometry, PieceIndex, PieceSet};
use crate::message::WireRange;
use crate::metainfo::Visibility;
use crate::piece_data::PieceData;
use customers::{Customers, contents};
use disk::Disk;
use places::Places;
use stopping::{STOP_TIMEOUT, Stopping};

/// How many downloads to simulate with each [`PieceOrder`] and each of [`Ends`]
const SEEDS: u64 = 500;

const MAX_PIECES: usize = 20;
const MAX_BLOCKS_PER_PIECE: usize = 5;
const MAX_PEERS: usize = 8;

/// Shorter than by default, because every stall takes many steps
const STALL_TIMEOUT: Duration = Duration::from_secs(5);

/// Shorter than by default too, because the download may have to wait for it
const FIRST_REDIAL: NonZeroDuration = non_zero_duration(Duration::from_secs(1));

/// Short enough for several rounds of announces in every download
const ANNOUNCING: AnnounceConfig = AnnounceConfig {
    first_retry: non_zero_duration(Duration::from_secs(1)),
    max_retry: Duration::from_secs(4),
    max_interval: Duration::from_secs(5),
    timeout: Duration::from_secs(15),
    stop_timeout: STOP_TIMEOUT,
};

/// The same for the searches of the DHT
const SEARCHING: SearchConfig = SearchConfig {
    interval: Duration::from_secs(5),
    first_retry: non_zero_duration(Duration::from_secs(1)),
};

/// So that whom we serve changes several times in every download
const CHOKING_INTERVAL: Duration = Duration::from_secs(2);

/// How long a download may take in simulated time. Of 99,112, all but 5 took less than two
/// thirds of this, and the slowest took 93%. In those 5, the seeder waited while other
/// peers had all the places. Only 27,637 of the 99,112 were complete: the others were ended
/// early.
const TIME_LIMIT: Duration = STALL_TIMEOUT.saturating_mul(800);

/// The same for a download with a limit on the rate
const SLOW_TIME_LIMIT: Duration = STALL_TIMEOUT.saturating_mul(4000);

/// By how many bytes the swarm and [`Rules`] may disagree on what a limit allows, because
/// they don't round the same
const ROUNDING: f64 = 1.0;

/// What is hard to get right, and has to happen often for this to prove anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Case {
    /// A block was requested from one more peer, in end game
    Copy,
    /// A copy was cancelled because another peer was faster
    CancelledCopy,
    Stall,
    CorruptPiece,
    /// A block arrived that the swarm was no longer waiting for
    LateBlock,
    /// So many pieces were being stored that the next one could not start
    StoringLimit,
    /// An address was due while there were enough peers, and was dialed later
    PeerLimit,
    /// The same because there were too many connections
    DialWaitedForPlace,
    /// An address was dialed again, after it failed or its peer left
    Redial,
    /// An answer of a tracker brought an address that was not known
    AnnouncedPeers,
    /// A peer dialed us while there were too many connections
    Refused,
    /// A peer that dialed us was let in, but didn't shake hands
    FailedAccept,
    /// A peer with every piece was hung up on, because we have them too
    HangUp,
    /// A peer could have been asked for a block, if there were no limit on the rate
    RateLimit,
    /// Something else happened after a limit had room again, and a block was requested or
    /// read
    LateWakeUp,
    /// A block could have been read for a peer, if there were no limit on the rate
    UploadLimit,
    /// A peer no longer wanted a block that was being read, or we choked it
    CancelledRead,
    FailedRead,
    /// A block was read before one that the peer had asked for earlier
    ReadsOutOfOrder,
    /// A peer was hung up on because nothing came from it
    Silent,
    /// The same because it took nothing of what we sent
    NotReading,
    /// The same because too many messages waited for it
    TooMuchUnsent,
    /// An announce failed, and another tracker of the group was tried at once
    NextTracker,
    /// A tracker that had answered was announced to again
    AnnounceAgain,
    /// The DHT was searched again
    SearchAgain,
    /// A piece was complete while the disk had enough others
    StoreWaited,
    /// The client was told to stop before it had every piece
    StoppedHalfway,
    /// A piece could not be written, which ended the client
    StoreFailed,
    /// The same after it was told to stop
    StoreFailedWhileStopping,
    /// A tracker answered for the first time after that
    AnsweredAfterStop,
}

#[test]
fn every_random_download_finishes_rarest_first() {
    finish_random_downloads(PieceOrder::RarestFirst);
}

#[test]
fn every_random_download_finishes_in_order() {
    finish_random_downloads(PieceOrder::InOrder);
}

fn finish_random_downloads(order: PieceOrder) {
    let cases = simulate(order, Ends::WhenDone);
    for case in [
        Case::Copy,
        Case::CancelledCopy,
        Case::Stall,
        Case::CorruptPiece,
        Case::LateBlock,
        Case::StoringLimit,
        Case::PeerLimit,
        Case::DialWaitedForPlace,
        Case::Redial,
        Case::AnnouncedPeers,
        Case::Refused,
        Case::FailedAccept,
        Case::HangUp,
        Case::RateLimit,
        Case::LateWakeUp,
        Case::UploadLimit,
        Case::CancelledRead,
        Case::FailedRead,
        Case::ReadsOutOfOrder,
        Case::Silent,
        Case::NotReading,
        Case::TooMuchUnsent,
        Case::NextTracker,
        Case::AnnounceAgain,
        Case::SearchAgain,
        Case::StoreWaited,
    ] {
        assert_often(case, &cases);
    }

    // These are short, so most other cases are rare in them
    let mut cases = Vec::new();
    for ends in [Ends::Early, Ends::WhileStoring, Ends::WhenStoreFails] {
        cases.append(&mut simulate(order, ends));
    }
    for case in [
        Case::StoppedHalfway,
        Case::StoreFailed,
        Case::StoreFailedWhileStopping,
        Case::AnsweredAfterStop,
    ] {
        assert_often(case, &cases);
    }
}

/// Returns all the cases that came up.
fn simulate(order: PieceOrder, ends: Ends) -> Vec<Case> {
    let mut cases = Vec::new();
    for seed in 0..SEEDS {
        let mut simulation = Simulation::new(seed, order, ends);
        simulation.run();
        let rules = &mut simulation.rules;
        cases.append(&mut rules.cases);
        cases.append(&mut rules.customers.cases);
        cases.append(&mut rules.places.cases);
        cases.append(&mut rules.disk.cases);
    }
    cases
}

fn assert_often(case: Case, cases: &[Case]) {
    let count = cases.iter().filter(|other| **other == case).count();
    println!("{case:?}: {count}");
    assert!(
        count as u64 >= SEEDS / 2,
        "{case:?} happened only {count} times"
    );
}

/// What ends the client.
#[derive(Debug, Clone, Copy)]
enum Ends {
    /// It is told to stop, some time after the last piece.
    WhenDone,
    /// It is told to stop at a random moment. After that, many pieces can't be written.
    Early,
    /// The same, but at a moment when a piece is complete and not on disk
    WhileStoring,
    /// A piece that can't be written, if there is one. Then it is told to stop too.
    WhenStoreFails,
}

/// One download, from the first peer until the client has ended.
struct Simulation {
    seed: u64,
    order: PieceOrder,
    ends: Ends,
    /// How many steps it takes until the client is told to stop, unless something else
    /// ends it before that
    steps_left: Option<u32>,
    rng: StdRng,
    geometry: Arc<Geometry>,
    swarm: Swarm,
    rules: Rules,
    /// The peers that will come, in this order
    newcomers: Vec<(Role, Dialer)>,
    peers: Vec<Peer>,
    /// The addresses that the next answer of a tracker brings
    unannounced: Vec<SocketAddr>,
    /// The pieces that the disk has not answered for
    disk: Vec<(PieceIndex, PieceData)>,
    /// The blocks that the disk is reading, some of them for sessions that have ended
    reads: Vec<(SessionId, ByteRange)>,
    started: Instant,
    now: Instant,
}

impl Simulation {
    fn new(seed: u64, order: PieceOrder, ends: Ends) -> Self {
        let mut rng = StdRng::seed_from_u64(seed);
        let geometry = Arc::new(random_geometry(&mut rng));
        let newcomers: Vec<_> = random_roles(&mut rng)
            .into_iter()
            .map(|role| (role, random_dialer(role, &mut rng)))
            .collect();
        let (peers, connections) = random_places(&newcomers, &mut rng);
        // Low, so that they are reached often
        let limits = Limits {
            peers,
            connections,
            requests_per_peer: rng.random_range(1..=6),
            end_game_requesters: rng.random_range(1..=3),
            storing: rng.random_range(1..=3),
            stores: rng.random_range(1..=2),
            download_rates: Rates {
                total: random_rate(&mut rng),
                per_peer: random_rate(&mut rng),
            },
            tick_interval: rng.random_range(Duration::from_millis(100)..Duration::from_secs(4)),
            upload_rates: Rates {
                total: random_rate(&mut rng),
                per_peer: random_rate(&mut rng),
            },
        };
        let uploading = UploadConfig {
            rates: limits.upload_rates,
            max_requests: NonZeroUsize::new(rng.random_range(1..=6)).unwrap(),
            reads_ahead: NonZeroUsize::new(rng.random_range(1..=4)).unwrap(),
            ..UploadConfig::default()
        };
        let connecting = random_connecting(connections, &mut rng);
        let tracker_groups = random_tracker_groups(&mut rng);
        let visibility = random_visibility(&mut rng);
        let first_piece = geometry.piece(0).unwrap();
        let config = SwarmConfig {
            announcing: ANNOUNCING,
            searching: SEARCHING,
            connecting: ConnectConfig {
                max_peers: NonZeroUsize::new(limits.peers).unwrap(),
                first_redial: FIRST_REDIAL,
                // No address is found twice, so none may be forgotten
                max_failed_dials: NonZeroU32::MAX,
                ..connecting.clone()
            },
            downloading: DownloadConfig {
                rates: limits.download_rates,
                requests_per_peer: NonZeroUsize::new(limits.requests_per_peer).unwrap(),
                end_game_requesters: NonZeroUsize::new(limits.end_game_requesters).unwrap(),
                piece_order: order,
                max_storing_bytes: limits.storing * geometry.piece_size(first_piece),
                max_concurrent_stores: NonZeroUsize::new(limits.stores).unwrap(),
                stall_timeout: STALL_TIMEOUT,
            },
            uploading: UploadConfig {
                slots: NonZeroUsize::new(2).unwrap(),
                choking_interval: CHOKING_INTERVAL,
                ..uploading.clone()
            },
            tick_interval: non_zero_duration(limits.tick_interval),
            ..SwarmConfig::default()
        };
        let steps_left = match ends {
            Ends::WhenDone | Ends::WhenStoreFails => None,
            // Often early, when little has happened yet
            Ends::Early => Some(2f64.powf(rng.random_range(0.0..7.0)) as u32),
            Ends::WhileStoring => Some(rng.random_range(0..50)),
        };
        let now = Instant::now();
        Self {
            seed,
            order,
            ends,
            steps_left,
            swarm: Swarm::new(
                Arc::clone(&geometry),
                config,
                geometry.no_pieces(),
                PeerSources {
                    tracker_groups: tracker_groups.clone(),
                    visibility,
                },
                StdRng::seed_from_u64(seed),
                now,
            ),
            rules: Rules::new(
                Arc::clone(&geometry),
                limits,
                connecting,
                uploading,
                tracker_groups,
                visibility,
                now,
            ),
            geometry,
            rng,
            newcomers,
            peers: Vec::new(),
            unannounced: Vec::new(),
            disk: Vec::new(),
            reads: Vec::new(),
            started: now,
            now,
        }
    }

    fn run(&mut self) {
        self.handle(Event::Started);
        for (role, dialer) in mem::take(&mut self.newcomers) {
            if self.rules.stopping.is_finished() {
                break;
            }
            self.add_peer(role, dialer);
            // Long enough for some to stop for good before the next one connects
            for _ in 0..self.rng.random_range(0..=60) {
                self.step();
            }
        }
        self.download();
        self.stop();
        while !self.rules.stopping.is_finished() {
            self.step();
        }
        self.come_late();
    }

    /// Goes on until the download is complete, or the client stops before that.
    fn download(&mut self) {
        let rates = self.rules.limits.download_rates;
        let time_limit = match (rates.total, rates.per_peer) {
            (MaxRate::Unlimited, MaxRate::Unlimited) => TIME_LIMIT,
            (MaxRate::AtMost(_), _) | (_, MaxRate::AtMost(_)) => SLOW_TIME_LIMIT,
        };
        while self.swarm.phase() == Phase::Leeching {
            if !self.rules.stopping.is_running() {
                return;
            }
            assert!(self.elapsed() < time_limit, "the download never finishes");
            self.step();
        }
        assert_eq!(
            self.rules.have.len(),
            self.geometry.total_pieces(),
            "seeding without all pieces"
        );
        // Seeders that come back have to be hung up on too
        for _ in 0..100 {
            self.step();
        }
    }

    fn stop(&mut self) {
        self.steps_left = None;
        self.handle(Event::Stop);
    }

    /// The rest of what the disk had to do reaches the swarm after the end.
    fn come_late(&mut self) {
        while let Some(event) = self.answer_from_disk() {
            self.handle(event);
        }
        while let Some(event) = self.answer_read() {
            self.handle(event);
        }
        self.now += Duration::from_hours(1);
        self.handle(Event::WakeUp);
        // A peer may dial us at any time. Not through the rules, which expect an answer.
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 6881);
        let commands = self.swarm.handle(self.now, Event::Incoming(addr));
        assert_eq!(commands, [], "after the end");
    }

    fn elapsed(&self) -> Duration {
        self.now - self.started
    }

    fn add_peer(&mut self, role: Role, dialer: Dialer) {
        let number = self.peers.len() as u8 + 1;
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, number)), 6881);
        let peer = Peer::new(role, dialer, addr, &self.geometry, &mut self.rng);
        self.peers.push(peer);
        let event = match dialer {
            Dialer::Peer => Event::Incoming(addr),
            // A tracker tells us later. Without one, the DHT finds it now.
            Dialer::Swarm | Dialer::Both => {
                if self.rules.has_trackers() {
                    self.unannounced.push(addr);
                    return;
                }
                Event::PeerFound(addr)
            }
        };
        self.handle(event);
    }

    /// A moment later, one random thing happens, unless the client has ended.
    fn step(&mut self) {
        if self.rules.stopping.is_finished() {
            return;
        }
        let later = self.now
            + self
                .rng
                .random_range(Duration::ZERO..Duration::from_millis(100));
        let counts = match self.ends {
            Ends::WhenDone | Ends::Early | Ends::WhenStoreFails => true,
            Ends::WhileStoring => !self.disk.is_empty(),
        };
        if let Some(steps) = &mut self.steps_left
            && counts
        {
            if *steps == 0 {
                self.now = later;
                self.stop();
                return;
            }
            *steps -= 1;
        }
        // About every second wake-up comes in time. Otherwise something else happens
        // first, a little after it was due.
        let wakeup = self.swarm.next_wakeup();
        if wakeup <= later && self.rng.random() {
            // It may be overdue already
            self.now = self.now.max(wakeup);
            self.handle(Event::WakeUp);
            return;
        }
        self.now = later;
        let event = match self.rng.random_range(0..40) {
            // Often too early
            0 => Some(Event::WakeUp),
            1 => self.answer_from_disk(),
            2 => self.end_connecting(),
            3 if !self.rules.hung_up.is_empty() => self.end_session(),
            4 if self.rules.announcing().next().is_some() => self.answer_announce(),
            5 if self.rules.is_searching() => Some(Event::SearchEnded),
            6..10 => self.answer_read(),
            10..16 => self.write(),
            _ => {
                let now = self.elapsed();
                let active = self.peers.iter_mut().filter(|peer| {
                    let is_awake = match peer.activity {
                        Activity::Awake => true,
                        Activity::PausedUntil(end) => end <= now,
                        Activity::StoppedForGood => false,
                    };
                    is_awake && (peer.session.is_some() || peer.can_dial_us(&self.rules.places))
                });
                let peer = active.choose(&mut self.rng);
                peer.and_then(|peer| peer.act(now, &self.geometry, &mut self.rng))
            }
        };
        if let Some(event) = event {
            self.handle(event);
        }
    }

    /// Verifies one of the pieces that wait for it.
    fn answer_from_disk(&mut self) -> Option<Event> {
        let index = (0..self.disk.len()).choose(&mut self.rng)?;
        let (piece, data) = self.disk.swap_remove(index);
        if self.store_fails() {
            let reason = format!("no space for {piece}");
            return Some(Event::StoreFailed(StoreError { piece, reason }));
        }
        let blocks = self.geometry.blocks(piece);
        let valid = blocks.map(|block| valid_data(&self.geometry, block));
        Some(if data.blocks().cloned().eq(valid) {
            Event::PieceStored(piece)
        } else {
            Event::PieceCorrupt(piece)
        })
    }

    fn store_fails(&mut self) -> bool {
        match self.ends {
            Ends::WhenDone => false,
            Ends::Early | Ends::WhileStoring => {
                !self.rules.stopping.is_running() && self.rng.random_ratio(2, 3)
            }
            Ends::WhenStoreFails => self.rng.random_ratio(1, 3),
        }
    }

    /// Reads one of the blocks for the peers, well or not.
    fn answer_read(&mut self) -> Option<Event> {
        let index = (0..self.reads.len()).choose(&mut self.rng)?;
        let (to, range) = self.reads.swap_remove(index);
        Some(if self.rng.random_ratio(1, 5) {
            let reason = "it is gone".into();
            Event::ReadFailed { to, range, reason }
        } else {
            let data = contents(range);
            Event::BlockRead { to, range, data }
        })
    }

    /// One of the sessions sends some of the messages that it has.
    fn write(&mut self) -> Option<Event> {
        let sessions = self.peers.iter_mut().flat_map(|peer| &mut peer.session);
        let busy = sessions.filter(|session| match session.appetite {
            Appetite::Reads => !session.unsent.is_empty(),
            Appetite::StoppedReading => false,
        });
        let session = busy.choose(&mut self.rng)?;
        let messages = self.rng.random_range(1..=session.unsent.len());
        for message in session.unsent.drain(..messages).collect::<Vec<_>>() {
            session.receive(message);
        }
        Some(Event::Sent(session.id, messages))
    }

    /// Ends one of the announces, well or not.
    fn answer_announce(&mut self) -> Option<Event> {
        let tracker = self.rules.announcing().choose(&mut self.rng)?;
        if self.rng.random_ratio(1, 4) {
            return Some(Event::AnnounceFailed(tracker));
        }
        // Often more than we accept, and sometimes less
        let interval = self
            .rng
            .random_range(Duration::ZERO..2 * ANNOUNCING.max_interval);
        let peers = mem::take(&mut self.unannounced);
        Some(Event::Announced {
            tracker,
            interval,
            token: random_token(&mut self.rng),
            peers,
        })
    }

    /// Ends one of the dials and accepts, well or not.
    fn end_connecting(&mut self) -> Option<Event> {
        let places = &self.rules.places;
        let (id, connecting) = places.connecting().choose(&mut self.rng)?;
        let mut peers = self.peers.iter_mut();
        let peer = peers.find(|peer| peer.addr == connecting.addr)?;
        // A peer has one session at most
        if peer.session.is_some() || self.rng.random_ratio(1, 3) {
            return Some(Event::ConnectFailed(id));
        }
        peer.connect(id, &mut self.rng);
        Some(Event::Connected(id))
    }

    /// Ends one of the sessions that the swarm hung up on.
    fn end_session(&mut self) -> Option<Event> {
        let id = *self.rules.hung_up.first()?;
        for peer in &mut self.peers {
            peer.session.take_if(|session| session.id == id);
        }
        Some(Event::Disconnected(id))
    }

    /// Tells the swarm about `event`, then checks its commands and carries them out.
    fn handle(&mut self, event: Event) {
        self.rules.observe(self.now, &event);
        let wakeup = self.swarm.next_wakeup();
        // Unless it was for a tick
        let late = event != Event::WakeUp && wakeup <= self.now && wakeup < self.rules.next_tick;
        let woken = event == Event::WakeUp;
        let commands = self.swarm.handle(self.now, event);
        let goes = |command: &Command| match command {
            Command::Send(_, message) => matches!(message, ToPeer::Request(_)),
            Command::Read { .. } => true,
            Command::Announce(_)
            | Command::SearchDht
            | Command::Dial { .. }
            | Command::Accept { .. }
            | Command::Refuse(_)
            | Command::Store { .. }
            | Command::HangUp(_)
            | Command::StopDiscovery
            | Command::Publish(_)
            | Command::Finish(_) => false,
        };
        if late && commands.iter().any(goes) {
            self.rules.cases.push(Case::LateWakeUp);
        }
        let mut published = None;
        for command in commands {
            let finished = self.rules.stopping.is_finished();
            assert!(!finished, "after the end: {command:?}");
            match command {
                Command::Announce(announce) => self.rules.check_announce(announce),
                Command::SearchDht => self.rules.check_search(),
                Command::Dial { id, addr, .. } => self.rules.places.check_dial(id, addr),
                Command::Accept { id, addr, .. } => self.rules.places.check_accept(id, addr),
                Command::Refuse(addr) => self.rules.places.check_refuse(addr),
                Command::Send(to, message) => {
                    self.rules.check_message(to, &message);
                    let mut sessions = self.peers.iter_mut().flat_map(|peer| &mut peer.session);
                    let session = sessions.find(|session| session.id == to);
                    session.unwrap().unsent.push_back(message);
                }
                Command::Read { to, range } => {
                    self.rules.customers.check_read(to, range);
                    self.reads.push((to, range));
                }
                Command::Store { piece, data } => {
                    self.rules.check_store(piece, &data);
                    self.disk.push((piece, data));
                }
                Command::HangUp(id) => self.rules.check_hang_up(id),
                Command::StopDiscovery => self.rules.check_stop_discovery(),
                Command::Publish(stats) => published = Some(stats),
                Command::Finish(result) => self.rules.check_finish(result),
            }
        }
        self.rules.check_nothing_is_forgotten();
        let wakeup = self.swarm.next_wakeup();
        self.rules.check_wakeup(wakeup);
        if woken {
            self.rules.check_woken(wakeup);
        }
        let stats = self.swarm.stats();
        self.rules.check_published(published, &stats);
        let uploaded = stats.upload.bytes;
        self.rules.customers.check_nothing_is_forgotten(uploaded);
    }
}

/// Tells which download failed and how things were, also when the swarm panics.
impl Drop for Simulation {
    fn drop(&mut self) {
        if !thread::panicking() {
            return;
        }
        eprintln!(
            "seed {}, {:?}, {:?}, after {:?}, {:?}",
            self.seed,
            self.order,
            self.ends,
            self.elapsed(),
            self.rules.limits,
        );
        self.rules.print();
        for peer in &self.peers {
            peer.print();
        }
    }
}

fn random_geometry(rng: &mut StdRng) -> Geometry {
    let pieces = rng.random_range(1..=MAX_PIECES);
    let piece_length = rng.random_range(1..=MAX_BLOCKS_PER_PIECE) * BLOCK_SIZE as usize;
    let last_piece = rng.random_range(1..=piece_length);
    let total_size = (pieces - 1) * piece_length + last_piece;
    geometry(piece_length, pieces, &[total_size])
}

/// Often no limit, and otherwise something between a block in 8 seconds, which is longer
/// than a stall, and 4 blocks per second.
fn random_rate(rng: &mut StdRng) -> MaxRate {
    if rng.random() {
        return MaxRate::Unlimited;
    }
    let blocks_per_second = 2f64.powf(rng.random_range(-3.0..2.0));
    let bytes_per_second = blocks_per_second * f64::from(BLOCK_SIZE);
    at_most(TransferRate::from_bytes_per_second(bytes_per_second as u64))
}

/// How many peers and how many connections there may be. Either can be the lower one.
fn random_places(peers: &[(Role, Dialer)], rng: &mut StdRng) -> (usize, usize) {
    let mut stay = 0;
    for (role, dialer) in peers {
        match (role, dialer) {
            (Role::Doomed, _) | (Role::HonestSeeder, Dialer::Peer) => stay += 1,
            (Role::HonestSeeder, Dialer::Swarm | Dialer::Both) | (Role::Unreliable, _) => {}
        }
    }
    // One place more than for those that may never leave, so the seeder gets it in the end
    let enough = stay + 1;
    let options = [
        (enough, usize::MAX),
        (enough, usize::MAX),
        (enough, enough + 1),
        (usize::MAX, enough),
    ];
    *options.choose(rng).unwrap()
}

/// Often without the limits that make us hang up on a peer. A hang-up can rescue a download
/// that would never finish otherwise, and that would hide a mistake.
fn random_connecting(connections: usize, rng: &mut StdRng) -> ConnectConfig {
    let (idle_timeout, max_unsent_messages) = if rng.random_ratio(2, 5) {
        (Duration::MAX, NonZeroUsize::MAX)
    } else {
        // Longer than the longest pause of a peer that goes on afterwards
        let idle_timeout = Duration::from_secs(20);
        (idle_timeout, NonZeroUsize::new(1).unwrap())
    };
    ConnectConfig {
        max_connections: NonZeroUsize::new(connections).unwrap(),
        idle_timeout,
        keep_alive_interval: Duration::from_secs(5),
        max_unsent_messages,
        ..ConnectConfig::default()
    }
}

/// Often none, or only one tracker in a group.
fn random_tracker_groups(rng: &mut StdRng) -> Vec<Vec<TrackerId>> {
    let mut ids = TrackerIds::default();
    (0..rng.random_range(0..=2))
        .map(|_| {
            let trackers = 0..rng.random_range(1..=3);
            trackers.map(|_| ids.next_id()).collect()
        })
        .collect()
}

/// A tracker may leave it out, and may call us something else each time.
fn random_token(rng: &mut StdRng) -> Option<TrackerToken> {
    rng.random::<bool>()
        .then(|| TrackerToken(vec![rng.random()]))
}

fn random_visibility(rng: &mut StdRng) -> Visibility {
    if rng.random() {
        Visibility::Public
    } else {
        Visibility::Private
    }
}

/// Every block has other data, so that none can be taken for another.
fn valid_data(geometry: &Geometry, block: BlockId) -> Bytes {
    let number = usize::from(block.piece()) * MAX_BLOCKS_PER_PIECE + block.index();
    vec![number as u8; geometry.block_size(block)].into()
}

/// What is not the data of any block.
fn bad_data(geometry: &Geometry, block: BlockId) -> Bytes {
    vec![u8::MAX; geometry.block_size(block)].into()
}

/// One of a few, so that a peer often asks for the same one again. We may not have it.
fn random_range(geometry: &Geometry, rng: &mut StdRng) -> ByteRange {
    let block = geometry.blocks(geometry.pieces().choose(rng).unwrap());
    let WireRange {
        piece,
        offset,
        length,
    } = geometry.wire_range(block.choose(rng).unwrap());
    let part = [1, 2].choose(rng).unwrap();
    let range = WireRange::new(piece, offset, length.div_ceil(*part));
    geometry.check_range(range).unwrap()
}

// The peers

/// A simulated peer. What it sends reaches the swarm later and in the same order, so
/// each of the two can act on something that has changed on the other side.
struct Peer {
    addr: SocketAddr,
    role: Role,
    dialer: Dialer,
    chokes_us_again: ChokesUsAgain,
    pieces: PieceSet,
    activity: Activity,
    /// `None` while it is away
    session: Option<Session>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// Has every piece and sends only valid data. It may choke us or pause, but it
    /// always comes back. It leaves only if it is up to the swarm to get it back.
    HonestSeeder,
    /// May also leave, connect again, and send bad data
    Unreliable,
    /// Like `Unreliable`, but some time after it unchoked us it stops for good, and
    /// stays connected
    Doomed,
}

/// Who starts the sessions of a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dialer {
    Peer,
    /// It hears of the address only once, and has to remember it
    Swarm,
    /// As with `Swarm`, but it also dials us from the same address
    Both,
}

/// Whether a peer that has unchoked us ever chokes us again.
#[derive(Debug, Clone, Copy)]
enum ChokesUsAgain {
    /// Then only a delivery can end a stall. Otherwise the next unchoke does too, and
    /// hides it if the swarm no longer asks a peer that has stalled.
    Never,
    Sometimes,
}

/// A peer that is not awake stays connected, but nothing arrives from it, not even
/// what it has sent before.
#[derive(Debug, Clone, Copy)]
enum Activity {
    Awake,
    /// As the time since the start
    PausedUntil(Duration),
    StoppedForGood,
}

/// Whether a peer takes what we send it.
#[derive(Debug, Clone, Copy)]
enum Appetite {
    Reads,
    /// It stays connected, and may go on sending
    StoppedReading,
}

/// One connection, as the peer sees it.
struct Session {
    id: SessionId,
    appetite: Appetite,
    /// What our side was told to send and has not sent yet, the oldest first
    unsent: VecDeque<ToPeer>,
    /// The blocks it asked us for, also those that it got
    wanted: Vec<ByteRange>,
    /// What we last told it
    our_interest: Interest,
    requests: Requests,
    /// What it sent us and has not arrived yet, the oldest first
    sent: VecDeque<FromPeer>,
}

/// What a peer does with our requests.
enum Requests {
    /// It drops them, because it chokes us
    Dropped,
    /// It answers them. These are the ones it still has to.
    Kept(Vec<BlockId>),
}

/// The peers in the order in which they come. Exactly one is an honest seeder, and if
/// any are doomed, at least one of them goes before it.
fn random_roles(rng: &mut StdRng) -> Vec<Role> {
    // Often nobody but the seeder is left to finish the download
    let doomed = *[0.2, 1.0].choose(rng).unwrap();
    let mut roles: Vec<_> = (0..rng.random_range(0..MAX_PEERS))
        .map(|_| {
            if rng.random_bool(doomed) {
                Role::Doomed
            } else {
                Role::Unreliable
            }
        })
        .collect();
    let first_doomed = roles.iter().position(|role| *role == Role::Doomed);
    let earliest = first_doomed.map_or(0, |index| index + 1);
    let seeder = rng.random_range(earliest..=roles.len());
    roles.insert(seeder, Role::HonestSeeder);
    roles
}

fn random_dialer(role: Role, rng: &mut StdRng) -> Dialer {
    let dialers: &[Dialer] = match role {
        Role::HonestSeeder => &[Dialer::Peer, Dialer::Swarm],
        Role::Unreliable => &[Dialer::Peer, Dialer::Swarm, Dialer::Swarm, Dialer::Both],
        // It could keep the place that the seeder needs
        Role::Doomed => &[Dialer::Peer],
    };
    *dialers.choose(rng).unwrap()
}

impl Peer {
    fn new(
        role: Role,
        dialer: Dialer,
        addr: SocketAddr,
        geometry: &Geometry,
        rng: &mut StdRng,
    ) -> Self {
        let share = match role {
            Role::HonestSeeder => 1.0,
            Role::Unreliable | Role::Doomed => *[0.5, 1.0].choose(rng).unwrap(),
        };
        let mut pieces = geometry.no_pieces();
        for piece in geometry.pieces().filter(|_| rng.random_bool(share)) {
            pieces.insert(piece);
        }
        let chokes_us_again = [
            ChokesUsAgain::Never,
            ChokesUsAgain::Never,
            ChokesUsAgain::Sometimes,
        ];
        Self {
            addr,
            role,
            dialer,
            chokes_us_again: *chokes_us_again.choose(rng).unwrap(),
            pieces,
            activity: Activity::Awake,
            session: None,
        }
    }

    /// Whether it is one that dials us, and doesn't wait for our answer already.
    fn can_dial_us(&self, places: &Places) -> bool {
        match self.dialer {
            Dialer::Swarm => false,
            Dialer::Peer | Dialer::Both => !places.is_connecting(self.addr, Origin::Accepted),
        }
    }

    /// Starts a session, in which it first tells us what it has.
    fn connect(&mut self, id: SessionId, rng: &mut StdRng) {
        let sent = if rng.random_ratio(3, 4) {
            VecDeque::from([FromPeer::Bitfield(self.pieces.clone())])
        } else {
            self.pieces.iter().map(FromPeer::Have).collect()
        };
        self.session = Some(Session {
            id,
            appetite: Appetite::Reads,
            unsent: VecDeque::new(),
            wanted: Vec::new(),
            our_interest: Interest::NotInterested,
            requests: Requests::Dropped,
            sent,
        });
    }

    /// Does one random thing. Returns what the swarm notices at once, if anything.
    fn act(&mut self, now: Duration, geometry: &Geometry, rng: &mut StdRng) -> Option<Event> {
        self.activity = Activity::Awake;
        let Some(session) = &mut self.session else {
            let returns = rng.random_ratio(1, 10);
            return returns.then_some(Event::Incoming(self.addr));
        };
        match rng.random_range(0..24) {
            0..14 => {
                let message = session.sent.pop_front()?;
                return Some(Event::Received(session.id, message));
            }
            14..18 => {
                session.want(self.role, geometry, rng);
                return None;
            }
            _ => {}
        }
        match rng.random_range(0..100) {
            0..2 => return self.leave(),
            2..8 => {
                let time = rng.random_range(STALL_TIMEOUT / 2..STALL_TIMEOUT * 3);
                self.activity = Activity::PausedUntil(now + time);
            }
            8..16 => self.stop_for_good(),
            16..20 => match self.chokes_us_again {
                ChokesUsAgain::Never => {}
                ChokesUsAgain::Sometimes => session.choke_us(),
            },
            20..25 => session.repeat(&self.pieces, rng),
            25..28 => {
                let missing = geometry
                    .pieces()
                    .filter(|piece| !self.pieces.contains(*piece));
                if let Some(piece) = missing.choose(rng) {
                    self.pieces.insert(piece);
                    session.sent.push_back(FromPeer::Have(piece));
                }
            }
            _ => session.serve(self.role, geometry, rng),
        }
        None
    }

    /// What it sent and has not arrived yet is lost.
    fn leave(&mut self) -> Option<Event> {
        match (self.role, self.dialer) {
            (Role::HonestSeeder, Dialer::Peer) => None,
            (Role::HonestSeeder, Dialer::Swarm | Dialer::Both)
            | (Role::Unreliable | Role::Doomed, _) => {
                let session = self.session.take()?;
                Some(Event::Disconnected(session.id))
            }
        }
    }

    fn stop_for_good(&mut self) {
        let Some(session) = &self.session else {
            return;
        };
        match self.role {
            Role::HonestSeeder | Role::Unreliable => {}
            Role::Doomed => match session.requests {
                Requests::Dropped => {}
                Requests::Kept(_) => self.activity = Activity::StoppedForGood,
            },
        }
    }

    fn print(&self) {
        let ip = self.addr.ip();
        eprint!(
            "{ip}: {:?}, dialed by {:?}, {:?}, ",
            self.role, self.dialer, self.activity
        );
        let Some(session) = &self.session else {
            eprintln!("away");
            return;
        };
        let (sent, unsent) = (session.sent.len(), session.unsent.len());
        eprint!("{:?}, {:?}, ", session.id, session.appetite);
        eprint!("{sent} messages on the way to us, {unsent} from us, ");
        match &session.requests {
            Requests::Dropped => eprintln!("chokes us"),
            Requests::Kept(blocks) => {
                eprintln!("has to send {}", list(blocks.iter().copied().map(name)));
            }
        }
    }
}

impl Session {
    /// A message from us arrives.
    fn receive(&mut self, message: ToPeer) {
        match message {
            ToPeer::Interested => self.our_interest = Interest::Interested,
            ToPeer::NotInterested => self.our_interest = Interest::NotInterested,
            ToPeer::Request(block) => match &mut self.requests {
                Requests::Dropped => {}
                Requests::Kept(blocks) => blocks.push(block),
            },
            ToPeer::Cancel(block) => match &mut self.requests {
                Requests::Dropped => {}
                Requests::Kept(blocks) => blocks.retain(|other| *other != block),
            },
            // It asks for blocks at any time, and [`Customers`] knows what we may do
            ToPeer::Choke
            | ToPeer::Unchoke
            | ToPeer::Have(_)
            | ToPeer::Bitfield(_)
            | ToPeer::Block { .. }
            | ToPeer::KeepAlive => {}
        }
    }

    /// Does one random thing about what it wants from us, or stops reading.
    fn want(&mut self, role: Role, geometry: &Geometry, rng: &mut StdRng) {
        match rng.random_range(0..20) {
            0..5 => self.sent.push_back(FromPeer::Interested),
            5 => self.sent.push_back(FromPeer::NotInterested),
            6..8 => self.sent.push_back(FromPeer::KeepAlive),
            8..11 => {
                if let Some(index) = (0..self.wanted.len()).choose(rng) {
                    let range = self.wanted.swap_remove(index);
                    self.sent.push_back(FromPeer::Cancel(range));
                }
            }
            11..14 => match role {
                Role::HonestSeeder => {}
                Role::Unreliable | Role::Doomed => self.appetite = Appetite::StoppedReading,
            },
            _ => {
                for _ in 0..rng.random_range(1..=4) {
                    let range = random_range(geometry, rng);
                    self.wanted.push(range);
                    self.sent.push_back(FromPeer::Request(range));
                }
            }
        }
    }

    /// Unchokes us if we are interested, or sends one of the blocks we asked for.
    fn serve(&mut self, role: Role, geometry: &Geometry, rng: &mut StdRng) {
        match &mut self.requests {
            Requests::Dropped => match self.our_interest {
                Interest::NotInterested => {}
                Interest::Interested => {
                    self.requests = Requests::Kept(Vec::new());
                    self.sent.push_back(FromPeer::Unchoke);
                }
            },
            Requests::Kept(blocks) => {
                let Some(index) = (0..blocks.len()).choose(rng) else {
                    return;
                };
                let block = blocks.swap_remove(index);
                let bad = match role {
                    Role::HonestSeeder => 0.0,
                    Role::Unreliable | Role::Doomed => 0.1,
                };
                let data = if rng.random_bool(bad) {
                    bad_data(geometry, block)
                } else {
                    valid_data(geometry, block)
                };
                self.sent.push_back(FromPeer::Block { block, data });
            }
        }
    }

    fn choke_us(&mut self) {
        match self.requests {
            Requests::Dropped => {}
            Requests::Kept(_) => {
                self.requests = Requests::Dropped;
                self.sent.push_back(FromPeer::Choke);
            }
        }
    }

    /// Tells us once more that it has a piece, or whether it chokes us.
    fn repeat(&mut self, pieces: &PieceSet, rng: &mut StdRng) {
        let choking = match self.requests {
            Requests::Dropped => FromPeer::Choke,
            Requests::Kept(_) => FromPeer::Unchoke,
        };
        let have = pieces.iter().choose(rng).map(FromPeer::Have);
        let message = [Some(choking), have].into_iter().flatten().choose(rng);
        self.sent.extend(message);
    }
}

// The rules

/// Checks what the swarm does against what it was told until then.
///
/// The simulated peers can't be asked instead: they may have changed their mind, and
/// the message that says so is still on the way.
struct Rules {
    geometry: Arc<Geometry>,
    limits: Limits,
    /// When the latest event happened
    now: Instant,
    /// A wake-up from then on is a tick
    next_tick: Instant,
    tracker_groups: Vec<TrackerGroup>,
    search: Search,
    /// How often the DHT was searched
    searches: u32,
    /// The sessions that have not ended
    suppliers: BTreeMap<SessionId, Supplier>,
    /// Those of `suppliers` that were hung up on
    hung_up: BTreeSet<SessionId>,
    /// The pieces on disk
    have: PieceSet,
    /// The pieces that are not on disk, but some block of them was requested
    started: BTreeSet<PieceIndex>,
    /// The blocks of `started` that arrived
    received: BTreeMap<BlockId, Bytes>,
    /// The requests of the peers that have stalled as of this event, and that have not
    /// been cancelled yet
    overdue: BTreeSet<(SessionId, BlockId)>,
    /// For all peers together
    budget: Budget,
    /// The peers that a limit leaves idle
    held_back: BTreeSet<SessionId>,
    customers: Customers,
    /// The bytes of the blocks that arrived and were asked for
    downloaded: u64,
    places: Places,
    /// Its pieces are in `started` too
    disk: Disk,
    stopping: Stopping,
    publishing: Publishing,
    /// What came up so far
    cases: Vec<Case>,
}

/// Whether the swarm has to publish the stats at this event.
#[derive(Debug, Clone, Copy)]
enum Publishing {
    Due,
    NotDue,
}

/// As in the config, but `storing` is in pieces. `stores` is how many of them the disk may
/// have.
#[derive(Debug, Clone, Copy)]
struct Limits {
    peers: usize,
    connections: usize,
    requests_per_peer: usize,
    end_game_requesters: usize,
    storing: usize,
    stores: usize,
    download_rates: Rates,
    tick_interval: Duration,
    upload_rates: Rates,
}

/// Trackers of which only one is used at a time.
struct TrackerGroup {
    trackers: Vec<TrackerId>,
    /// Those that have ever answered, and what each calls us
    answered: BTreeMap<TrackerId, Option<TrackerToken>>,
    /// Those that were tried since the last answer or wait, all in vain
    failed: BTreeSet<TrackerId>,
    turn: Turn,
}

/// What a [`TrackerGroup`] does next.
#[derive(Debug, Clone, Copy)]
enum Turn {
    /// It has to announce at once
    Announce,
    /// It waits for this tracker
    Announcing(TrackerId),
    /// It may announce from `earliest` on, and has to at a tick from `latest` on
    Wait { earliest: Instant, latest: Instant },
    /// Nothing, because the client stops
    Over,
}

/// What the swarm does next on the DHT.
#[derive(Debug, Clone, Copy)]
enum Search {
    /// Nothing, because the torrent is private or the client stops
    Never,
    /// It has to search at once
    Due,
    InProgress,
    /// It may search from `earliest` on, and has to at a tick from `latest` on
    Wait {
        earliest: Instant,
        latest: Instant,
    },
}

/// One session, as the swarm has to see it.
struct Supplier {
    has: PieceSet,
    pipeline: Pipeline,
    requested: BTreeSet<BlockId>,
    /// While anything is requested: its last delivery, or our first request if that
    /// was later
    waiting_since: Instant,
    budget: Budget,
}

/// How many bytes we may ask for. It grows at some rate, up to a second's worth. The last
/// block can be too much for it, and then it is less than nothing.
struct Budget {
    /// Bytes per second
    rate: f64,
    bytes: f64,
}

/// How many requests a peer may have at once.
#[derive(Debug, Clone, Copy)]
enum Pipeline {
    /// None: it chokes us
    Closed,
    /// One: it stalled, and has neither delivered nor unchoked us since
    Probe,
    /// As many as the config allows
    Full,
}

impl Rules {
    fn new(
        geometry: Arc<Geometry>,
        limits: Limits,
        connecting: ConnectConfig,
        uploading: UploadConfig,
        tracker_groups: Vec<Vec<TrackerId>>,
        visibility: Visibility,
        now: Instant,
    ) -> Self {
        let tracker_groups = tracker_groups.into_iter().map(TrackerGroup::new);
        Self {
            limits,
            now,
            next_tick: now + limits.tick_interval,
            tracker_groups: tracker_groups.collect(),
            search: match visibility {
                Visibility::Public => Search::Due,
                Visibility::Private => Search::Never,
            },
            searches: 0,
            suppliers: BTreeMap::new(),
            hung_up: BTreeSet::new(),
            have: geometry.no_pieces(),
            started: BTreeSet::new(),
            received: BTreeMap::new(),
            overdue: BTreeSet::new(),
            budget: Budget::new(limits.download_rates.total),
            held_back: BTreeSet::new(),
            customers: Customers::new(connecting, uploading, geometry.total_pieces(), now),
            downloaded: 0,
            places: Places::new(limits, now),
            disk: Disk::new(limits.stores),
            stopping: Stopping::new(),
            publishing: Publishing::NotDue,
            cases: Vec::new(),
            geometry,
        }
    }

    /// The swarm is about to be told of `event`.
    fn observe(&mut self, now: Instant, event: &Event) {
        let elapsed = now - self.now;
        self.now = now;
        self.budget.grow(elapsed);
        for supplier in self.suppliers.values_mut() {
            supplier.budget.grow(elapsed);
        }
        self.customers.grow_budgets(elapsed);
        self.customers.observe(now, event, &self.have);
        self.places.observe(now, event);
        self.publishing = Publishing::NotDue;
        match event {
            Event::Announced {
                tracker,
                interval,
                token,
                peers: _,
            } => {
                if !self.stopping.telling.remove(tracker) {
                    let is_new = self.group_of(*tracker).answered(now, *interval, token);
                    if is_new && !self.stopping.is_running() {
                        self.cases.push(Case::AnsweredAfterStop);
                    }
                }
            }
            Event::AnnounceFailed(tracker) => {
                if !self.stopping.telling.remove(tracker) {
                    self.group_of(*tracker).failed(now);
                }
            }
            Event::SearchEnded => {
                self.search = Search::Wait {
                    earliest: now + SEARCHING.first_retry.get(),
                    latest: now + SEARCHING.interval,
                };
            }
            Event::Connected(id) => {
                let supplier = Supplier {
                    has: self.geometry.no_pieces(),
                    pipeline: Pipeline::Closed,
                    requested: BTreeSet::new(),
                    waiting_since: now,
                    budget: Budget::new(self.limits.download_rates.per_peer),
                };
                self.suppliers.insert(*id, supplier);
                if !self.stopping.is_running() {
                    // While it was not ready
                    self.hung_up.insert(*id);
                    self.customers.was_hung_up(*id);
                }
            }
            Event::Disconnected(id) => {
                let supplier = self.suppliers.remove(id).unwrap();
                for block in supplier.requested {
                    self.budget.give_back(self.geometry.block_size(block));
                }
                self.hung_up.remove(id);
            }
            Event::Received(from, message) => self.observe_message(*from, message),
            Event::PieceStored(piece) => {
                self.end_storing(*piece);
                self.have.insert(*piece);
                if self.have.len() == self.geometry.total_pieces() {
                    self.publishing = Publishing::Due;
                }
            }
            Event::PieceCorrupt(piece) => {
                self.end_storing(*piece);
                self.cases.push(Case::CorruptPiece);
            }
            Event::StoreFailed(error) => self.observe_failed_store(error),
            Event::WakeUp => {
                if now >= self.next_tick && !self.stopping.is_finished() {
                    self.tick(now);
                }
            }
            Event::Started
            | Event::PeerFound(_)
            | Event::Incoming(_)
            | Event::ConnectFailed(_)
            | Event::Sent(_, _)
            | Event::BlockRead { .. }
            | Event::ReadFailed { .. } => {}
            Event::Stop => self.observe_stop(),
        }
        if !self.stopping.is_running() {
            self.end_waits();
        }
    }

    /// Whatever waits for a tick has to happen now.
    fn tick(&mut self, now: Instant) {
        self.next_tick = now + self.limits.tick_interval;
        self.publishing = Publishing::Due;
        self.customers.tick(now);
        self.places.tick();
        self.find_stalled();
        for group in &mut self.tracker_groups {
            group.end_wait(now);
        }
        match self.search {
            Search::Wait { latest, .. } if latest <= now => self.search = Search::Due,
            Search::Wait { .. } | Search::Never | Search::Due | Search::InProgress => {}
        }
    }

    /// Before the end, no tick may be late. Without a limit on a rate, only ticks are due.
    fn check_wakeup(&self, wakeup: Instant) {
        if self.stopping.is_finished() {
            return;
        }
        assert!(
            wakeup <= self.next_tick,
            "the next tick is {:?} late",
            wakeup - self.next_tick
        );
        let (down, up) = (self.limits.download_rates, self.limits.upload_rates);
        let rates = [down.total, down.per_peer, up.total, up.per_peer];
        if rates.iter().all(|rate| matches!(rate, MaxRate::Unlimited)) {
            assert_eq!(wakeup, self.next_tick, "woken up for no limit");
        }
    }

    /// Before the end, a wake-up leaves nothing that is due at once.
    fn check_woken(&self, wakeup: Instant) {
        assert!(
            self.stopping.is_finished() || wakeup > self.now,
            "it would wake up again at once"
        );
    }

    /// `published` is the last that the swarm published at this event.
    fn check_published(&self, published: Option<Stats>, stats: &Stats) {
        match self.publishing {
            Publishing::Due => assert_eq!(published.as_ref(), Some(stats)),
            Publishing::NotDue => assert_eq!(published, None),
        }
    }

    /// Only a tick makes a peer stall, however long ago its time was up.
    fn find_stalled(&mut self) {
        for (id, supplier) in &mut self.suppliers {
            if self.hung_up.contains(id) || self.customers.is_overdue(*id) {
                continue;
            }
            let waiting = self.now - supplier.waiting_since;
            if supplier.requested.is_empty() || waiting < STALL_TIMEOUT {
                continue;
            }
            supplier.pipeline = Pipeline::Probe;
            let requested = supplier.requested.iter();
            self.overdue.extend(requested.map(|block| (*id, *block)));
            self.cases.push(Case::Stall);
        }
    }

    fn observe_message(&mut self, from: SessionId, message: &FromPeer) {
        let supplier = self.suppliers.get_mut(&from).unwrap();
        match message {
            FromPeer::Choke => {
                supplier.pipeline = Pipeline::Closed;
                for block in mem::take(&mut supplier.requested) {
                    let bytes = self.geometry.block_size(block);
                    self.budget.give_back(bytes);
                    supplier.budget.give_back(bytes);
                }
            }
            FromPeer::Unchoke => match supplier.pipeline {
                Pipeline::Closed => supplier.pipeline = Pipeline::Full,
                Pipeline::Probe | Pipeline::Full => {}
            },
            FromPeer::Have(piece) => {
                supplier.has.insert(*piece);
            }
            FromPeer::Bitfield(pieces) => supplier.has = pieces.clone(),
            FromPeer::Block { block, data } => {
                if supplier.requested.remove(block) {
                    supplier.pipeline = Pipeline::Full;
                    supplier.waiting_since = self.now;
                    self.downloaded += data.len() as u64;
                    self.received.insert(*block, data.clone());
                    self.forget_copies(*block);
                    self.find_complete(block.piece());
                } else {
                    let bytes = self.geometry.block_size(*block);
                    self.budget.take(bytes);
                    supplier.budget.take(bytes);
                    self.cases.push(Case::LateBlock);
                }
            }
            FromPeer::Interested | FromPeer::NotInterested => {}
            FromPeer::Request(_) | FromPeer::Cancel(_) | FromPeer::KeepAlive => {}
        }
    }

    /// Another block of `piece` has arrived.
    fn find_complete(&mut self, piece: PieceIndex) {
        let mut blocks = self.geometry.blocks(piece);
        if !blocks.all(|block| self.received.contains_key(&block)) {
            return;
        }
        self.disk.completed(piece);
        let mut others = self.geometry.pieces();
        let waits =
            others.any(|other| !self.have.contains(other) && !self.started.contains(&other));
        if self.disk.len() == self.limits.storing && waits {
            self.cases.push(Case::StoringLimit);
        }
    }

    /// Nobody tells the peers that were hung up on that we no longer wait for `block`.
    fn forget_copies(&mut self, block: BlockId) {
        let bytes = self.geometry.block_size(block);
        for id in &self.hung_up {
            let supplier = self.suppliers.get_mut(id).unwrap();
            if supplier.requested.remove(&block) {
                self.budget.give_back(bytes);
                supplier.budget.give_back(bytes);
            }
        }
    }

    fn end_storing(&mut self, piece: PieceIndex) {
        self.disk.answered(piece);
        self.started.remove(&piece);
        self.received.retain(|block, _| block.piece() != piece);
    }

    fn has_trackers(&self) -> bool {
        !self.tracker_groups.is_empty()
    }

    /// The trackers that have not answered the last announce yet
    fn announcing(&self) -> impl Iterator<Item = TrackerId> {
        self.tracker_groups
            .iter()
            .filter_map(|group| match group.turn {
                Turn::Announcing(tracker) => Some(tracker),
                Turn::Announce | Turn::Wait { .. } | Turn::Over => None,
            })
            .chain(self.stopping.telling.iter().copied())
    }

    fn group_of(&mut self, tracker: TrackerId) -> &mut TrackerGroup {
        let mut groups = self.tracker_groups.iter_mut();
        let group = groups.find(|group| group.trackers.contains(&tracker));
        group.unwrap_or_else(|| panic!("{tracker:?} is in no group"))
    }

    fn check_announce(&mut self, announce: Announce) {
        if !self.stopping.is_running() {
            self.check_last_announce(announce);
            return;
        }
        assert_eq!(announce.timeout, ANNOUNCING.timeout, "{announce:?}");
        let now = self.now;
        let group = self.group_of(announce.tracker);
        let cases = group.check_announce(now, announce);
        self.cases.extend(cases);
    }

    fn is_searching(&self) -> bool {
        match self.search {
            Search::InProgress => true,
            Search::Never | Search::Due | Search::Wait { .. } => false,
        }
    }

    fn check_search(&mut self) {
        match self.search {
            Search::Never => panic!("searched for a private torrent"),
            Search::Due => {}
            Search::InProgress => panic!("searched twice at once"),
            Search::Wait { earliest, .. } => {
                let now = self.now;
                assert!(earliest <= now, "searched {:?} early", earliest - now);
            }
        }
        if self.searches > 0 {
            self.cases.push(Case::SearchAgain);
        }
        self.searches += 1;
        self.search = Search::InProgress;
    }

    fn check_message(&mut self, to: SessionId, message: &ToPeer) {
        assert!(self.suppliers.contains_key(&to), "{to:?} has ended");
        self.customers.check_message(self.now, to, message);
        match message {
            ToPeer::Request(block) => self.check_request(to, *block),
            ToPeer::Cancel(block) => self.check_cancel(to, *block),
            ToPeer::Choke
            | ToPeer::Unchoke
            | ToPeer::Interested
            | ToPeer::NotInterested
            | ToPeer::Have(_)
            | ToPeer::Bitfield(_)
            | ToPeer::Block { .. }
            | ToPeer::KeepAlive => {}
        }
    }

    fn check_request(&mut self, to: SessionId, block: BlockId) {
        let piece = block.piece();
        let request = format!("requested {} from {to:?}", name(block));
        assert!(!self.have.contains(piece), "{request}: it is on disk");
        assert!(!self.received.contains_key(&block), "{request}: we have it");

        let requesters = self.requesters(block).count();
        if requesters > 0 {
            if let Some(other) = self.unrequested(self.geometry.pieces()).next() {
                panic!(
                    "{request}: a copy, but nobody was asked for {}",
                    name(other)
                );
            }
            let max_requesters = self.limits.end_game_requesters;
            assert!(requesters < max_requesters, "{request}: too many copies");
            self.cases.push(Case::Copy);
        }
        if self.started.insert(piece) {
            let storing = self.disk.len();
            assert!(storing < self.limits.storing, "{request}: the disk is busy");
        }

        let supplier = self.suppliers.get_mut(&to).unwrap();
        assert!(
            supplier.has.contains(piece),
            "{request}: it has no such piece"
        );
        if supplier.requested.is_empty() {
            supplier.waiting_since = self.now;
        }
        assert!(supplier.requested.insert(block), "{request}: twice");
        let max_requests = supplier.pipeline.max_requests(self.limits);
        let requests = supplier.requested.len();
        assert!(requests <= max_requests, "{request}: {requests} at once");

        for (budget, whose) in [
            (&mut self.budget, "of all peers"),
            (&mut supplier.budget, "of this one"),
        ] {
            assert!(
                budget.bytes > -ROUNDING,
                "{request}: above the limit {whose}"
            );
            budget.take(self.geometry.block_size(block));
        }
    }

    fn check_cancel(&mut self, to: SessionId, block: BlockId) {
        let supplier = self.suppliers.get_mut(&to).unwrap();
        let cancel = format!("cancelled {} at {to:?}", name(block));
        assert!(supplier.requested.remove(&block), "{cancel}: not asked");
        let bytes = self.geometry.block_size(block);
        self.budget.give_back(bytes);
        supplier.budget.give_back(bytes);
        if self.received.contains_key(&block) {
            self.cases.push(Case::CancelledCopy);
        } else {
            let overdue = self.overdue.remove(&(to, block));
            assert!(overdue, "{cancel}: it has not stalled");
        }
    }

    fn check_store(&mut self, piece: PieceIndex, data: &PieceData) {
        let blocks = self.geometry.blocks(piece);
        let received = blocks.map(|block| self.received.get(&block));
        let same = data.blocks().map(Some).eq(received);
        assert!(same, "stored other data for piece {piece} than arrived");
        self.disk.check_store(piece);
    }

    fn check_hang_up(&mut self, id: SessionId) {
        if self.check_last_hang_up(id) {
            if self.suppliers.contains_key(&id) {
                self.hung_up.insert(id);
                self.customers.was_hung_up(id);
            }
            return;
        }
        assert!(self.stopping.is_running(), "hung up on {id:?} again");
        self.hung_up.insert(id);
        if let Some(case) = self.customers.check_hang_up(id) {
            self.cases.push(case);
            return;
        }
        let supplier = &self.suppliers[&id];
        assert!(
            self.has_all(&self.have),
            "hung up on {id:?}: we miss a piece"
        );
        assert!(
            self.has_all(&supplier.has),
            "hung up on {id:?}: it misses a piece"
        );
        self.cases.push(Case::HangUp);
    }

    fn has_all(&self, pieces: &PieceSet) -> bool {
        pieces.len() == self.geometry.total_pieces()
    }

    /// The swarm has done everything it wants to do about an event.
    fn check_nothing_is_forgotten(&mut self) {
        if self.has_all(&self.have) {
            for (id, supplier) in &self.suppliers {
                if supplier.has == self.have {
                    self.places.forget(*id);
                }
            }
        }
        self.places.check_nothing_is_forgotten();
        self.disk.check_nothing_is_forgotten();
        self.check_stop_goes_on();
        for group in &self.tracker_groups {
            match group.turn {
                Turn::Announce => panic!("no announce to any of {:?}", group.trackers),
                Turn::Announcing(_) | Turn::Wait { .. } | Turn::Over => {}
            }
        }
        match self.search {
            Search::Due => panic!("no search of the DHT"),
            Search::Never | Search::InProgress | Search::Wait { .. } => {}
        }
        if let Some((id, block)) = self.overdue.first() {
            panic!("{id:?} has stalled, but still has to send {}", name(*block));
        }
        let mut held_back = BTreeSet::new();
        for (id, supplier) in &self.suppliers {
            if self.hung_up.contains(id) {
                continue;
            }
            let both_have_all = self.has_all(&self.have) && self.has_all(&supplier.has);
            assert!(!both_have_all, "{id:?} stays, but has all too");
            let mut requested = supplier.requested.iter();
            let received = requested.find(|block| self.received.contains_key(block));
            if let Some(block) = received {
                panic!("{} arrived, but was not cancelled at {id:?}", name(*block));
            }
            // None while it chokes us
            if supplier.requested.len() >= supplier.pipeline.max_requests(self.limits) {
                continue;
            }
            let new = self.new_block_for(supplier).map(|block| ("send", block));
            let copy = || self.copy_for(supplier).map(|block| ("copy", block));
            let Some((what, block)) = new.or_else(copy) else {
                continue;
            };
            let has_room = self.budget.bytes.min(supplier.budget.bytes) > ROUNDING;
            assert!(
                !has_room,
                "{id:?} is idle, but could {what} {}",
                name(block)
            );
            held_back.insert(*id);
        }
        let newly = held_back.difference(&self.held_back).count();
        self.cases.extend(iter::repeat_n(Case::RateLimit, newly));
        self.held_back = held_back;
    }

    /// A block that nobody was asked for and `supplier` can be.
    fn new_block_for(&self, supplier: &Supplier) -> Option<BlockId> {
        let disk_is_busy = self.disk.len() >= self.limits.storing;
        self.unrequested(supplier.has.iter())
            // Then only the pieces that are started can go on
            .find(|block| !disk_is_busy || self.started.contains(&block.piece()))
    }

    /// A block that others were asked for and `supplier` can be too. Only in end game,
    /// which is when there is no block that nobody was asked for.
    fn copy_for(&self, supplier: &Supplier) -> Option<BlockId> {
        if self.unrequested(self.geometry.pieces()).next().is_some() {
            return None;
        }
        let requested = self.suppliers.values().flat_map(|other| &other.requested);
        requested
            .copied()
            .filter(|block| supplier.has.contains(block.piece()))
            .filter(|block| !supplier.requested.contains(block))
            .find(|block| self.requesters(*block).count() < self.limits.end_game_requesters)
    }

    /// The blocks of `pieces` that we need and nobody was asked for.
    fn unrequested(
        &self,
        pieces: impl Iterator<Item = PieceIndex>,
    ) -> impl Iterator<Item = BlockId> {
        pieces
            .filter(|piece| !self.have.contains(*piece))
            .flat_map(|piece| self.geometry.blocks(piece))
            .filter(|block| !self.received.contains_key(block))
            .filter(|block| self.requesters(*block).next().is_none())
    }

    /// Who was asked for `block` and may still send it.
    fn requesters(&self, block: BlockId) -> impl Iterator<Item = SessionId> {
        self.suppliers
            .iter()
            .filter(move |(_, supplier)| supplier.requested.contains(&block))
            .map(|(id, _)| *id)
    }

    fn print(&self) {
        eprintln!(
            "{} of {} pieces on disk",
            self.have.len(),
            self.geometry.total_pieces(),
        );
        eprintln!("room for {:.0} bytes", self.budget.bytes);
        for group in &self.tracker_groups {
            group.print(self.now);
        }
        match self.search {
            Search::Never => eprintln!("never searches the DHT"),
            Search::Due => eprintln!("has to search the DHT"),
            Search::InProgress => eprintln!("searches the DHT"),
            Search::Wait { earliest, latest } => {
                let (earliest, latest) = (earliest - self.now, latest - self.now);
                eprintln!("searches the DHT in {earliest:?} to {latest:?}");
            }
        }
        self.disk.print();
        self.stopping.print();
        let unrequested = self.unrequested(self.geometry.pieces());
        eprintln!(
            "received: {}",
            list(self.received.keys().copied().map(name))
        );
        eprintln!("not requested: {}", list(unrequested.map(name)));
        for (id, supplier) in &self.suppliers {
            eprint!("{id:?}: pipeline {:?}, ", supplier.pipeline);
            eprint!("room for {:.0} bytes, ", supplier.budget.bytes);
            if supplier.requested.is_empty() {
                eprintln!("asked for nothing");
            } else {
                let waiting = self.now - supplier.waiting_since;
                let requested = list(supplier.requested.iter().copied().map(name));
                eprintln!("waiting {waiting:?} for {requested}");
            }
        }
        self.customers.print();
        self.places.print();
    }
}

impl TrackerGroup {
    fn new(trackers: Vec<TrackerId>) -> Self {
        Self {
            trackers,
            answered: BTreeMap::new(),
            failed: BTreeSet::new(),
            turn: Turn::Announce,
        }
    }

    /// The announce in progress got an answer. Returns whether it was the first one of its
    /// tracker.
    fn answered(&mut self, now: Instant, interval: Duration, token: &Option<TrackerToken>) -> bool {
        let Turn::Announcing(tracker) = self.turn else {
            panic!("nobody announced");
        };
        let old = self.answered.remove(&tracker);
        let is_new = old.is_none();
        let token = token.clone().or(old.flatten());
        self.answered.insert(tracker, token);
        self.failed.clear();
        let end = now + interval.clamp(ANNOUNCING.first_retry.get(), ANNOUNCING.max_interval);
        self.turn = Turn::Wait {
            earliest: end,
            latest: end,
        };
        is_new
    }

    /// The announce in progress failed.
    fn failed(&mut self, now: Instant) {
        let Turn::Announcing(tracker) = self.turn else {
            panic!("nobody announced");
        };
        self.failed.insert(tracker);
        self.turn = if self.failed.len() < self.trackers.len() {
            Turn::Announce
        } else {
            self.failed.clear();
            Turn::Wait {
                earliest: now + ANNOUNCING.first_retry.get(),
                latest: now + ANNOUNCING.max_retry,
            }
        };
    }

    /// At a tick, a wait that is over has to end.
    fn end_wait(&mut self, now: Instant) {
        match self.turn {
            Turn::Wait { latest, .. } if latest <= now => self.turn = Turn::Announce,
            Turn::Wait { .. } | Turn::Announce | Turn::Announcing(_) | Turn::Over => {}
        }
    }

    /// Returns the cases that this is one of.
    fn check_announce(&mut self, now: Instant, announce: Announce) -> Vec<Case> {
        let Announce {
            tracker,
            event,
            token,
            progress: _,
            timeout: _,
        } = announce;
        let announce = format!("announced to {tracker:?}");
        match self.turn {
            Turn::Announce => {}
            Turn::Announcing(other) => panic!("{announce}: {other:?} has not answered yet"),
            Turn::Wait { earliest, .. } => {
                assert!(earliest <= now, "{announce}: {:?} early", earliest - now);
            }
            Turn::Over => panic!("{announce}: the client stops"),
        }
        assert!(!self.failed.contains(&tracker), "{announce}: it failed");
        self.turn = Turn::Announcing(tracker);

        let mut cases = Vec::new();
        if !self.failed.is_empty() {
            cases.push(Case::NextTracker);
        }
        if let Some(expected) = self.answered.get(&tracker) {
            assert_eq!(event, None, "{announce}: it knows us");
            assert_eq!(token, *expected, "{announce}");
            cases.push(Case::AnnounceAgain);
        } else {
            let started = Some(AnnounceEvent::Started);
            assert_eq!(event, started, "{announce}: it doesn't know us");
            assert_eq!(token, None, "{announce}: it doesn't know us");
        }
        cases
    }

    fn print(&self, now: Instant) {
        eprint!("{:?}: ", self.trackers);
        match self.turn {
            Turn::Announce => eprintln!("has to announce"),
            Turn::Announcing(tracker) => eprintln!("waits for {tracker:?}"),
            Turn::Over => eprintln!("announces no more"),
            Turn::Wait { earliest, latest } => {
                let (earliest, latest) = (earliest - now, latest - now);
                eprintln!("announces in {earliest:?} to {latest:?}");
            }
        }
    }
}

impl Budget {
    fn new(rate: MaxRate) -> Self {
        let rate = match rate {
            // More than any download takes
            MaxRate::Unlimited => 1e12,
            MaxRate::AtMost(cap) => cap.rate().bytes_per_second(),
        };
        Self { rate, bytes: rate }
    }

    fn grow(&mut self, time: Duration) {
        self.bytes = (self.bytes + self.rate * time.as_secs_f64()).min(self.rate);
    }

    fn take(&mut self, bytes: usize) {
        self.bytes -= bytes as f64;
    }

    fn give_back(&mut self, bytes: usize) {
        self.bytes = (self.bytes + bytes as f64).min(self.rate);
    }
}

impl Pipeline {
    fn max_requests(self, limits: Limits) -> usize {
        match self {
            Self::Closed => 0,
            Self::Probe => 1,
            Self::Full => limits.requests_per_peer,
        }
    }
}

/// Such as `3.0` for the first block of piece 3.
fn name(block: BlockId) -> String {
    format!("{}.{}", block.piece(), block.index())
}

fn list(items: impl Iterator<Item = impl Display>) -> String {
    let items: Vec<_> = items.map(|item| item.to_string()).collect();
    if items.is_empty() {
        return "none".into();
    }
    items.join(" ")
}
