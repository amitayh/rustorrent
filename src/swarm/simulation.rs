//! Random downloads: simulated peers and a simulated disk around a [`Swarm`].
//!
//! The swarm is judged only by its commands, and by the [`Phase`] it says it is in.
//! [`Rules`] says what it may do and what it has to do, but not which blocks it
//! should choose. [`Customers`] says the same for what the peers ask of us, [`Places`] for
//! the connections, [`Disk`] for complete pieces, and [`Stopping`] for the end.

mod customers;
mod disk;
mod peers;
mod places;
mod rules;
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
use peers::{Activity, Appetite, Dialer, Peer, Role, random_dialer, random_roles};
use places::Places;
use rules::{Budget, Limits, Publishing, Rules, Search, Turn};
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
