//! Random downloads: simulated peers and a simulated disk around a [`Swarm`].
//!
//! The swarm is judged only by its commands, and by the [`Phase`] it says it is in.
//! [`Rules`] says what it may do and what it has to do, but not which blocks it
//! should choose.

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

use super::config::{AnnounceConfig, SearchConfig, SwarmConfig};
use super::event::{
    AnnounceEvent, Command, Event, FromPeer, SessionId, SessionIds, ToPeer, TrackerId, TrackerIds,
};
use super::order::PieceOrder;
use super::peer::Interest;
use super::stats::Phase;
use super::{PeerSources, Swarm};
use crate::core::{MaxRate, Rates, TransferRate};
use crate::geometry::tests::geometry;
use crate::geometry::{BLOCK_SIZE, BlockId, Geometry, PieceIndex, PieceSet};
use crate::metainfo::Visibility;
use crate::piece_data::PieceData;

/// How many downloads to simulate with each [`PieceOrder`]
const SEEDS: u64 = 500;

const MAX_PIECES: usize = 20;
const MAX_BLOCKS_PER_PIECE: usize = 5;
const MAX_PEERS: usize = 8;

/// Shorter than by default, because every stall takes many steps
const STALL_TIMEOUT: Duration = Duration::from_secs(5);

/// Shorter than by default too, because the download may have to wait for it
const FIRST_REDIAL: Duration = Duration::from_secs(1);

/// Short enough for several rounds of announces in every download
const ANNOUNCING: AnnounceConfig = AnnounceConfig {
    first_retry: Duration::from_secs(1),
    max_retry: Duration::from_secs(4),
    max_interval: Duration::from_secs(5),
};

/// The same for the searches of the DHT
const SEARCHING: SearchConfig = SearchConfig {
    interval: Duration::from_secs(5),
    first_retry: Duration::from_secs(1),
};

/// How long a download may take in simulated time. The longest of 100,000 took less
/// than a quarter of this.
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
    /// An address was found while there were enough peers
    PeerLimit,
    /// An address was dialed again, after it failed or its peer left
    Redial,
    /// A peer with every piece was hung up on, because we have them too
    HangUp,
    /// A peer could have been asked for a block, if there were no limit on the rate
    RateLimit,
    /// An announce failed, and another tracker of the group was tried at once
    NextTracker,
    /// A tracker that had answered was announced to again
    AnnounceAgain,
    /// The DHT was searched again
    SearchAgain,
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
    let mut cases = Vec::new();
    for seed in 0..SEEDS {
        let mut simulation = Simulation::new(seed, order);
        simulation.run();
        cases.append(&mut simulation.rules.cases);
    }
    for case in [
        Case::Copy,
        Case::CancelledCopy,
        Case::Stall,
        Case::CorruptPiece,
        Case::LateBlock,
        Case::StoringLimit,
        Case::PeerLimit,
        Case::Redial,
        Case::HangUp,
        Case::RateLimit,
        Case::NextTracker,
        Case::AnnounceAgain,
        Case::SearchAgain,
    ] {
        let count = cases.iter().filter(|other| **other == case).count();
        println!("{case:?}: {count}");
        assert!(
            count as u64 >= SEEDS / 2,
            "{case:?} happened only {count} times"
        );
    }
}

/// One download, from the first peer to some time after the last piece.
struct Simulation {
    seed: u64,
    order: PieceOrder,
    rng: StdRng,
    geometry: Arc<Geometry>,
    swarm: Swarm,
    rules: Rules,
    ids: SessionIds,
    /// The peers that will come, in this order
    newcomers: Vec<(Role, Dialer)>,
    peers: Vec<Peer>,
    /// The pieces that the disk has not answered for
    disk: Vec<(PieceIndex, PieceData)>,
    started: Instant,
    now: Instant,
}

impl Simulation {
    fn new(seed: u64, order: PieceOrder) -> Self {
        let mut rng = StdRng::seed_from_u64(seed);
        let geometry = Arc::new(random_geometry(&mut rng));
        let newcomers: Vec<_> = random_roles(&mut rng)
            .into_iter()
            .map(|role| (role, random_dialer(role, &mut rng)))
            .collect();
        let dial_us = newcomers
            .iter()
            .filter(|(_, dialer)| *dialer == Dialer::Peer);
        // Low, so that they are reached often
        let limits = Limits {
            // The peers that dial us get in anyway, and some never leave. One place
            // more, and the seeder gets it in the end.
            peers: dial_us.count() + 1,
            requests_per_peer: rng.random_range(1..=6),
            end_game_requesters: rng.random_range(1..=3),
            storing: rng.random_range(1..=3),
            download_rates: Rates {
                total: random_rate(&mut rng),
                per_peer: random_rate(&mut rng),
            },
        };
        let tracker_groups = random_tracker_groups(&mut rng);
        let visibility = random_visibility(&mut rng);
        let first_piece = geometry.piece(0).unwrap();
        let config = SwarmConfig {
            announcing: ANNOUNCING,
            searching: SEARCHING,
            max_peers: NonZeroUsize::new(limits.peers).unwrap(),
            first_redial: FIRST_REDIAL,
            // No address is found twice, so none may be forgotten
            max_failed_dials: NonZeroU32::MAX,
            requests_per_peer: NonZeroUsize::new(limits.requests_per_peer).unwrap(),
            end_game_requesters: NonZeroUsize::new(limits.end_game_requesters).unwrap(),
            piece_order: order,
            max_storing_bytes: limits.storing * geometry.piece_size(first_piece),
            stall_timeout: STALL_TIMEOUT,
            ..SwarmConfig::default()
        };
        let now = Instant::now();
        Self {
            seed,
            order,
            swarm: Swarm::new(
                Arc::clone(&geometry),
                config,
                geometry.no_pieces(),
                limits.download_rates,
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
                tracker_groups,
                visibility,
                now,
            ),
            geometry,
            rng,
            ids: SessionIds::default(),
            newcomers,
            peers: Vec::new(),
            disk: Vec::new(),
            started: now,
            now,
        }
    }

    fn run(&mut self) {
        self.handle(Event::Started);
        for (role, dialer) in mem::take(&mut self.newcomers) {
            self.add_peer(role, dialer);
            // Long enough for some to stop for good before the next one connects
            for _ in 0..self.rng.random_range(0..=60) {
                self.step();
            }
        }
        let rates = self.rules.limits.download_rates;
        let time_limit = match (rates.total, rates.per_peer) {
            (MaxRate::Unlimited, MaxRate::Unlimited) => TIME_LIMIT,
            (MaxRate::AtMost(_), _) | (_, MaxRate::AtMost(_)) => SLOW_TIME_LIMIT,
        };
        while self.swarm.stats().phase() == Phase::Leeching {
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

    fn elapsed(&self) -> Duration {
        self.now - self.started
    }

    fn add_peer(&mut self, role: Role, dialer: Dialer) {
        let number = self.peers.len() as u8 + 1;
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, number)), 6881);
        let mut peer = Peer::new(role, dialer, addr, &self.geometry, &mut self.rng);
        let event = match dialer {
            Dialer::Peer => peer.connect(self.ids.next_id(), &mut self.rng),
            Dialer::Swarm => Event::PeerFound(addr),
        };
        self.peers.push(peer);
        self.handle(event);
    }

    /// A moment later, one random thing happens.
    fn step(&mut self) {
        self.now += self
            .rng
            .random_range(Duration::ZERO..Duration::from_millis(200));
        let event = match self.rng.random_range(0..20) {
            0 => Some(Event::Tick),
            1 => self.answer_from_disk(),
            2 => self.answer_dial(),
            3 if !self.rules.hung_up.is_empty() => self.end_session(),
            4 if self.rules.announcing().next().is_some() => self.answer_announce(),
            5 if self.rules.is_searching() => Some(Event::SearchEnded),
            _ => {
                let now = self.elapsed();
                let awake = self.peers.iter_mut().filter(|peer| match peer.activity {
                    // Else it can only wait for the swarm to dial it
                    Activity::Awake => peer.session.is_some() || peer.dialer == Dialer::Peer,
                    Activity::PausedUntil(end) => end <= now,
                    Activity::StoppedForGood => false,
                });
                match awake.choose(&mut self.rng) {
                    None => Some(Event::Tick),
                    Some(peer) => peer.act(now, &self.geometry, &mut self.ids, &mut self.rng),
                }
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
        let blocks = self.geometry.blocks(piece);
        let valid = blocks.map(|block| valid_data(&self.geometry, block));
        Some(if data.blocks().cloned().eq(valid) {
            Event::PieceStored(piece)
        } else {
            Event::PieceCorrupt(piece)
        })
    }

    /// Ends one of the announces, well or not.
    fn answer_announce(&mut self) -> Option<Event> {
        let tracker = self.rules.announcing().choose(&mut self.rng)?;
        if self.rng.random() {
            return Some(Event::AnnounceFailed(tracker));
        }
        // Often more than we accept, and sometimes less
        let interval = self
            .rng
            .random_range(Duration::ZERO..2 * ANNOUNCING.max_interval);
        Some(Event::Announced { tracker, interval })
    }

    /// Ends one of the dials, well or not.
    fn answer_dial(&mut self) -> Option<Event> {
        let addr = self.rules.dialing.iter().copied().choose(&mut self.rng)?;
        if self.rng.random_ratio(1, 3) {
            return Some(Event::DialFailed(addr));
        }
        let peer = self.peers.iter_mut().find(|peer| peer.addr == addr)?;
        Some(peer.connect(self.ids.next_id(), &mut self.rng))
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
        for command in self.swarm.handle(self.now, event) {
            match command {
                Command::Announce {
                    tracker,
                    event,
                    progress: _,
                } => self.rules.check_announce(tracker, event),
                Command::SearchDht => self.rules.check_search(),
                Command::Dial(addr) => self.rules.check_dial(addr),
                Command::Send(to, message) => {
                    self.rules.check_message(to, &message);
                    let mut sessions = self.peers.iter_mut().flat_map(|peer| &mut peer.session);
                    let session = sessions.find(|session| session.id == to);
                    session.unwrap().receive(message);
                }
                Command::Store { piece, data } => {
                    self.rules.check_store(piece, &data);
                    self.disk.push((piece, data));
                }
                Command::HangUp(id) => self.rules.check_hang_up(id),
            }
        }
        self.rules.check_nothing_is_forgotten();
    }
}

/// Tells which download failed and how things were, also when the swarm panics.
impl Drop for Simulation {
    fn drop(&mut self) {
        if !thread::panicking() {
            return;
        }
        eprintln!(
            "seed {}, {:?}, after {:?}, {:?}",
            self.seed,
            self.order,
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
    MaxRate::AtMost(TransferRate::from_bytes_per_second(bytes_per_second as u64))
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
    vec![number as u8; geometry.wire_range(block).length].into()
}

/// What is not the data of any block.
fn bad_data(geometry: &Geometry, block: BlockId) -> Bytes {
    vec![u8::MAX; geometry.wire_range(block).length].into()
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

/// One connection, as the peer sees it.
struct Session {
    id: SessionId,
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
    let swarm = match role {
        Role::HonestSeeder => 0.5,
        Role::Unreliable => 0.8,
        // It could keep the place that the seeder needs
        Role::Doomed => 0.0,
    };
    if rng.random_bool(swarm) {
        Dialer::Swarm
    } else {
        Dialer::Peer
    }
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

    /// Starts a session, in which it first tells us what it has.
    fn connect(&mut self, id: SessionId, rng: &mut StdRng) -> Event {
        let sent = if rng.random_ratio(3, 4) {
            VecDeque::from([FromPeer::Bitfield(self.pieces.clone())])
        } else {
            self.pieces.iter().map(FromPeer::Have).collect()
        };
        self.session = Some(Session {
            id,
            our_interest: Interest::NotInterested,
            requests: Requests::Dropped,
            sent,
        });
        Event::Connected(id, self.addr)
    }

    /// Does one random thing. Returns what the swarm notices at once, if anything.
    fn act(
        &mut self,
        now: Duration,
        geometry: &Geometry,
        ids: &mut SessionIds,
        rng: &mut StdRng,
    ) -> Option<Event> {
        self.activity = Activity::Awake;
        let Some(session) = &mut self.session else {
            let returns = rng.random_ratio(1, 10);
            return returns.then(|| self.connect(ids.next_id(), rng));
        };
        if rng.random_ratio(3, 5) {
            let message = session.sent.pop_front()?;
            return Some(Event::Received(session.id, message));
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
            (Role::HonestSeeder, Dialer::Swarm)
            | (Role::Unreliable | Role::Doomed, Dialer::Peer | Dialer::Swarm) => {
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
        let sent = session.sent.len();
        eprint!("{:?}, {sent} messages on the way, ", session.id);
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
            // It wants nothing from us
            ToPeer::Choke | ToPeer::Unchoke | ToPeer::Have(_) | ToPeer::Bitfield(_) => {}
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
                    Role::Unreliable | Role::Doomed => 0.05,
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
    tracker_groups: Vec<TrackerGroup>,
    search: Search,
    /// How often the DHT was searched
    searches: u32,
    /// The addresses that were found, and how often each was dialed. Without those of
    /// the peers that were hung up on.
    dials: BTreeMap<SocketAddr, u32>,
    /// The dials that have neither connected nor failed yet
    dialing: BTreeSet<SocketAddr>,
    /// The sessions that have not ended
    suppliers: BTreeMap<SessionId, Supplier>,
    /// Those of `suppliers` that were hung up on
    hung_up: BTreeSet<SessionId>,
    /// The pieces on disk
    have: PieceSet,
    /// The pieces that are not on disk, but some block of them was requested
    started: BTreeSet<PieceIndex>,
    /// Those of `started` that the disk has not answered for
    storing: BTreeSet<PieceIndex>,
    /// The blocks of `started` that arrived
    received: BTreeMap<BlockId, Bytes>,
    /// The requests of the peers that have stalled as of this event, and that have not
    /// been cancelled yet
    overdue: BTreeSet<(SessionId, BlockId)>,
    /// For all peers together
    budget: Budget,
    /// The peers that a limit left idle. Once there is room again, they may have to wait
    /// for the next tick.
    held_back: BTreeSet<SessionId>,
    /// What came up so far
    cases: Vec<Case>,
}

/// As in the config, but `storing` is in pieces.
#[derive(Debug, Clone, Copy)]
struct Limits {
    peers: usize,
    requests_per_peer: usize,
    end_game_requesters: usize,
    storing: usize,
    download_rates: Rates,
}

/// Trackers of which only one is used at a time.
struct TrackerGroup {
    trackers: Vec<TrackerId>,
    /// Those that have ever answered
    answered: BTreeSet<TrackerId>,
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
}

/// What the swarm does next on the DHT.
#[derive(Debug, Clone, Copy)]
enum Search {
    /// Nothing, because the torrent is private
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
    addr: SocketAddr,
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
        tracker_groups: Vec<Vec<TrackerId>>,
        visibility: Visibility,
        now: Instant,
    ) -> Self {
        let tracker_groups = tracker_groups.into_iter().map(TrackerGroup::new);
        Self {
            limits,
            now,
            tracker_groups: tracker_groups.collect(),
            search: match visibility {
                Visibility::Public => Search::Due,
                Visibility::Private => Search::Never,
            },
            searches: 0,
            dials: BTreeMap::new(),
            dialing: BTreeSet::new(),
            suppliers: BTreeMap::new(),
            hung_up: BTreeSet::new(),
            have: geometry.no_pieces(),
            started: BTreeSet::new(),
            storing: BTreeSet::new(),
            received: BTreeMap::new(),
            overdue: BTreeSet::new(),
            budget: Budget::new(limits.download_rates.total),
            held_back: BTreeSet::new(),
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
        match event {
            Event::Announced { tracker, interval } => {
                self.group_of(*tracker).answered(now, *interval);
            }
            Event::AnnounceFailed(tracker) => self.group_of(*tracker).failed(now),
            Event::SearchEnded => {
                self.search = Search::Wait {
                    earliest: now + SEARCHING.first_retry,
                    latest: now + SEARCHING.interval,
                };
            }
            Event::PeerFound(addr) => {
                self.dials.insert(*addr, 0);
                if self.free_places() == 0 {
                    self.cases.push(Case::PeerLimit);
                }
            }
            Event::DialFailed(addr) => {
                self.dialing.remove(addr);
            }
            Event::Connected(id, addr) => {
                self.dialing.remove(addr);
                let supplier = Supplier {
                    addr: *addr,
                    has: self.geometry.no_pieces(),
                    pipeline: Pipeline::Closed,
                    requested: BTreeSet::new(),
                    waiting_since: now,
                    budget: Budget::new(self.limits.download_rates.per_peer),
                };
                self.suppliers.insert(*id, supplier);
            }
            Event::Disconnected(id) => {
                let supplier = self.suppliers.remove(id).unwrap();
                for block in supplier.requested {
                    self.budget
                        .give_back(self.geometry.wire_range(block).length);
                }
                self.hung_up.remove(id);
            }
            Event::Received(from, message) => self.observe_message(*from, message),
            Event::PieceStored(piece) => {
                self.end_storing(*piece);
                self.have.insert(*piece);
            }
            Event::PieceCorrupt(piece) => {
                self.end_storing(*piece);
                self.cases.push(Case::CorruptPiece);
            }
            Event::Tick => {
                self.held_back.clear();
                self.find_stalled();
                for group in &mut self.tracker_groups {
                    group.end_wait(now);
                }
                match self.search {
                    Search::Wait { latest, .. } if latest <= now => self.search = Search::Due,
                    Search::Wait { .. } | Search::Never | Search::Due | Search::InProgress => {}
                }
            }
            Event::Started | Event::Uploaded { to: _, bytes: _ } | Event::Stopping => {}
        }
    }

    /// Only a tick makes a peer stall, however long ago its time was up.
    fn find_stalled(&mut self) {
        for (id, supplier) in &mut self.suppliers {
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
                    let bytes = self.geometry.wire_range(block).length;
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
                    self.received.insert(*block, data.clone());
                } else {
                    let bytes = self.geometry.wire_range(*block).length;
                    self.budget.take(bytes);
                    supplier.budget.take(bytes);
                    self.cases.push(Case::LateBlock);
                }
            }
            FromPeer::Interested | FromPeer::NotInterested => {}
        }
    }

    fn end_storing(&mut self, piece: PieceIndex) {
        self.storing.remove(&piece);
        self.started.remove(&piece);
        self.received.retain(|block, _| block.piece() != piece);
    }

    /// The trackers that have not answered the last announce yet
    fn announcing(&self) -> impl Iterator<Item = TrackerId> {
        self.tracker_groups
            .iter()
            .filter_map(|group| match group.turn {
                Turn::Announcing(tracker) => Some(tracker),
                Turn::Announce | Turn::Wait { .. } => None,
            })
    }

    fn group_of(&mut self, tracker: TrackerId) -> &mut TrackerGroup {
        let mut groups = self.tracker_groups.iter_mut();
        let group = groups.find(|group| group.trackers.contains(&tracker));
        group.unwrap_or_else(|| panic!("{tracker:?} is in no group"))
    }

    fn check_announce(&mut self, tracker: TrackerId, event: Option<AnnounceEvent>) {
        let now = self.now;
        let cases = self.group_of(tracker).check_announce(now, tracker, event);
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

    /// How many more peers the swarm may dial
    fn free_places(&self) -> usize {
        let taken = self.suppliers.len() + self.dialing.len();
        self.limits.peers.saturating_sub(taken)
    }

    fn check_dial(&mut self, addr: SocketAddr) {
        assert!(self.free_places() > 0, "dialed {addr}: too many peers");
        let mut sessions = self.suppliers.values();
        let connected = sessions.any(|supplier| supplier.addr == addr);
        assert!(!connected, "dialed {addr}: it is connected");
        assert!(self.dialing.insert(addr), "dialed {addr}: twice");

        let dials = self.dials.get_mut(&addr);
        let dials = dials.unwrap_or_else(|| panic!("dialed {addr}, which nobody found"));
        if *dials > 0 {
            self.cases.push(Case::Redial);
        }
        *dials += 1;
    }

    fn check_message(&mut self, to: SessionId, message: &ToPeer) {
        assert!(self.suppliers.contains_key(&to), "{to:?} has ended");
        match message {
            ToPeer::Request(block) => self.check_request(to, *block),
            ToPeer::Cancel(block) => self.check_cancel(to, *block),
            ToPeer::Choke
            | ToPeer::Unchoke
            | ToPeer::Interested
            | ToPeer::NotInterested
            | ToPeer::Have(_)
            | ToPeer::Bitfield(_) => {}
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
            let storing = self.storing.len();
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
            budget.take(self.geometry.wire_range(block).length);
        }
    }

    fn check_cancel(&mut self, to: SessionId, block: BlockId) {
        let supplier = self.suppliers.get_mut(&to).unwrap();
        let cancel = format!("cancelled {} at {to:?}", name(block));
        assert!(supplier.requested.remove(&block), "{cancel}: not asked");
        let bytes = self.geometry.wire_range(block).length;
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
        assert!(self.storing.insert(piece), "stored piece {piece} twice");

        let mut waiting = self
            .geometry
            .pieces()
            .filter(|piece| !self.have.contains(*piece) && !self.started.contains(piece));
        if self.storing.len() == self.limits.storing && waiting.next().is_some() {
            self.cases.push(Case::StoringLimit);
        }
    }

    fn check_hang_up(&mut self, id: SessionId) {
        let supplier = &self.suppliers[&id];
        assert!(
            self.has_all(&self.have),
            "hung up on {id:?}: we miss a piece"
        );
        assert!(
            self.has_all(&supplier.has),
            "hung up on {id:?}: it misses a piece"
        );
        self.dials.remove(&supplier.addr);
        self.hung_up.insert(id);
        self.cases.push(Case::HangUp);
    }

    fn has_all(&self, pieces: &PieceSet) -> bool {
        pieces.len() == self.geometry.total_pieces()
    }

    /// The swarm has done everything it wants to do about an event.
    fn check_nothing_is_forgotten(&mut self) {
        let undialed = self.dials.iter().find(|(_, dials)| **dials == 0);
        if let Some((addr, _)) = undialed
            && self.free_places() > 0
        {
            panic!("there is room for {addr}, but it is not dialed");
        }
        for group in &self.tracker_groups {
            match group.turn {
                Turn::Announce => panic!("no announce to any of {:?}", group.trackers),
                Turn::Announcing(_) | Turn::Wait { .. } => {}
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
            if self.has_all(&self.have) && self.has_all(&supplier.has) {
                assert!(self.hung_up.contains(id), "{id:?} stays, but has all too");
            }
            let mut requested = supplier.requested.iter();
            let received = requested.find(|block| self.received.contains_key(block));
            if let Some(block) = received {
                panic!("{} arrived, but was not cancelled at {id:?}", name(*block));
            }
            match supplier.pipeline {
                // A stalled peer gets its turn only if there is a block to spare
                Pipeline::Closed | Pipeline::Probe => continue,
                Pipeline::Full => {}
            }
            if supplier.requested.len() >= self.limits.requests_per_peer {
                continue;
            }
            let new = self.new_block_for(supplier).map(|block| ("send", block));
            let copy = || self.copy_for(supplier).map(|block| ("copy", block));
            let Some((what, block)) = new.or_else(copy) else {
                continue;
            };
            let has_room = self.budget.bytes.min(supplier.budget.bytes) > ROUNDING;
            assert!(
                !has_room || self.held_back.contains(id),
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
        let disk_is_busy = self.storing.len() >= self.limits.storing;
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
            Search::Never => eprintln!("the torrent is private"),
            Search::Due => eprintln!("has to search the DHT"),
            Search::InProgress => eprintln!("searches the DHT"),
            Search::Wait { earliest, latest } => {
                let (earliest, latest) = (earliest - self.now, latest - self.now);
                eprintln!("searches the DHT in {earliest:?} to {latest:?}");
            }
        }
        eprintln!("being dialed: {}", list(self.dialing.iter()));
        eprintln!("being stored: {}", list(self.storing.iter()));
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
    }
}

impl TrackerGroup {
    fn new(trackers: Vec<TrackerId>) -> Self {
        Self {
            trackers,
            answered: BTreeSet::new(),
            failed: BTreeSet::new(),
            turn: Turn::Announce,
        }
    }

    /// The announce in progress got an answer.
    fn answered(&mut self, now: Instant, interval: Duration) {
        let Turn::Announcing(tracker) = self.turn else {
            panic!("nobody announced");
        };
        self.answered.insert(tracker);
        self.failed.clear();
        let end = now + interval.clamp(ANNOUNCING.first_retry, ANNOUNCING.max_interval);
        self.turn = Turn::Wait {
            earliest: end,
            latest: end,
        };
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
                earliest: now + ANNOUNCING.first_retry,
                latest: now + ANNOUNCING.max_retry,
            }
        };
    }

    /// At a tick, a wait that is over has to end.
    fn end_wait(&mut self, now: Instant) {
        match self.turn {
            Turn::Wait { latest, .. } if latest <= now => self.turn = Turn::Announce,
            Turn::Wait { .. } | Turn::Announce | Turn::Announcing(_) => {}
        }
    }

    /// Returns the cases that this is one of.
    fn check_announce(
        &mut self,
        now: Instant,
        tracker: TrackerId,
        event: Option<AnnounceEvent>,
    ) -> Vec<Case> {
        let announce = format!("announced to {tracker:?}");
        match self.turn {
            Turn::Announce => {}
            Turn::Announcing(other) => panic!("{announce}: {other:?} has not answered yet"),
            Turn::Wait { earliest, .. } => {
                assert!(earliest <= now, "{announce}: {:?} early", earliest - now);
            }
        }
        assert!(!self.failed.contains(&tracker), "{announce}: it failed");
        self.turn = Turn::Announcing(tracker);

        let mut cases = Vec::new();
        if !self.failed.is_empty() {
            cases.push(Case::NextTracker);
        }
        if self.answered.contains(&tracker) {
            assert_eq!(event, None, "{announce}: it knows us");
            cases.push(Case::AnnounceAgain);
        } else {
            let started = Some(AnnounceEvent::Started);
            assert_eq!(event, started, "{announce}: it doesn't know us");
        }
        cases
    }

    fn print(&self, now: Instant) {
        eprint!("{:?}: ", self.trackers);
        match self.turn {
            Turn::Announce => eprintln!("has to announce"),
            Turn::Announcing(tracker) => eprintln!("waits for {tracker:?}"),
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
            MaxRate::AtMost(rate) => rate.bytes_per_second(),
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
